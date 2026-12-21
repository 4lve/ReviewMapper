//! Finds where the names on a line of code are defined, in changed and unchanged code alike.

use std::collections::HashMap;

use crate::git::{git_grep_definitions, read_file_at_target};
use crate::lang::LanguageRegistry;
use crate::lang::rust::is_noisy_ident;
use crate::model::{ItemId, ReviewItem, ReviewMap, SymbolKind};

const MAX_PER_NAME: usize = 3;
const MAX_FILES: usize = 12;

#[derive(Debug, Clone)]
pub struct Definition {
    pub name: String,
    pub file_path: String,
    pub body: DefinitionBody,
}

#[derive(Debug, Clone)]
pub enum DefinitionBody {
    /// Part of this review; show its diff.
    Changed(ItemId),
    /// Source lines with their file line numbers.
    Unchanged(Vec<(usize, String)>),
}

/// A name on a line with the type or module written before it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mention {
    name: String,
    qualifier: Option<String>,
}

/// Definitions for every name on `line` (code inside `context`), in reading order.
/// `linked` are changed items the graph already knows this line refers to.
pub fn definitions_on_line(
    map: &ReviewMap,
    context: &ReviewItem,
    line: &str,
    linked: &[ItemId],
) -> Vec<Definition> {
    let mentions = mentions(line);
    let known = |m: &Mention| {
        linked
            .iter()
            .copied()
            .find(|&id| map.items[id].name == m.name)
    };

    let unknown: Vec<String> = mentions
        .iter()
        .filter(|m| known(m).is_none())
        .map(|m| m.name.clone())
        .collect();
    let mut located: HashMap<String, Vec<(String, usize)>> = HashMap::new();
    for (path, line, name) in git_grep_definitions(&map.target, &unknown).unwrap_or_default() {
        located.entry(name).or_default().push((path, line));
    }

    let mut files = FileCache {
        map,
        contents: HashMap::new(),
    };
    let mut out = Vec::new();
    for m in &mentions {
        if let Some(id) = known(m) {
            out.push(changed(&map.items[id]));
            continue;
        }
        let mut places = located.remove(&m.name).unwrap_or_default();
        places.sort_by_key(|(path, _)| distance(&context.file_path, path));
        let mut found: Vec<(bool, Definition)> = places
            .into_iter()
            .filter_map(|(path, line)| files.definition(m, &path, line))
            .collect();
        // With a qualifier, only fall back to other owners when nothing matches it
        if found.iter().any(|(exact, _)| *exact) {
            found.retain(|(exact, _)| *exact);
        }
        out.extend(found.into_iter().take(MAX_PER_NAME).map(|(_, d)| d));
    }
    out
}

fn changed(item: &ReviewItem) -> Definition {
    Definition {
        name: item.label(),
        file_path: item.file_path.clone(),
        body: DefinitionBody::Changed(item.id),
    }
}

/// Same file, then same directory, then same crate.
fn distance(from: &str, to: &str) -> (usize, String) {
    let shared = from
        .split('/')
        .zip(to.split('/'))
        .take_while(|(a, b)| a == b)
        .count();
    (usize::MAX - shared, to.to_string())
}

struct FileCache<'a> {
    map: &'a ReviewMap,
    contents: HashMap<String, Option<String>>,
}

impl FileCache<'_> {
    /// The definition of `m` at `path:line`, and whether it belongs to the written qualifier.
    fn definition(&mut self, m: &Mention, path: &str, line: usize) -> Option<(bool, Definition)> {
        let owned_by = |container: &str| match &m.qualifier {
            Some(q) => container
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|part| part == q),
            None => false,
        };
        let changed_here = self.map.items.iter().find(|i| {
            i.file_path == path
                && i.name.trim_end_matches('!') == m.name
                && i.new_line_range
                    .is_some_and(|(s, e)| (s..=e).contains(&line))
        });
        if let Some(item) = changed_here {
            let exact = owned_by(item.container.as_deref().unwrap_or(&item.module_path));
            return Some((exact, changed(item)));
        }

        if !self.contents.contains_key(path) && self.contents.len() >= MAX_FILES {
            return None;
        }
        let map = self.map;
        let source = self
            .contents
            .entry(path.to_string())
            .or_insert_with(|| read_file_at_target(&map.target, path))
            .as_deref()?;
        let registry = LanguageRegistry::default_registry();
        let adapter = registry.adapter_for(path);
        let symbol = adapter
            .extract_symbols(path, source)
            .into_iter()
            .filter(|s| s.line_range.contains(&line) && s.kind != SymbolKind::Impl)
            .min_by_key(|s| s.line_range.len())?;
        let module = adapter.infer_crate_and_module(path).1;
        let exact = owned_by(symbol.container.as_deref().unwrap_or(&module));
        let name = match &symbol.container {
            Some(c) if symbol.kind == SymbolKind::Method => format!("{c}::{}", symbol.name),
            _ => symbol.name.clone(),
        };
        let lines = symbol
            .source
            .lines()
            .enumerate()
            .map(|(i, text)| (symbol.line_range.start + i, text.to_string()))
            .collect();
        Some((
            exact,
            Definition {
                name,
                file_path: path.to_string(),
                body: DefinitionBody::Unchanged(lines),
            },
        ))
    }
}

/// Calls, types, constants and macros written on a line; locals and std staples are skipped.
fn mentions(line: &str) -> Vec<Mention> {
    let code = line.split("//").next().unwrap_or("");
    let bytes = code.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out: Vec<Mention> = Vec::new();
    let mut in_string = false;
    let mut previous: Option<(String, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
            in_string = !in_string;
        }
        if in_string || !is_word(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word(bytes[i]) {
            i += 1;
        }
        let word = &code[start..i];
        let after = &code[i..];
        let qualifier = previous
            .take()
            .filter(|(_, end)| &code[*end..start] == "::")
            .map(|(q, _)| q)
            .filter(|q| !matches!(q.as_str(), "self" | "super" | "crate" | "Self"));
        previous = Some((word.to_string(), i));

        let named = word.starts_with(|c: char| c.is_ascii_uppercase());
        let called = after.starts_with('(') || after.starts_with('!') || after.starts_with("::<");
        let known_std = is_noisy_ident(word) && qualifier.is_none();
        let defines = code[..start].trim_end().ends_with("fn");
        if (named || called) && !known_std && !defines && word.len() >= 2 {
            let mention = Mention {
                name: word.to_string(),
                qualifier,
            };
            if !out.contains(&mention) {
                out.push(mention);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_skip_locals_strings_and_std() {
        let got =
            mentions(r#"    let x = Shape::new(MAX, y).area("not_this()").unwrap(); // or(this)"#);
        let names: Vec<(&str, Option<&str>)> = got
            .iter()
            .map(|m| (m.name.as_str(), m.qualifier.as_deref()))
            .collect();
        assert_eq!(
            names,
            [
                ("Shape", None),
                ("new", Some("Shape")),
                ("MAX", None),
                ("area", None)
            ]
        );
    }
}
