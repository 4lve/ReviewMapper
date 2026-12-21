use std::collections::HashMap;

use tree_sitter::{Node, Parser};

use crate::lang::{LanguageAdapter, normalize_whitespace};
use crate::model::{ExtractedSymbol, RefQual, RefSite, SymbolKind, Visibility};

pub struct RustAdapter;

impl RustAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAdapter for RustAdapter {
    fn name(&self) -> &'static str {
        "rust"
    }

    fn matches_path(&self, path: &str) -> bool {
        path.ends_with(".rs")
    }

    fn extract_symbols(&self, path: &str, source: &str) -> Vec<ExtractedSymbol> {
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return Vec::new();
        }
        let Some(tree) = parser.parse(source, None) else {
            return Vec::new();
        };

        // Benches and examples exercise the change like tests do; they don't explain it
        let file_is_test = ["tests/", "benches/", "examples/"]
            .iter()
            .any(|dir| path.starts_with(dir) || path.contains(&format!("/{dir}")))
            || path.ends_with("/tests.rs")
            || path.ends_with("_test.rs")
            || path.ends_with("_tests.rs");

        let mut ctx = ExtractCtx {
            source,
            fields: field_types(tree.root_node(), source),
            generics: generic_bounds(tree.root_node(), source),
            symbols: Vec::new(),
            key_counts: HashMap::new(),
        };

        ctx.walk_item_list(tree.root_node(), None, None, None, file_is_test);
        ctx.symbols
    }

    fn infer_crate_and_module(&self, path: &str) -> (String, String) {
        // Handle Cargo workspace layouts cleanly:
        //   steel-core/src/world/region.rs -> ("steel-core", "world::region")
        //   crates/foo/src/lib.rs          -> ("foo", "lib")
        //   crates/foo/benches/perf.rs     -> ("foo", "benches::perf")
        //   crates/foo/examples/demo.rs    -> ("foo", "examples::demo")
        //   src/analyze.rs                 -> ("root", "analyze")
        for marker in ["/src/", "/tests/", "/benches/", "/examples/"] {
            if let Some((before, after)) = path.split_once(marker) {
                let crate_name = before
                    .rsplit('/')
                    .next()
                    .unwrap_or(before)
                    .to_string();
                let prefix = marker.trim_matches('/');
                let module = if prefix == "src" {
                    path_to_rust_module(after)
                } else {
                    format!("{prefix}::{}", path_to_rust_module(after))
                };
                return (crate_name, module);
            }
        }
        for prefix in ["src/", "tests/", "benches/", "examples/"] {
            if let Some(after) = path.strip_prefix(prefix) {
                let p = prefix.trim_end_matches('/');
                let module = if p == "src" {
                    path_to_rust_module(after)
                } else {
                    format!("{p}::{}", path_to_rust_module(after))
                };
                return ("root".to_string(), module);
            }
        }

        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() >= 3 && (parts[0] == "crates" || parts[0] == "packages") {
            return (parts[1].to_string(), path_to_rust_module(path));
        }
        if parts.len() >= 2 {
            (parts[0].to_string(), path_to_rust_module(path))
        } else {
            ("root".to_string(), path_to_rust_module(path))
        }
    }

    fn is_doc_or_config_path(&self, _path: &str) -> bool {
        false
    }
}

fn path_to_rust_module(rel: &str) -> String {
    let trimmed = rel.strip_suffix(".rs").unwrap_or(rel);
    let trimmed = trimmed.strip_suffix("/mod").unwrap_or(trimmed);
    trimmed.replace('/', "::")
}

struct ExtractCtx<'a> {
    source: &'a str,
    fields: TypeNames,
    /// Generic parameters by their first trait bound: `N: Noise` -> `Noise`.
    generics: TypeNames,
    symbols: Vec<ExtractedSymbol>,
    key_counts: HashMap<String, usize>,
}

