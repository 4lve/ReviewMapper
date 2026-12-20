use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser};

use crate::lang::{LanguageAdapter, normalize_whitespace};
use crate::model::{ExtractedSymbol, SymbolKind, Visibility};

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

        let file_is_test = path.contains("/tests/")
            || path.starts_with("tests/")
            || path.ends_with("_test.rs")
            || path.ends_with("_tests.rs");

        let mut ctx = ExtractCtx {
            source,
            symbols: Vec::new(),
            key_counts: HashMap::new(),
        };

        ctx.walk_item_list(tree.root_node(), None, None, file_is_test);
        ctx.symbols
    }

    fn infer_crate_and_module(&self, path: &str) -> (String, String) {
        // Common Cargo workspace layouts:
        //   steel-core/src/world/region.rs -> ("steel-core", "world::region")
        //   crates/foo/src/lib.rs          -> ("foo", "lib")
        //   src/analyze.rs                 -> ("root", "analyze")
        if let Some((before_src, after_src)) = path.split_once("/src/") {
            let crate_name = before_src
                .rsplit('/')
                .next()
                .unwrap_or(before_src)
                .to_string();
            let module = path_to_rust_module(after_src);
            return (crate_name, module);
        }
        if let Some(after_src) = path.strip_prefix("src/") {
            return ("root".to_string(), path_to_rust_module(after_src));
        }
        if let Some((before_tests, after_tests)) = path.split_once("/tests/") {
            let crate_name = before_tests
                .rsplit('/')
                .next()
                .unwrap_or(before_tests)
                .to_string();
            let module = format!("tests::{}", path_to_rust_module(after_tests));
            return (crate_name, module);
        }
        if let Some(after_tests) = path.strip_prefix("tests/") {
            return (
                "root".to_string(),
                format!("tests::{}", path_to_rust_module(after_tests)),
            );
        }

        let first = path.split('/').next().unwrap_or("root");
        if path.contains('/') {
            (first.to_string(), path_to_rust_module(path))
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

    fn node_text(&self, node: Node) -> &'a str {
        &self.source[node.byte_range()]
    }

    /// Walks siblings in a module / source file / impl body, grouping contiguous `use` statements
    /// and attaching leading `attribute_item`s (like `#[derive]`, `#[test]`, `#[cfg(test)]`) to items.
    fn walk_item_list(
        &mut self,
        parent: Node,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        in_test: bool,
    ) {
        let mut cursor = parent.walk();
        let children: Vec<Node> = parent.children(&mut cursor).collect();

        let mut pending_attrs: Vec<Node> = Vec::new();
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
            let start_byte = first.start_byte();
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
            this.symbols.push(ExtractedSymbol {
                local_key,
                name,
                container: mod_prefix.map(str::to_string),
                kind: SymbolKind::Imports,
                visibility: Visibility::Private,
                line_range: start_line..end_line + 1,
                byte_range: start_byte..end_byte,
                signature: "use ...".to_string(),
                source: raw.to_string(),
                normalized_body: normalize_whitespace(raw),
                references: Vec::new(),
                is_test: in_test,
            });
            uses.clear();
        };

        for child in children {
            let kind = child.kind();

            // Skip trivia tokens, punctuation, and comments when tracking attributes/uses
            if kind == "line_comment"
                || kind == "block_comment"
                || kind == "{"
                || kind == "}"
                || kind == ";"
            {
                continue;
            }

            if kind == "attribute_item" {
                flush_uses(self, &mut use_run, mod_prefix, in_test);
                pending_attrs.push(child);
                continue;
            }

            if kind == "use_declaration" && pending_attrs.is_empty() && impl_container.is_none() {
                use_run.push(child);
                continue;
            }

            flush_uses(self, &mut use_run, mod_prefix, in_test);

            let attrs = std::mem::take(&mut pending_attrs);
            let attr_has_test = attrs.iter().any(|a| is_test_attribute(self.node_text(*a)));
            let item_is_test = in_test || attr_has_test;

            match kind {
                "use_declaration" => {
                    // Attributed `use` (e.g. `#[cfg(...)] use ...;`)
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Imports,
                        "imports".to_string(),
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "struct_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<struct>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Struct,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "enum_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<enum>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Enum,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "trait_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<trait>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Trait,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "function_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<fn>".into());
                    let sym_kind = if item_is_test && attr_has_test {
                        SymbolKind::Test
                    } else if impl_container.is_some() {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    self.push_function_item(
                        child,
                        &attrs,
                        sym_kind,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "const_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<const>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Const,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "static_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<static>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Static,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "type_item" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<type>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::TypeAlias,
                        name,
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "macro_definition" => {
                    let name = field_name(child, self.source).unwrap_or_else(|| "<macro>".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Macro,
                        format!("{name}!"),
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "macro_invocation" => {
                    let name = child
                        .child_by_field_name("macro")
                        .map(|n| self.node_text(n).trim().to_string())
                        .unwrap_or_else(|| "macro".into());
                    self.push_simple_item(
                        child,
                        &attrs,
                        SymbolKind::Macro,
                        format!("{name}!"),
                        mod_prefix,
                        impl_container,
                        item_is_test,
                    );
                }
                "impl_item" => {
                    self.handle_impl_item(child, &attrs, mod_prefix, item_is_test);
                }
                "mod_item" => {
                    self.handle_mod_item(child, &attrs, mod_prefix, item_is_test);
                }
                _ => {}
            }
        }

        flush_uses(self, &mut use_run, mod_prefix, in_test);
    }

    fn handle_impl_item(
        &mut self,
        node: Node,
        attrs: &[Node],
        mod_prefix: Option<&str>,
        in_test: bool,
    ) {
        let type_name = node
            .child_by_field_name("type")
            .map(|n| simplify_type_name(self.node_text(n)))
            .unwrap_or_else(|| "<impl>".into());
        let trait_name = node
            .child_by_field_name("trait")
            .map(|n| simplify_type_name(self.node_text(n)));

        let impl_label = match &trait_name {
            Some(tr) => format!("{tr} for {type_name}"),
            None => type_name.clone(),
        };

        let container = match mod_prefix {
            Some(m) => format!("{m}::{impl_label}"),
            None => impl_label.clone(),
        };

        let body = node.child_by_field_name("body");
        let has_children = body
            .map(|b| b.named_child_count() > 0)
            .unwrap_or(false);

        if let Some(body_node) = body {
            if has_children {
                // Emit impl header as its own lightweight item ONLY covering header lines (before `{`)
                // so changes to `impl Foo` bounds/traits are captured without swallowing method diffs.
                let start_byte = attrs
                    .first()
                    .map(|a| a.start_byte())
                    .unwrap_or_else(|| node.start_byte());
                let header_end_byte = body_node.start_byte();
                let header_start_line = attrs
                    .first()
                    .map(|a| a.start_position().row + 1)
                    .unwrap_or_else(|| node.start_position().row + 1);
                let header_end_line = body_node.start_position().row + 1;
                if header_end_byte > start_byte {
                    let header_src = self.source[start_byte..header_end_byte].trim_end();
                    let local_key = self.unique_key(format!("impl::{container}"));
                    let mut refs = collect_references(node, self.source, Some(body_node.id()));
                    refs.push(type_name.clone());
                    if let Some(tr) = &trait_name {
                        refs.push(tr.clone());
                    }
                    dedup_vec(&mut refs);
                    self.symbols.push(ExtractedSymbol {
                        local_key,
                        name: format!("impl {impl_label}"),
                        container: mod_prefix.map(str::to_string),
                        kind: SymbolKind::Impl,
                        visibility: Visibility::Unknown,
                        line_range: header_start_line..header_end_line + 1,
                        byte_range: start_byte..header_end_byte,
                        signature: normalize_whitespace(header_src),
                        source: header_src.to_string(),
                        normalized_body: normalize_whitespace(header_src),
                        references: refs,
                        is_test: in_test,
                    });
                }

                self.walk_item_list(body_node, mod_prefix, Some(&container), in_test);
                return;
            }
        }

        // Empty marker impl (e.g. `impl Eq for Foo {}` or `unsafe impl Send for Foo {}`)
        self.push_simple_item(
            node,
            attrs,
            SymbolKind::Impl,
            format!("impl {impl_label}"),
            mod_prefix,
            None,
            in_test,
        );
    }

    fn handle_mod_item(
        &mut self,
        node: Node,
        attrs: &[Node],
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
            self.walk_item_list(body, Some(&full_mod), None, mod_is_test);
        } else {
            // External module declaration: `pub mod foo;`
            self.push_simple_item(
                node,
                attrs,
                SymbolKind::Module,
                format!("mod {name}"),
                mod_prefix,
                None,
                mod_is_test,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_function_item(
        &mut self,
        node: Node,
        attrs: &[Node],
        kind: SymbolKind,
        name: String,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        is_test: bool,
    ) {
        let start_byte = attrs
            .first()
            .map(|a| a.start_byte())
            .unwrap_or_else(|| node.start_byte());
        let end_byte = node.end_byte();
        let start_line = attrs
            .first()
            .map(|a| a.start_position().row + 1)
            .unwrap_or_else(|| node.start_position().row + 1);
        let end_line = node.end_position().row + 1;

        let raw = &self.source[start_byte..end_byte];
        let sig_end = node
            .child_by_field_name("body")
            .map(|b| b.start_byte())
            .unwrap_or(end_byte);
        let sig_raw = &self.source[node.start_byte()..sig_end];
        let signature = normalize_whitespace(sig_raw);

        let visibility = extract_visibility(node, self.source);
        let container = impl_container
            .or(mod_prefix)
            .map(str::to_string);
        let base_key = match &container {
            Some(c) => format!("{c}::{name}"),
            None => name.clone(),
        };
        let local_key = self.unique_key(base_key);

        let mut references = collect_references(node, self.source, None);
        // Link methods to their impl target type so methods and structs connect in the graph!
        if let Some(c) = impl_container {
            for target_ident in extract_impl_target_idents(c) {
                references.push(target_ident);
            }
        }
        references.retain(|r| r != &name);
        dedup_vec(&mut references);

        self.symbols.push(ExtractedSymbol {
            local_key,
            name,
            container,
            kind,
            visibility,
            line_range: start_line..end_line + 1,
            byte_range: start_byte..end_byte,
            signature,
            source: raw.to_string(),
            normalized_body: normalize_whitespace(raw),
            references,
            is_test,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_simple_item(
        &mut self,
        node: Node,
        attrs: &[Node],
        kind: SymbolKind,
        name: String,
        mod_prefix: Option<&str>,
        impl_container: Option<&str>,
        is_test: bool,
    ) {
        let start_byte = attrs
            .first()
            .map(|a| a.start_byte())
            .unwrap_or_else(|| node.start_byte());
        let end_byte = node.end_byte();
        let start_line = attrs
            .first()
            .map(|a| a.start_position().row + 1)
            .unwrap_or_else(|| node.start_position().row + 1);
        let end_line = node.end_position().row + 1;

        let raw = &self.source[start_byte..end_byte];
        let visibility = extract_visibility(node, self.source);
        let container = impl_container
            .or(mod_prefix)
            .map(str::to_string);
        let base_key = match &container {
            Some(c) => format!("{c}::{name}"),
            None => name.clone(),
        };
        let local_key = self.unique_key(base_key);

        let signature = match kind {
            SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Trait | SymbolKind::TypeAlias => {
                // For type definitions, the whole normalized definition represents its API contract
                normalize_whitespace(raw)
            }
            _ => {
                let first_line = self.node_text(node).lines().next().unwrap_or("");
                normalize_whitespace(first_line)
            }
        };

        let mut references = collect_references(node, self.source, None);
        references.retain(|r| r != &name);
        dedup_vec(&mut references);

        self.symbols.push(ExtractedSymbol {
            local_key,
            name,
            container,
            kind,
            visibility,
            line_range: start_line..end_line + 1,
            byte_range: start_byte..end_byte,
            signature,
            source: raw.to_string(),
            normalized_body: normalize_whitespace(raw),
            references,
            is_test,
        });
    }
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

fn is_test_attribute(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("cfg(test)")
        || compact == "#[test]"
        || compact.contains("::test]")
        || compact.contains("::test(")
        || compact.contains("rstest")
        || compact.contains("proptest")
}

/// Strips generics and lifetimes from an impl target type for clean display & linking.
/// e.g. `RegionStorage<'a, T>` -> `RegionStorage`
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

fn extract_impl_target_idents(container: &str) -> Vec<String> {
    let mut out = Vec::new();
    let tail = container.rsplit("::").next().unwrap_or(container);
    if let Some((tr, ty)) = tail.split_once(" for ") {
        let tr = tr.trim();
        let ty = ty.trim();
        if !tr.is_empty() && !is_noisy_ident(tr) {
            out.push(tr.to_string());
        }
        if !ty.is_empty() && !is_noisy_ident(ty) {
            out.push(ty.to_string());
        }
    } else if !tail.is_empty() && !is_noisy_ident(tail) {
        out.push(tail.to_string());
    }
    out
}

/// Collects meaningful referenced symbol names (calls, types, paths) from an AST subtree.
fn collect_references(root: Node, source: &str, skip_node_id: Option<usize>) -> Vec<String> {
    let mut refs = Vec::new();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        if Some(node.id()) == skip_node_id {
            continue;
        }

        match node.kind() {
            "type_identifier" => {
                let text = &source[node.byte_range()];
                if is_meaningful_ident(text) {
                    refs.push(text.to_string());
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(name) = extract_callee_name(func, source) {
                        if is_meaningful_ident(&name) {
                            refs.push(name);
                        }
                    }
                }
            }
            "scoped_identifier" => {
                let text = &source[node.byte_range()];
                if let Some(last) = text.rsplit("::").next() {
                    if is_meaningful_ident(last) {
                        refs.push(last.to_string());
                    }
                }
            }
            "macro_invocation" => {
                if let Some(m) = node.child_by_field_name("macro") {
                    let text = &source[m.byte_range()];
                    let last = text.rsplit("::").next().unwrap_or(text);
                    if is_meaningful_ident(last) {
                        refs.push(format!("{last}!"));
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    refs
}

fn extract_callee_name(func_node: Node, source: &str) -> Option<String> {
    match func_node.kind() {
        "identifier" => Some(source[func_node.byte_range()].to_string()),
        "field_expression" => func_node
            .child_by_field_name("field")
            .map(|f| source[f.byte_range()].to_string()),
        "scoped_identifier" => {
            let text = &source[func_node.byte_range()];
            text.rsplit("::").next().map(str::to_string)
        }
        "generic_function" => func_node
            .child_by_field_name("function")
            .and_then(|f| extract_callee_name(f, source)),
        _ => None,
    }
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
            // Ultra-common method/field names that cause false graph edges or blast hits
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
            | "from_bytes"
            | "to_bytes"
            | "encode"
            | "decode"
            | "open"
            | "close"
            | "flush"
            | "save"
            | "delete"
            | "reset"
            | "init"
            | "run"
            | "start"
            | "stop"
            | "update"
            | "build"
            | "parse"
            | "create"
            | "check"
            | "size"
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
            | "read"
            | "write"
            | "load"
            | "store"
            | "fetch_add"
            | "fetch_sub"
            | "spawn"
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

fn dedup_vec(v: &mut Vec<String>) {
    let mut seen = HashSet::new();
    v.retain(|item| seen.insert(item.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_structs_impls_methods_and_tests() {
        let src = r#"
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub struct RegionStore {
    pub path: PathBuf,
}

impl RegionStore {
    pub fn save_chunk(&mut self, id: u64) -> io::Result<()> {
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
        let names: Vec<(&str, SymbolKind, bool)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.kind, s.is_test))
            .collect();

        assert!(names.iter().any(|(n, k, t)| *n == "imports" && *k == SymbolKind::Imports && !*t));
        assert!(names.iter().any(|(n, k, t)| *n == "RegionStore" && *k == SymbolKind::Struct && !*t));
        assert!(names.iter().any(|(n, k, t)| *n == "save_chunk" && *k == SymbolKind::Method && !*t));
        assert!(names.iter().any(|(n, k, t)| *n == "flush_buffer" && *k == SymbolKind::Method && !*t));
        assert!(names.iter().any(|(n, k, t)| *n == "saves_ok" && *k == SymbolKind::Test && *t));

        let save = syms.iter().find(|s| s.name == "save_chunk").unwrap();
        assert!(save.references.contains(&"flush_buffer".to_string()));
        assert!(save.references.contains(&"RegionStore".to_string()));
        assert_eq!(
            save.signature,
            "pub fn save_chunk(&mut self, id: u64) -> io::Result<()>"
        );
    }
}
