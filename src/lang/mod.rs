pub mod rust;

use crate::model::{ExtractedSymbol, SymbolKind, Visibility};

/// Pluggable language adapter for AST symbol extraction and reference discovery.
/// Rust is the first-class implementation; future languages (TypeScript, Python, Go, etc.)
/// implement this trait and register in `LanguageRegistry`.
pub trait LanguageAdapter: Send + Sync {
    #[allow(dead_code)]
    fn name(&self) -> &'static str;

    fn matches_path(&self, path: &str) -> bool;

    fn extract_symbols(&self, path: &str, source: &str) -> Vec<ExtractedSymbol>;

    fn infer_crate_and_module(&self, path: &str) -> (String, String);

    fn is_dependency_manifest(&self, path: &str) -> bool {
        path == "Cargo.toml" || path.ends_with("/Cargo.toml")
    }

    fn is_doc_or_config_path(&self, path: &str) -> bool {
        if self.is_dependency_manifest(path) {
            return false;
        }
        let lower = path.to_ascii_lowercase();
        lower.ends_with(".md")
            || lower.ends_with(".txt")
            || lower.ends_with(".toml")
            || lower.ends_with(".yaml")
            || lower.ends_with(".yml")
            || lower.ends_with(".json")
            || lower.ends_with(".lock")
            || lower.ends_with(".nix")
            || lower.ends_with(".gitignore")
            || lower.ends_with(".gitattributes")
            || lower.ends_with("dockerfile")
            || lower.contains("/docs/")
            || lower.starts_with("docs/")
            || lower.starts_with(".github/")
    }
}

pub struct LanguageRegistry {
    adapters: Vec<Box<dyn LanguageAdapter>>,
    fallback: GenericFallbackAdapter,
}

impl LanguageRegistry {
    pub fn default_registry() -> Self {
        Self {
            adapters: vec![Box::new(rust::RustAdapter::new())],
            fallback: GenericFallbackAdapter,
        }
    }

    pub fn adapter_for(&self, path: &str) -> &dyn LanguageAdapter {
        for adapter in &self.adapters {
            if adapter.matches_path(path) {
                return adapter.as_ref();
            }
        }
        &self.fallback
    }
}

/// Fallback adapter for non-Rust files (docs, configs, scripts, Cargo.toml, unsupported languages).
pub struct GenericFallbackAdapter;

impl LanguageAdapter for GenericFallbackAdapter {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn matches_path(&self, _path: &str) -> bool {
        true
    }

    fn extract_symbols(&self, path: &str, source: &str) -> Vec<ExtractedSymbol> {
        let line_count = source.lines().count().max(1);
        let file_name = path.rsplit('/').next().unwrap_or(path).to_string();
        let norm = normalize_whitespace(source);
        vec![ExtractedSymbol {
            local_key: format!("file::{file_name}"),
            name: file_name,
            container: None,
            kind: SymbolKind::FileBlock,
            visibility: Visibility::Unknown,
            line_range: 1..line_count + 1,
            extra_covered_lines: Vec::new(),
            byte_range: 0..source.len(),
            signature: path.to_string(),
            source: source.to_string(),
            code_tokens: norm.clone(),
            normalized_body: norm,
            references: Vec::new(),
            impl_target_type: None,
            is_test: false,
        }]
    }

    fn infer_crate_and_module(&self, path: &str) -> (String, String) {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() >= 3 && (parts[0] == "crates" || parts[0] == "packages") {
            return (parts[1].to_string(), path.to_string());
        }
        if parts.len() >= 2 {
            (parts[0].to_string(), path.to_string())
        } else {
            ("root".to_string(), path.to_string())
        }
    }
}

/// Collapses all runs of whitespace into a single space.
pub fn normalize_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}