impl<'a> ExtractCtx<'a> {
    fn unique_key(&mut self, base: String) -> String {
        let count = self.key_counts.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            base
        } else {
            format!("{base}#{}", *count)
        }
    }

    /// Turns receiver names into receiver types where the function or file spells them out.
    fn type_receivers(&self, function: Node, refs: &mut [RefSite]) {
        let locals = local_types(function, self.source);
        for site in refs {
            let RefQual::Method(hint) = &site.qual else {
                continue;
            };
            let (known, name) = match hint.strip_prefix('.') {
                Some(field) => (self.fields.get(field), field),
                None => (locals.get(hint), hint.as_str()),
            };
            site.qual = match known {
                Some(ty) => RefQual::On(self.generics.get(ty).unwrap_or(ty).clone()),
                None => RefQual::Method(name.to_string()),
            };
        }
    }

    fn node_text(&self, node: Node) -> &'a str {
        &self.source[node.byte_range()]
    }

    /// Walks siblings in a module / source file / impl / trait body.
    /// Attaches contiguous leading doc comments (`///`, `/** */`) and attributes (`#[...]`)
    /// to their owning item, and groups contiguous private `use` statements while keeping
    /// `pub use` re-exports as first-class public API items.
    fn walk_item_list(
        &mut self,
        parent: Node,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        impl_target_type: Option<&str>,
        in_test: bool,
    ) {
        let mut cursor = parent.walk();
        let children: Vec<Node> = parent.children(&mut cursor).collect();

        let mut pending_leading: Vec<Node> = Vec::new();
        let mut use_run: Vec<Node> = Vec::new();

        let flush_uses = |this: &mut Self,
                          uses: &mut Vec<Node>,
                          mod_prefix: Option<&str>,
                          in_test: bool| {
            if uses.is_empty() {
                return;
            }
            let first = uses.first().unwrap();
            let last = uses.last().unwrap();
            let start_byte = line_start_byte(this.source, first.start_byte());
            let end_byte = last.end_byte();
            let start_line = first.start_position().row + 1;
            let end_line = last.end_position().row + 1;
            let raw = &this.source[start_byte..end_byte];
            let base_key = match mod_prefix {
                Some(m) => format!("{m}::use"),
                None => "use".to_string(),
            };
            let local_key = this.unique_key(base_key);
            let name = match mod_prefix {
                Some(m) => format!("{m} imports"),
                None => "imports".to_string(),
            };
            let code_tokens = uses
                .iter()
                .map(|u| extract_code_tokens(*u, this.source, None))
                .collect::<Vec<_>>()
                .join(" ");
            this.symbols.push(ExtractedSymbol {
                local_key,
                name,
                container: mod_prefix.map(str::to_string),
                kind: SymbolKind::Imports,
                visibility: Visibility::Private,
                line_range: start_line..end_line + 1,
                extra_covered_lines: Vec::new(),
                byte_range: start_byte..end_byte,
                signature: "use ...".to_string(),
                source: raw.to_string(),
                code_tokens,
                normalized_body: normalize_whitespace(raw),
                refs: Vec::new(),
                impl_target_type: None,
                is_test: in_test,
            });
            uses.clear();
        };

        for child in children {
            let kind = child.kind();

            if kind == "{" || kind == "}" || kind == ";" {
                continue;
            }

            // Inner crate/module attributes `#![...]` are standalone, never attached to the next item
            if kind == "inner_attribute_item" {
                flush_uses(self, &mut use_run, mod_prefix, in_test);
                pending_leading.clear();
                continue;
            }

            // Collect doc comments (`///`, `/**`) and outer attributes (`#[...]`) for the next item
            if kind == "attribute_item" {
                flush_uses(self, &mut use_run, mod_prefix, in_test);
                pending_leading.push(child);
                continue;
            }
            if kind == "line_comment" || kind == "block_comment" {
                let text = self.node_text(child);
                if is_outer_doc_comment(text) {
                    flush_uses(self, &mut use_run, mod_prefix, in_test);
                    // Only keep contiguous doc comments (no blank-line break before the item)
                    if let Some(prev) = pending_leading.last() {
                        if child.start_position().row > prev.end_position().row + 1 {
                            pending_leading.clear();
                        }
                    }
                    pending_leading.push(child);
                } else {
                    // Non-doc comment breaks pending doc attachment if separated
                    if let Some(prev) = pending_leading.last() {
                        if child.start_position().row > prev.end_position().row + 1 {
                            pending_leading.clear();
                        }
                    }
                }
                continue;
            }

            // Drop stale pending doc comments if there's a blank line gap before this item
            // (attributes `#[...]` stay attached even across blank lines)
            if let Some(last_lead) = pending_leading.last() {
                if last_lead.kind() != "attribute_item"
                    && child.start_position().row > last_lead.end_position().row + 1
                {
                    pending_leading.clear();
                }
            }

            if kind == "use_declaration" {
                let vis = extract_visibility(child, self.source);
                if vis == Visibility::Private
                    && pending_leading.is_empty()
                    && impl_container.is_none()
                {
                    use_run.push(child);
                    continue;
                }
            }

            flush_uses(self, &mut use_run, mod_prefix, in_test);

            let leading = std::mem::take(&mut pending_leading);
            let attr_has_test_fn = leading
                .iter()
                .filter(|n| n.kind() == "attribute_item")
                .any(|a| is_test_fn_attribute(self.node_text(*a)));
            let attr_has_cfg_test = leading
                .iter()
                .filter(|n| n.kind() == "attribute_item")
                .any(|a| is_cfg_test_attribute(self.node_text(*a)));
            let item_is_test = in_test || attr_has_test_fn || attr_has_cfg_test;

            match kind {
                "use_declaration" => {
                    let vis = extract_visibility(child, self.source);
                    let sym_kind = if vis.is_public() {
                        SymbolKind::ReExport
                    } else {
                        SymbolKind::Imports
                    };
                    let label = if vis.is_public() {
                        let txt = normalize_whitespace(self.node_text(child));
                        let short: String = txt.chars().take(48).collect();
                        short
                    } else {
                        "imports".to_string()
                    };
                    self.push_simple_item(
                        child,
                        &leading,
                        sym_kind,
                        label,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "struct_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<struct>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Struct,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "enum_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<enum>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Enum,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "union_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<union>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Union,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "trait_item" => {
                    self.handle_trait_item(child, &leading, mod_prefix, item_is_test);
                }
                "function_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<fn>".into());
                    let sym_kind = if attr_has_test_fn {
                        SymbolKind::Test
                    } else if impl_container.is_some() {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    self.push_function_item(
                        child,
                        &leading,
                        sym_kind,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                    );
                }
                "function_signature_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<fn>".into());
                    self.push_function_item(
                        child,
                        &leading,
                        SymbolKind::Method,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                    );
                }
                "const_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<const>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Const,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "static_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<static>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Static,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "type_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<type>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::TypeAlias,
                        name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "macro_definition" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<macro>".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Macro,
                        format!("{name}!"),
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "macro_invocation" => {
                    let name = child
                        .child_by_field_name("macro")
                        .map(|n| self.node_text(n).trim().to_string())
                        .unwrap_or_else(|| "macro".into());
                    // Include first identifier token inside macro invocation in key so multiple
                    // `define_packet!(Foo)` / `thread_local!(static BAR)` don't collide positionally!
                    let arg_hint = first_macro_arg_ident(child, self.source);
                    let display_name = match &arg_hint {
                        Some(arg) => format!("{name}!({arg})"),
                        None => format!("{name}!"),
                    };
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Macro,
                        display_name,
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "foreign_mod_item" => {
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Module,
                        "extern".to_string(),
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "extern_crate_declaration" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "crate".into());
                    self.push_simple_item(
                        child,
                        &leading,
                        SymbolKind::Imports,
                        format!("extern crate {name}"),
                        mod_prefix,
                        impl_container,
                        impl_target_type,
                        item_is_test,
                        Vec::new(),
                    );
                }
                "impl_item" => {
                    self.handle_impl_item(child, &leading, mod_prefix, item_is_test);
                }
                "mod_item" => {
                    self.handle_mod_item(child, &leading, mod_prefix, item_is_test);
                }
                _ => {}
            }
        }

        flush_uses(self, &mut use_run, mod_prefix, in_test);
    }

    fn handle_trait_item(
        &mut self,
        node: Node,
        leading: &[Node],
        mod_prefix: Option<&str>,
        in_test: bool,
    ) {
        let name = field_name(node, self.source).unwrap_or_else(|| "<trait>".into());
        let body = node.child_by_field_name("body");
        let has_children = body.map(|b| b.named_child_count() > 0).unwrap_or(false);

        if let Some(body_node) = body {
            if has_children {
                let start_byte = line_start_byte(
                    self.source,
                    leading
                        .first()
                        .map(|a| a.start_byte())
                        .unwrap_or_else(|| node.start_byte()),
                );
                let header_end_byte = body_node.start_byte();
                let header_start_line = leading
                    .first()
                    .map(|a| a.start_position().row + 1)
                    .unwrap_or_else(|| node.start_position().row + 1);
                let header_end_line = body_node.start_position().row + 1;
                let closing_line = node.end_position().row + 1;

                if header_end_byte > start_byte {
                    let header_src = self.source[start_byte..header_end_byte].trim_end();
                    let container = mod_prefix.map(str::to_string);
                    let base_key = match &container {
                        Some(m) => format!("{m}::trait::{name}"),
                        None => format!("trait::{name}"),
                    };
                    let local_key = self.unique_key(base_key);
                    let sig_tokens = extract_code_tokens(node, self.source, Some(body_node.id()));
                    let refs = collect_references(node, self.source, Some(body_node.id()));

                    self.symbols.push(ExtractedSymbol {
                        local_key,
                        name: name.clone(),
                        container,
                        kind: SymbolKind::Trait,
                        visibility: extract_visibility(node, self.source),
                        line_range: header_start_line..header_end_line + 1,
                        extra_covered_lines: vec![closing_line],
                        byte_range: start_byte..header_end_byte,
                        signature: sig_tokens.clone(),
                        source: header_src.to_string(),
                        code_tokens: sig_tokens,
                        normalized_body: normalize_whitespace(header_src),
                        refs,
                        impl_target_type: None,
                        is_test: in_test,
                    });
                }

                let trait_container = match mod_prefix {
                    Some(m) => format!("{m}::{name}"),
                    None => name.clone(),
                };
                self.walk_item_list(body_node, mod_prefix, Some(&trait_container), Some(&name), in_test);
                return;
            }
        }

        self.push_simple_item(
            node,
            leading,
            SymbolKind::Trait,
            name,
            mod_prefix,
            None,
            None,
            in_test,
            Vec::new(),
        );
    }

    fn handle_impl_item(
        &mut self,
        node: Node,
        leading: &[Node],
        mod_prefix: Option<&str>,
        in_test: bool,
    ) {
        // Preserve normalized generics in keys so `impl From<u8> for X` and `impl From<u32> for X`
        // get distinct stable keys and NEVER collide positionally!
        let type_raw = node
            .child_by_field_name("type")
            .map(|n| normalize_type_key(self.node_text(n)))
            .unwrap_or_else(|| "<impl>".into());
        let type_simple = node
            .child_by_field_name("type")
            .map(|n| simplify_type_name(self.node_text(n)))
            .unwrap_or_else(|| "<impl>".into());
        let trait_raw = node
            .child_by_field_name("trait")
            .map(|n| normalize_type_key(self.node_text(n)));

        let impl_label = match &trait_raw {
            Some(tr) => format!("{tr} for {type_raw}"),
            None => type_raw.clone(),
        };

        let container = match mod_prefix {
            Some(m) => format!("{m}::{impl_label}"),
            None => impl_label.clone(),
        };

        let body = node.child_by_field_name("body");
        let has_children = body.map(|b| b.named_child_count() > 0).unwrap_or(false);

        if let Some(body_node) = body {
            if has_children {
                let start_byte = line_start_byte(
                    self.source,
                    leading
                        .first()
                        .map(|a| a.start_byte())
                        .unwrap_or_else(|| node.start_byte()),
                );
                let header_end_byte = body_node.start_byte();
                let header_start_line = leading
                    .first()
                    .map(|a| a.start_position().row + 1)
                    .unwrap_or_else(|| node.start_position().row + 1);
                let header_end_line = body_node.start_position().row + 1;
                let closing_line = node.end_position().row + 1;

                if header_end_byte > start_byte {
                    let header_src = self.source[start_byte..header_end_byte].trim_end();
                    let local_key = self.unique_key(format!("impl::{container}"));
                    let sig_tokens = extract_code_tokens(node, self.source, Some(body_node.id()));
                    let refs = collect_references(node, self.source, Some(body_node.id()));

                    self.symbols.push(ExtractedSymbol {
                        local_key,
                        name: format!("impl {impl_label}"),
                        container: mod_prefix.map(str::to_string),
                        kind: SymbolKind::Impl,
                        visibility: Visibility::Unknown,
                        line_range: header_start_line..header_end_line + 1,
                        extra_covered_lines: vec![closing_line],
                        byte_range: start_byte..header_end_byte,
                        signature: sig_tokens.clone(),
                        source: header_src.to_string(),
                        code_tokens: sig_tokens,
                        normalized_body: normalize_whitespace(header_src),
                        refs,
                        impl_target_type: Some(type_simple.clone()),
                        is_test: in_test,
                    });
                }

                self.walk_item_list(
                    body_node,
                    mod_prefix,
                    Some(&container),
                    Some(&type_simple),
                    in_test,
                );
                return;
            }
        }

        // Empty marker impl (e.g. `impl Eq for Foo {}`)
        self.push_simple_item(
            node,
            leading,
            SymbolKind::Impl,
            format!("impl {impl_label}"),
            mod_prefix,
            None,
            Some(&type_simple),
            in_test,
            Vec::new(),
        );
    }

    fn handle_mod_item(
        &mut self,
        node: Node,
        leading: &[Node],
        mod_prefix: Option<&str>,
        in_test: bool,
    ) {
        let name = field_name(node, self.source).unwrap_or_else(|| "<mod>".into());
        let mod_is_test = in_test || name == "tests" || name == "test";
        let full_mod = match mod_prefix {
            Some(m) => format!("{m}::{name}"),
            None => name.clone(),
        };

        if let Some(body) = node.child_by_field_name("body") {
            // Emit lightweight mod header (covering header + closing `}`) so adding/deleting an inline
            // `#[cfg(test)] mod tests { ... }` never leaks `mod tests {` / `}` into `(top-level)`!
            let start_byte = line_start_byte(
                self.source,
                leading
                    .first()
                    .map(|a| a.start_byte())
                    .unwrap_or_else(|| node.start_byte()),
            );
            let header_end_byte = body.start_byte();
            let header_start_line = leading
                .first()
                .map(|a| a.start_position().row + 1)
                .unwrap_or_else(|| node.start_position().row + 1);
            let header_end_line = body.start_position().row + 1;
            let closing_line = node.end_position().row + 1;

            if header_end_byte > start_byte {
                let header_src = self.source[start_byte..header_end_byte].trim_end();
                let sig_tokens = extract_code_tokens(node, self.source, Some(body.id()));
                let local_key = self.unique_key(format!("mod::{full_mod}"));
                self.symbols.push(ExtractedSymbol {
                    local_key,
                    name: format!("mod {name}"),
                    container: mod_prefix.map(str::to_string),
                    kind: SymbolKind::Module,
                    visibility: extract_visibility(node, self.source),
                    line_range: header_start_line..header_end_line + 1,
                    extra_covered_lines: vec![closing_line],
                    byte_range: start_byte..header_end_byte,
                    signature: sig_tokens.clone(),
                    source: header_src.to_string(),
                    code_tokens: sig_tokens,
                    normalized_body: normalize_whitespace(header_src),
                    refs: Vec::new(),
                    impl_target_type: None,
                    is_test: mod_is_test,
                });
            }

            self.walk_item_list(body, Some(&full_mod), None, None, mod_is_test);
        } else {
            self.push_simple_item(
                node,
                leading,
                SymbolKind::Module,
                format!("mod {name}"),
                mod_prefix,
                None,
                None,
                mod_is_test,
                Vec::new(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_function_item(
        &mut self,
        node: Node,
        leading: &[Node],
        kind: SymbolKind,
        name: String,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        impl_target_type: Option<&str>,
        is_test: bool,
    ) {
        let raw_start = leading
            .first()
            .map(|a| a.start_byte())
            .unwrap_or_else(|| node.start_byte());
        let start_byte = line_start_byte(self.source, raw_start);
        let end_byte = node.end_byte();
        let start_line = leading
            .first()
            .map(|a| a.start_position().row + 1)
            .unwrap_or_else(|| node.start_position().row + 1);
        let end_line = node.end_position().row + 1;

        let raw = &self.source[start_byte..end_byte];
        let body_id = node.child_by_field_name("body").map(|b| b.id());
        // Token-level signature (formatting-insensitive: rustfmt line-wraps produce identical tokens!)
        let signature = extract_code_tokens(node, self.source, body_id);
        let code_tokens = extract_code_tokens(node, self.source, None);

        let visibility = extract_visibility(node, self.source);
        let container = impl_container.or(mod_prefix).map(str::to_string);
        let base_key = match &container {
            Some(c) => format!("{c}::{name}"),
            None => name.clone(),
        };
        let local_key = self.unique_key(base_key);

        let mut refs = collect_references(node, self.source, None);
        self.type_receivers(node, &mut refs);

        self.symbols.push(ExtractedSymbol {
            local_key,
            name,
            container,
            kind,
            visibility,
            line_range: start_line..end_line + 1,
            extra_covered_lines: Vec::new(),
            byte_range: start_byte..end_byte,
            signature,
            source: raw.to_string(),
            code_tokens,
            normalized_body: normalize_whitespace(raw),
            refs,
            impl_target_type: impl_target_type.map(str::to_string),
            is_test,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_simple_item(
        &mut self,
        node: Node,
        leading: &[Node],
        kind: SymbolKind,
        name: String,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        impl_target_type: Option<&str>,
        is_test: bool,
        extra_covered_lines: Vec<usize>,
    ) {
        let raw_start = leading
            .first()
            .map(|a| a.start_byte())
            .unwrap_or_else(|| node.start_byte());
        let start_byte = line_start_byte(self.source, raw_start);
        let end_byte = node.end_byte();
        let start_line = leading
            .first()
            .map(|a| a.start_position().row + 1)
            .unwrap_or_else(|| node.start_position().row + 1);
        let end_line = node.end_position().row + 1;

        let raw = &self.source[start_byte..end_byte];
        let visibility = if kind == SymbolKind::Impl {
            Visibility::Unknown
        } else {
            extract_visibility(node, self.source)
        };
        let container = impl_container.or(mod_prefix).map(str::to_string);
        let base_key = match &container {
            Some(c) => format!("{c}::{name}"),
            None => name.clone(),
        };
        let local_key = self.unique_key(base_key);

        let code_tokens = extract_code_tokens(node, self.source, None);
        let signature = match kind {
            SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Union
            | SymbolKind::Trait
            | SymbolKind::TypeAlias
            | SymbolKind::ReExport => code_tokens.clone(),
            _ => {
                let first_line = self.node_text(node).lines().next().unwrap_or("");
                normalize_whitespace(first_line)
            }
        };

        let refs = collect_references(node, self.source, None);

        self.symbols.push(ExtractedSymbol {
            local_key,
            name,
            container,
            kind,
            visibility,
            line_range: start_line..end_line + 1,
            extra_covered_lines,
            byte_range: start_byte..end_byte,
            signature,
            source: raw.to_string(),
            code_tokens,
            normalized_body: normalize_whitespace(raw),
            refs,
            impl_target_type: impl_target_type.map(str::to_string),
            is_test,
        });
    }
}

/// Walks back to the beginning of the line containing `byte_idx` so indented items preserve indentation.
fn line_start_byte(source: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(source.len());
    match source[..clamped].rfind('\n') {
        Some(pos) => pos + 1,
        None => 0,
    }
}

/// Extracts AST leaf tokens excluding comments and trailing commas before closing delimiters,
/// giving formatting-insensitive code & signature comparisons (`rustfmt` line-wraps compare equal!).
fn extract_code_tokens(root: Node, source: &str, skip_node_id: Option<usize>) -> String {
    let mut tokens: Vec<&str> = Vec::new();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        if Some(node.id()) == skip_node_id {
            continue;
        }
        let kind = node.kind();
        if kind == "line_comment" || kind == "block_comment" {
            continue;
        }
        if node.child_count() == 0 {
            let txt = source[node.byte_range()].trim();
            if !txt.is_empty() {
                tokens.push(txt);
            }
            continue;
        }
        // Push children in reverse so pop order is left-to-right
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        for ch in children.into_iter().rev() {
            stack.push(ch);
        }
    }

    // Normalize optional trailing commas before `)` / `]` / `}` / `>` so rustfmt wrap diffs match!
    let mut normalized: Vec<&str> = Vec::with_capacity(tokens.len());
    for i in 0..tokens.len() {
        if tokens[i] == ","
            && matches!(
                tokens.get(i + 1).copied(),
                Some(")") | Some("]") | Some("}") | Some(">")
            )
        {
            continue;
        }
        normalized.push(tokens[i]);
    }
    normalized.join(" ")
}

fn is_outer_doc_comment(text: &str) -> bool {
    let t = text.trim_start();
    (t.starts_with("///") && !t.starts_with("////"))
        || (t.starts_with("/**") && !t.starts_with("/***") && !t.starts_with("/**!"))
}

fn field_name(node: Node, source: &str) -> Option<String> {
    node.child_by_field_name("name")
        .map(|n| source[n.byte_range()].trim().to_string())
}

fn extract_visibility(node: Node, source: &str) -> Visibility {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            let text = source[child.byte_range()].trim();
            if text == "pub" {
                return Visibility::Public;
            }
            return Visibility::Crate;
        }
    }
    Visibility::Private
}

fn is_test_fn_attribute(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "#[test]"
        || compact.contains("::test]")
        || compact.contains("::test(")
        || compact.contains("rstest")
        || compact.contains("proptest")
}

fn is_cfg_test_attribute(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("cfg(test)")
        || compact.contains("cfg(any(test,")
        || compact.contains(",test))")
        || compact.contains(",test,")
}

/// Keeps normalized generics for stable impl keys (`From<u8>` vs `From<u32>`).
fn normalize_type_key(raw: &str) -> String {
    let compact = normalize_whitespace(raw);
    compact
        .replace(" < ", "<")
        .replace(" <", "<")
        .replace("< ", "<")
        .replace(" >", ">")
        .replace(" ,", ",")
        .replace(" :: ", "::")
}

/// Strips generics and path prefix for linking to the base struct/enum/trait type name.
fn simplify_type_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let before_generics = trimmed.split('<').next().unwrap_or(trimmed).trim();
    before_generics
        .rsplit("::")
        .next()
        .unwrap_or(before_generics)
        .trim()
        .to_string()
}

fn first_macro_arg_ident(node: Node, source: &str) -> Option<String> {
    let tt = node.child_by_field_name("token_tree")?;
    let mut stack = vec![tt];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "identifier" || cur.kind() == "type_identifier" {
            let word = source[cur.byte_range()].trim();
            if word.len() >= 2 && !is_noisy_ident(word) {
                return Some(word.to_string());
            }
        }
        let mut cursor = cur.walk();
        let children: Vec<Node> = cur.children(&mut cursor).collect();
        for ch in children.into_iter().rev() {
            stack.push(ch);
        }
    }
    None
}

/// Collects references (calls, types, constants, paths) from an AST subtree in source order,
/// remembering how each was qualified so the graph can tell `Foo::new` from `Bar::new`.
fn collect_references(root: Node, source: &str, skip_node_id: Option<usize>) -> Vec<RefSite> {
    let mut out = RefCollector {
        source,
        sites: Vec::new(),
    };
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        if Some(node.id()) == skip_node_id {
            continue;
        }
        let mut descend: Vec<Node> = Vec::new();
        match node.kind() {
            "attribute_item" | "inner_attribute_item" | "line_comment" | "block_comment" => {}
            "type_identifier" => out.push(node, RefQual::Bare, false),
            // Locals can't be told apart from globals by name, except by the constant convention
            "identifier" => {
                if is_const_name(out.text(node)) {
                    out.push(node, RefQual::Bare, false);
                }
            }
            "scoped_identifier" => descend.extend(out.scoped(node, false)),
            "call_expression" => {
                let mut func = node.child_by_field_name("function");
                if let Some(f) = func.filter(|f| f.kind() == "generic_function") {
                    descend.extend(f.child_by_field_name("type_arguments"));
                    func = f.child_by_field_name("function");
                }
                if let Some(f) = func {
                    match f.kind() {
                        "identifier" => out.push(f, RefQual::Bare, true),
                        "scoped_identifier" => descend.extend(out.scoped(f, true)),
                        "field_expression" => {
                            let value = f.child_by_field_name("value");
                            let qual = if value.is_some_and(|v| v.kind() == "self") {
                                RefQual::SelfType
                            } else {
                                RefQual::Method(receiver_hint(value.map_or("", |v| out.text(v))))
                            };
                            // Receiver first: `a.b().c()` runs `b` before `c`
                            if let Some(v) = value {
                                out.sites
                                    .extend(collect_references(v, source, skip_node_id));
                            }
                            if let Some(name) = f.child_by_field_name("field") {
                                out.push(name, qual, true);
                            }
                        }
                        _ => descend.push(f),
                    }
                }
                descend.extend(node.child_by_field_name("arguments"));
            }
            "macro_invocation" => {
                if let Some(m) = node.child_by_field_name("macro") {
                    let last = out.text(m).rsplit("::").next().unwrap_or("").trim();
                    if is_meaningful_ident(last) {
                        out.sites.push(RefSite {
                            name: format!("{last}!"),
                            qual: RefQual::Bare,
                            is_call: true,
                            line: m.start_position().row + 1,
                        });
                    }
                }
                let mut cursor = node.walk();
                descend.extend(
                    node.children(&mut cursor)
                        .filter(|c| c.kind() == "token_tree"),
                );
            }
            "token_tree" => {
                out.token_tree(node);
                let mut cursor = node.walk();
                descend.extend(
                    node.children(&mut cursor)
                        .filter(|c| c.kind() == "token_tree"),
                );
            }
            _ => {
                let mut cursor = node.walk();
                descend.extend(node.children(&mut cursor));
            }
        }
        stack.extend(descend.into_iter().rev());
    }

    out.sites
}

struct RefCollector<'a> {
    source: &'a str,
    sites: Vec<RefSite>,
}

impl<'a> RefCollector<'a> {
    fn text(&self, node: Node) -> &'a str {
        &self.source[node.byte_range()]
    }

    fn push(&mut self, node: Node, qual: RefQual, is_call: bool) {
        let name = self.text(node);
        // A qualifier disambiguates names like `new` that would be meaningless on their own
        let precise = match &qual {
            RefQual::SelfType | RefQual::Path(_) | RefQual::On(_) => true,
            RefQual::Method(receiver) => !receiver.is_empty(),
            RefQual::Bare => false,
        };
        if name == "Self" || !(is_meaningful_ident(name) || precise && name.len() >= 2) {
            return;
        }
        self.sites.push(RefSite {
            name: name.to_string(),
            qual,
            is_call,
            line: node.start_position().row + 1,
        });
    }

    /// Records `path::name`, returning a nested path node that still needs visiting.
    fn scoped<'t>(&mut self, node: Node<'t>, is_call: bool) -> Option<Node<'t>> {
        let name = node.child_by_field_name("name")?;
        let path = node.child_by_field_name("path");
        let qual = path
            .map(|p| path_qualifier(self.text(p)))
            .unwrap_or(RefQual::Bare);
        if let Some(p) = path.filter(|p| p.kind() == "identifier") {
            if self.text(p).starts_with(|c: char| c.is_ascii_uppercase()) {
                self.push(p, RefQual::Bare, false);
            }
        }
        self.push(name, qual, is_call);
        path.filter(|p| p.kind() != "identifier")
    }

    /// Macro arguments are raw tokens, so calls are recovered from `name (`, `. name (`, `A :: b`.
    fn token_tree(&mut self, node: Node) {
        let mut cursor = node.walk();
        let kids: Vec<Node> = node.children(&mut cursor).collect();
        for (i, kid) in kids.iter().enumerate() {
            if kid.kind() != "identifier" && kid.kind() != "type_identifier" {
                continue;
            }
            let at = |off: isize| {
                i.checked_add_signed(off)
                    .and_then(|j| kids.get(j))
                    .map(|n| self.text(*n))
                    .unwrap_or("")
            };
            let text = at(0);
            let is_call = kids
                .get(i + 1)
                .is_some_and(|n| n.kind() == "token_tree" && self.text(*n).starts_with('('));
            let qual = match (at(-1), at(-2)) {
                ("::", q) if !q.is_empty() => path_qualifier(q),
                (".", "self") => RefQual::SelfType,
                (".", receiver) => RefQual::Method(receiver_hint(receiver)),
                _ => RefQual::Bare,
            };
            let named = text.starts_with(|c: char| c.is_ascii_uppercase());
            if is_call || (named && !matches!(qual, RefQual::Method(_))) {
                self.push(*kid, qual, is_call);
            }
        }
    }
}

/// Names what a receiver holds: `grid.lock()` -> `grid`, `self.depth_grid` -> `.depth_grid`,
/// `world.chunk_map()` -> `chunk_map`. The leading dot marks a field.
fn receiver_hint(receiver: &str) -> String {
    const SAME_VALUE: [&str; 16] = [
        "lock", "read", "write", "borrow", "borrow_mut", "as_ref", "as_mut", "as_deref", "clone",
        "unwrap", "expect", "upgrade", "load", "deref", "blocking_read", "blocking_write",
    ];
    let mut rest = receiver.trim();
    loop {
        rest = rest.trim_end_matches(['?', ' ', '\n']);
        rest = rest.strip_suffix(".await").unwrap_or(rest);
        let Some(inner) = rest.strip_suffix(')') else {
            break;
        };
        // The matching parenthesis, not the innermost one
        let mut depth = 1;
        let open = inner.char_indices().rev().find_map(|(i, c)| {
            depth += i32::from(c == ')') - i32::from(c == '(');
            (depth == 0).then_some(i)
        });
        let Some(open) = open else {
            return String::new();
        };
        let callee = inner[..open].trim_end();
        match callee.rsplit_once('.') {
            Some((before, method)) if SAME_VALUE.contains(&method.trim()) => {
                rest = before.trim_end();
            }
            _ => return last_ident(callee).to_string(),
        }
    }
    let name = last_ident(rest);
    let is_field = rest[..rest.len() - name.len()].trim_end().ends_with('.');
    format!("{}{name}", if is_field && !name.is_empty() { "." } else { "" })
}

fn last_ident(text: &str) -> &str {
    text.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("")
}

/// The type a method call on this type reaches: `&Arc<Mutex<World>>` -> `World`.
fn receiver_type(node: Node, source: &str) -> Option<String> {
    const TRANSPARENT: [&str; 16] = [
        "Arc", "Rc", "Box", "Weak", "Option", "Result", "Cow", "Pin", "Mutex", "RwLock",
        "SyncMutex", "SyncRwLock", "RefCell", "Ref", "RefMut", "OnceLock",
    ];
    let text = |n: Node| source[n.byte_range()].to_string();
    match node.kind() {
        "type_identifier" | "primitive_type" => Some(text(node)),
        "scoped_type_identifier" => node.child_by_field_name("name").map(text),
        "reference_type" => receiver_type(node.child_by_field_name("type")?, source),
        "abstract_type" | "dynamic_type" => {
            receiver_type(node.child_by_field_name("trait")?, source)
        }
        "generic_type" => {
            let base = receiver_type(node.child_by_field_name("type")?, source)?;
            if !TRANSPARENT.contains(&base.as_str()) {
                return Some(base);
            }
            let args = node.child_by_field_name("type_arguments")?;
            let mut cursor = args.walk();
            args.named_children(&mut cursor)
                .find(|c| c.kind() != "lifetime")
                .and_then(|c| receiver_type(c, source))
        }
        _ => None,
    }
}

/// Names with exactly one known type; conflicting or unknown types drop the name.
#[derive(Default)]
struct TypeNames(HashMap<String, Option<String>>);

impl TypeNames {
    fn add(&mut self, name: &str, ty: Option<String>) {
        self.0
            .entry(name.to_string())
            .and_modify(|known| {
                if *known != ty {
                    *known = None;
                }
            })
            .or_insert(ty);
    }

    fn get(&self, name: &str) -> Option<&String> {
        self.0.get(name)?.as_ref()
    }
}

/// Every struct field in the file by name.
fn field_types(root: Node, source: &str) -> TypeNames {
    let mut out = TypeNames::default();
    walk(root, &mut |node| {
        if node.kind() == "field_declaration" {
            if let (Some(name), Some(ty)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("type"),
            ) {
                out.add(&source[name.byte_range()], receiver_type(ty, source));
            }
        }
    });
    out
}

/// `<N: Noise>` and `where N: Noise` anywhere in the file.
fn generic_bounds(root: Node, source: &str) -> TypeNames {
    let mut out = TypeNames::default();
    walk(root, &mut |node| {
        let name = match node.kind() {
            "type_parameter" => node.child_by_field_name("name"),
            "where_predicate" => node.child_by_field_name("left"),
            _ => None,
        };
        let (Some(name), Some(bounds)) = (name, node.child_by_field_name("bounds")) else {
            return;
        };
        let mut cursor = bounds.walk();
        let first = bounds
            .named_children(&mut cursor)
            .find_map(|b| receiver_type(b, source));
        out.add(&source[name.byte_range()], first);
    });
    out
}

/// Parameters and `let`s whose type is written down or obvious from `Type::new(..)`.
fn local_types(function: Node, source: &str) -> TypeNames {
    let mut out = TypeNames::default();
    walk(function, &mut |node| {
        if !matches!(node.kind(), "parameter" | "let_declaration") {
            return;
        }
        let Some(pattern) = node.child_by_field_name("pattern") else {
            return;
        };
        let name = source[pattern.byte_range()]
            .trim_start_matches("mut ")
            .trim();
        let ty = match node.child_by_field_name("type") {
            Some(ty) => receiver_type(ty, source),
            None => node
                .child_by_field_name("value")
                .and_then(|v| constructed_type(v, source)),
        };
        out.add(name, ty);
    });
    out
}

/// `Foo::new(..)` and `Foo { .. }` -> `Foo`
fn constructed_type(value: Node, source: &str) -> Option<String> {
    let name = match value.kind() {
        "struct_expression" => value.child_by_field_name("name")?,
        "call_expression" => {
            let function = value.child_by_field_name("function")?;
            // `Foo::new(..).with_bar(..)` is still a `Foo`
            if function.kind() == "field_expression" {
                let step = function.child_by_field_name("field")?;
                if !source[step.byte_range()].starts_with("with_") {
                    return None;
                }
                return constructed_type(function.child_by_field_name("value")?, source);
            }
            let method = function.child_by_field_name("name")?;
            let method = &source[method.byte_range()];
            let builds = ["new", "with", "from", "default", "open", "empty"]
                .iter()
                .any(|p| method.starts_with(p));
            if function.kind() != "scoped_identifier" || !builds {
                return None;
            }
            function.child_by_field_name("path")?
        }
        _ => return None,
    };
    let text = source[name.byte_range()].split('<').next()?;
    let last = text.trim_end_matches(':').rsplit("::").next()?.trim();
    let is_type = last.starts_with(|c: char| c.is_ascii_uppercase()) && last != "Self";
    is_type.then(|| last.to_string())
}

fn walk<'t>(root: Node<'t>, visit: &mut impl FnMut(Node<'t>)) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        visit(node);
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
}

fn path_qualifier(path: &str) -> RefQual {
    let base = path.split('<').next().unwrap_or(path).trim_end_matches(':');
    let last = base.rsplit("::").next().unwrap_or(base).trim();
    match last {
        "Self" => RefQual::SelfType,
        "" => RefQual::Bare,
        _ => RefQual::Path(last.to_string()),
    }
}

fn is_const_name(name: &str) -> bool {
    name.len() >= 3
        && name.chars().any(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_meaningful_ident(ident: &str) -> bool {
    ident.len() >= 3 && !is_noisy_ident(ident)
}

pub fn is_noisy_ident(ident: &str) -> bool {
    matches!(
        ident,
        // Rust keywords & receiver identifiers
        "self"
            | "Self"
            | "super"
            | "crate"
            | "true"
            | "false"
            | "pub"
            | "mod"
            | "use"
            | "let"
            | "mut"
            | "ref"
            | "const"
            | "static"
            | "async"
            | "await"
            | "move"
            | "where"
            | "match"
            | "return"
            | "break"
            | "continue"
            | "while"
            | "loop"
            | "else"
            | "for"
            | "impl"
            | "trait"
            | "struct"
            | "enum"
            | "type"
            | "unsafe"
            | "extern"
            | "dyn"
            // Rust primitives & std types
            | "bool"
            | "char"
            | "str"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "f32"
            | "f64"
            | "Option"
            | "Result"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "Vec"
            | "String"
            | "Box"
            | "Arc"
            | "Rc"
            | "Cell"
            | "RefCell"
            | "Mutex"
            | "RwLock"
            | "HashMap"
            | "HashSet"
            | "BTreeMap"
            | "BTreeSet"
            | "VecDeque"
            | "Cow"
            | "Path"
            | "PathBuf"
            | "Pin"
            | "Future"
            | "PhantomData"
            | "Duration"
            | "Instant"
            | "Error"
            | "Display"
            | "Debug"
            | "Clone"
            | "Copy"
            | "Default"
            | "PartialEq"
            | "Eq"
            | "PartialOrd"
            | "Ord"
            | "Hash"
            | "Send"
            | "Sync"
            | "Sized"
            | "Drop"
            | "From"
            | "Into"
            | "TryFrom"
            | "TryInto"
            | "AsRef"
            | "AsMut"
            | "Deref"
            | "DerefMut"
            | "Iterator"
            | "IntoIterator"
            | "Serialize"
            | "Deserialize"
            // Ultra-common std trait/collection methods (keep domain methods like encode/decode/save/load/flush!)
            | "new"
            | "default"
            | "clone"
            | "from"
            | "into"
            | "try_from"
            | "try_into"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_else"
            | "unwrap_or_default"
            | "expect"
            | "ok"
            | "err"
            | "is_some"
            | "is_none"
            | "is_ok"
            | "is_err"
            | "len"
            | "is_empty"
            | "empty"
            | "exists"
            | "push"
            | "pop"
            | "insert"
            | "remove"
            | "get"
            | "get_mut"
            | "contains"
            | "contains_key"
            | "clear"
            | "extend"
            | "iter"
            | "iter_mut"
            | "into_iter"
            | "map"
            | "and_then"
            | "or_else"
            | "filter"
            | "filter_map"
            | "flat_map"
            | "collect"
            | "any"
            | "all"
            | "find"
            | "count"
            | "next"
            | "take"
            | "skip"
            | "zip"
            | "enumerate"
            | "fmt"
            | "drop"
            | "as_ref"
            | "as_mut"
            | "as_str"
            | "as_slice"
            | "to_string"
            | "to_owned"
            | "to_vec"
            | "into_boxed_slice"
            | "lock"
            | "fetch_add"
            | "fetch_sub"
            | "join"
            | "min"
            | "max"
            | "clamp"
            | "saturating_add"
            | "saturating_sub"
            | "checked_add"
            | "checked_sub"
            | "with_capacity"
            | "entry"
            | "or_insert"
            | "or_default"
            | "keys"
            | "values"
            | "retain"
            | "sort"
            | "sort_by"
            | "dedup"
            | "split"
            | "trim"
            | "starts_with"
            | "ends_with"
            | "replace"
            | "format"
            | "println"
            | "eprintln"
            | "debug"
            | "info"
            | "warn"
            | "error"
            | "trace"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "vec"
            | "todo"
            | "unimplemented"
            | "unreachable"
            | "panic"
            | "matches"
            | "cfg"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_structs_impls_methods_doc_comments_and_tests() {
        let src = r#"
use std::io;
pub use crate::region::RegionEntry;

/// Stores chunk data on disk.
#[derive(Debug)]
pub struct RegionStore {
    pub path: String,
}

impl RegionStore {
    /// Saves a chunk synchronously.
    pub fn save_chunk(&mut self, id: u64) -> io::Result<()> {
        let _ = RegionEntry::new();
        self.flush_buffer(id)
    }

    fn flush_buffer(&mut self, id: u64) -> io::Result<()> {
        let _ = id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_ok() {
        let _ = 1;
    }
}
"#;
        let adapter = RustAdapter::new();
        let syms = adapter.extract_symbols("steel-core/src/world/region.rs", src);

        // pub use is extracted as a public ReExport
        assert!(
            syms.iter()
                .any(|s| s.kind == SymbolKind::ReExport && s.visibility == Visibility::Public)
        );
        // Doc comment attached to save_chunk AND indentation preserved on line 1
        let save = syms.iter().find(|s| s.name == "save_chunk").unwrap();
        assert!(save.source.starts_with("    /// Saves a chunk synchronously."));
        let has = |name: &str, qual: RefQual| {
            save.refs.iter().any(|r| r.name == name && r.qual == qual)
        };
        assert!(has("flush_buffer", RefQual::SelfType));
        assert!(has("RegionEntry", RefQual::Bare));
        assert!(has("new", RefQual::Path("RegionEntry".into())));
        assert_eq!(save.impl_target_type.as_deref(), Some("RegionStore"));
    }

    #[test]
    fn references_cover_constants_macros_and_call_order() {
        let src = "fn go(w: &World) {\n    let a = w.first(MAX_POWER).second();\n    assert_eq!(helper(a), Shape::area(a));\n}\n";
        let syms = RustAdapter::new().extract_symbols("src/lib.rs", src);
        let seen: Vec<(&str, usize)> = syms[0].refs.iter().map(|r| (r.name.as_str(), r.line)).collect();
        let pos = |n: &str| seen.iter().position(|(s, _)| *s == n).unwrap_or_else(|| panic!("{n} missing in {seen:?}"));
        assert!(pos("first") < pos("second"));
        assert_eq!(seen[pos("MAX_POWER")].1, 2);
        assert_eq!(seen[pos("helper")].1, 3);
        assert!(syms[0].refs.iter().any(|r| r.name == "area" && r.qual == RefQual::Path("Shape".into())));
    }

    #[test]
    fn receivers_carry_the_type_the_code_spells_out() {
        let src = "struct S { grid: Arc<Mutex<Grid>> }\nimpl S {\n    fn go(&self, w: &Arc<World>, other: Thing, n: &N) where N: Noise {\n        n.find_f();\n        let mut b = Buffer::new(1);\n        self.grid.lock().find_a();\n        w.find_b();\n        b.find_c();\n        w.chunk_map().find_d();\n        let other = x();\n        other.find_e();\n    }\n}\n";
        let syms = RustAdapter::new().extract_symbols("src/lib.rs", src);
        let go = syms.iter().find(|s| s.name == "go").unwrap();
        let qual = |n: &str| go.refs.iter().find(|r| r.name == n).unwrap().qual.clone();
        assert_eq!(qual("find_a"), RefQual::On("Grid".into()));
        assert_eq!(qual("find_b"), RefQual::On("World".into()));
        assert_eq!(qual("find_c"), RefQual::On("Buffer".into()));
        assert_eq!(qual("find_d"), RefQual::Method("chunk_map".into()));
        assert_eq!(qual("find_f"), RefQual::On("Noise".into()));
        // Shadowed with an unknown type: don't pretend to know
        assert_eq!(qual("find_e"), RefQual::Method("other".into()));
    }

    #[test]
    fn generic_impls_have_distinct_keys() {
        let src = r#"
struct X(u64);
impl From<u8> for X {
    fn from(v: u8) -> Self { X(v as u64) }
}
impl From<u32> for X {
    fn from(v: u32) -> Self { X(v as u64) }
}
"#;
        let adapter = RustAdapter::new();
        let syms = adapter.extract_symbols("src/lib.rs", src);
        let keys: Vec<&str> = syms
            .iter()
            .filter(|s| s.name == "from")
            .map(|s| s.local_key.as_str())
            .collect();
        assert_eq!(keys, vec!["From<u8> for X::from", "From<u32> for X::from"]);
    }

    #[test]
    fn rustfmt_signature_reflow_has_identical_signature_tokens() {
        let a = "pub fn foo(alpha: u64, beta: u64) -> bool { alpha > beta }";
        let b = "pub fn foo(\n    alpha: u64,\n    beta: u64,\n) -> bool {\n    alpha > beta\n}";
        let adapter = RustAdapter::new();
        let sa = &adapter.extract_symbols("src/lib.rs", a)[0];
        let sb = &adapter.extract_symbols("src/lib.rs", b)[0];
        assert_eq!(sa.signature, sb.signature);
        assert_eq!(sa.code_tokens, sb.code_tokens);
    }
}
