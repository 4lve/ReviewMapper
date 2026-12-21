use std::collections::{HashMap, HashSet};

use crate::lang::rust::is_noisy_ident;
use crate::model::{
    ChangeKind, EdgeKind, GraphEdge, ImpactCategory, ItemId, RefQual, RefSite, ReviewItem,
    SymbolKind, Visibility,
};

/// What the graph needs to know about an item beyond the `ReviewItem` itself.
pub struct GraphInput {
    pub refs: Vec<RefSite>,
    /// References made by the previous version of the item.
    pub old_refs: Vec<RefSite>,
    /// Type that owns this method (`Foo` for both `impl Foo` and `impl Trait for Foo`).
    pub owner: Option<String>,
}

/// Links changed items to the other changed items they use, and fills in
/// `callers` / `callees` / `covering_tests` on each item.
///
/// `defined_elsewhere` holds function names that unchanged code also defines: a call to one on an
/// unknown receiver could be anything.
pub fn build_dependency_graph(
    items: &mut [ReviewItem],
    inputs: &[GraphInput],
    defined_elsewhere: &HashSet<String>,
) -> Vec<GraphEdge> {
    let resolver = Resolver::new(items, inputs, defined_elsewhere);
    let mut edges = EdgeSet::default();

    for (from, input) in inputs.iter().enumerate() {
        if let Some(owner) = &input.owner {
            if let Some(to) = resolver.owner_type(from, owner) {
                edges.add(from, to, owner, EdgeKind::Owner, None);
            }
        }
        let deleted = items[from].change_kind == ChangeKind::Deleted;
        for site in &input.refs {
            let to = resolver.resolve(from, site, |kind| {
                if deleted {
                    kind != ChangeKind::Added
                } else {
                    kind != ChangeKind::Deleted
                }
            });
            if let Some(to) = to {
                let kind = if deleted && items[to].change_kind == ChangeKind::Deleted {
                    EdgeKind::Removed
                } else {
                    EdgeKind::Uses
                };
                edges.add(from, to, &site.name, kind, Some(site.line));
            }
        }
        if !deleted {
            for site in &input.old_refs {
                if let Some(to) = resolver.resolve(from, site, |k| k == ChangeKind::Deleted) {
                    edges.add(from, to, &site.name, EdgeKind::Removed, Some(site.line));
                }
            }
        }
    }

    for (decl, imp) in resolver.trait_implementations() {
        edges.add(decl, imp, &items[decl].name, EdgeKind::Implements, None);
    }

    for e in &edges.list {
        if e.kind == EdgeKind::Implements {
            continue;
        }
        let from_test = items[e.from].category == ImpactCategory::Tests;
        let to_test = items[e.to].category == ImpactCategory::Tests;
        items[e.from].callees.push(e.to);
        if from_test && !to_test {
            // A test module's imports mention an item without exercising it
            if matches!(
                items[e.from].kind,
                SymbolKind::Function | SymbolKind::Method
            ) {
                items[e.to].covering_tests.push(e.from);
            }
        } else if e.kind != EdgeKind::Owner {
            items[e.to].callers.push(e.from);
        }
    }
    for item in items.iter_mut() {
        for list in [
            &mut item.callees,
            &mut item.callers,
            &mut item.covering_tests,
        ] {
            list.sort_unstable();
            list.dedup();
        }
    }

    edges.list
}

#[derive(Default)]
struct EdgeSet {
    list: Vec<GraphEdge>,
    index: HashMap<(ItemId, ItemId, EdgeKind), usize>,
}

impl EdgeSet {
    fn add(&mut self, from: ItemId, to: ItemId, via: &str, kind: EdgeKind, line: Option<usize>) {
        let idx = *self.index.entry((from, to, kind)).or_insert_with(|| {
            self.list.push(GraphEdge {
                from,
                to,
                via_symbol: via.to_string(),
                kind,
                lines: Vec::new(),
            });
            self.list.len() - 1
        });
        if let Some(line) = line {
            let lines = &mut self.list[idx].lines;
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
    }
}

struct Resolver<'a> {
    items: &'a [ReviewItem],
    inputs: &'a [GraphInput],
    by_name: HashMap<&'a str, Vec<ItemId>>,
    defined_elsewhere: &'a HashSet<String>,
}

impl<'a> Resolver<'a> {
    fn new(
        items: &'a [ReviewItem],
        inputs: &'a [GraphInput],
        defined_elsewhere: &'a HashSet<String>,
    ) -> Self {
        let mut by_name: HashMap<&str, Vec<ItemId>> = HashMap::new();
        for item in items {
            if !matches!(
                item.kind,
                SymbolKind::Imports
                    | SymbolKind::FileBlock
                    | SymbolKind::Impl
                    | SymbolKind::Module
                    | SymbolKind::ReExport
            ) {
                by_name.entry(&item.name).or_default().push(item.id);
            }
        }
        Self {
            items,
            inputs,
            by_name,
            defined_elsewhere,
        }
    }

    fn visible(&self, from: ItemId, to: ItemId) -> bool {
        let (a, b) = (&self.items[from], &self.items[to]);
        match b.visibility {
            // Trait and trait-impl methods carry no `pub` but are callable wherever the trait is
            Visibility::Private if b.kind == SymbolKind::Method => a.crate_name == b.crate_name,
            Visibility::Private => a.file_path == b.file_path || is_ancestor_module(b, a),
            Visibility::Crate => a.crate_name == b.crate_name,
            Visibility::Public | Visibility::Unknown => true,
        }
    }

    fn owner_type(&self, from: ItemId, owner: &str) -> Option<ItemId> {
        let types: Vec<ItemId> = self
            .by_name
            .get(owner)?
            .iter()
            .copied()
            .filter(|&id| id != from && is_type_kind(self.items[id].kind))
            .collect();
        self.closest(from, types)
    }

    fn resolve(
        &self,
        from: ItemId,
        site: &RefSite,
        version_ok: impl Fn(ChangeKind) -> bool,
    ) -> Option<ItemId> {
        let candidates: Vec<ItemId> = self
            .by_name
            .get(site.name.as_str())?
            .iter()
            .copied()
            .filter(|&id| {
                id != from && version_ok(self.items[id].change_kind) && self.visible(from, id)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let is_method = |id: &ItemId| self.items[*id].kind == SymbolKind::Method;

        match &site.qual {
            RefQual::Bare => {
                let pool = candidates.into_iter().filter(|id| !is_method(id)).collect();
                self.closest(from, pool)
            }
            RefQual::Path(q) if q.starts_with(|c: char| c.is_ascii_uppercase()) => {
                let pool = candidates
                    .into_iter()
                    .filter(|&id| {
                        self.inputs[id].owner.as_deref() == Some(q) || self.trait_of(id) == Some(q)
                    })
                    .collect();
                self.closest(from, pool)
            }
            RefQual::Path(module) => {
                let free: Vec<ItemId> =
                    candidates.into_iter().filter(|id| !is_method(id)).collect();
                let in_module: Vec<ItemId> = free
                    .iter()
                    .copied()
                    .filter(|&id| self.items[id].module_path.rsplit("::").next() == Some(module))
                    .collect();
                let relative = matches!(module.as_str(), "self" | "super" | "crate");
                if !in_module.is_empty() {
                    self.closest(from, in_module)
                } else if relative || free.len() == 1 {
                    self.closest(from, free)
                } else {
                    None
                }
            }
            RefQual::SelfType => {
                let owner = self.inputs[from].owner.as_deref();
                let own: Vec<ItemId> = candidates
                    .iter()
                    .copied()
                    .filter(|&id| owner.is_some() && self.inputs[id].owner.as_deref() == owner)
                    .collect();
                if !own.is_empty() {
                    return self.closest(from, own);
                }
                // `self.foo()` may be a provided trait method, or reach another type via Deref
                if is_noisy_ident(&site.name) {
                    return None;
                }
                self.method_on_unknown_receiver(from, candidates)
            }
            RefQual::On(ty) => {
                let methods: Vec<ItemId> = candidates.into_iter().filter(is_method).collect();
                let exact: Vec<ItemId> = methods
                    .iter()
                    .copied()
                    .filter(|&id| {
                        self.inputs[id].owner.as_deref() == Some(ty)
                            || self.trait_of(id) == Some(ty)
                    })
                    .collect();
                if !exact.is_empty() {
                    return self.closest(from, exact);
                }
                // A trait method or a Deref target, unless the name is common
                if is_noisy_ident(&site.name) {
                    return None;
                }
                self.method_on_unknown_receiver(from, methods)
            }
            RefQual::Method(receiver) => {
                let methods: Vec<ItemId> = candidates.into_iter().filter(is_method).collect();
                let named: Vec<ItemId> = methods
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let owner = self.inputs[id].owner.as_deref();
                        owner.is_some_and(|o| snake_case(o) == *receiver)
                    })
                    .collect();
                if !named.is_empty() {
                    return self.closest(from, named);
                }
                if is_noisy_ident(&site.name) {
                    return None;
                }
                self.method_on_unknown_receiver(from, methods)
            }
        }
    }

    /// `x.foo()` with unknown `x`: only trust a name with a single definition anywhere,
    /// preferring a trait's declaration over its many implementations.
    fn method_on_unknown_receiver(&self, from: ItemId, pool: Vec<ItemId>) -> Option<ItemId> {
        let name = &self.items[*pool.first()?].name;
        if self.defined_elsewhere.contains(name) {
            return None;
        }
        // The previous version of the code had definitions this change deleted
        let mut decls = pool.into_iter().filter(|&id| self.trait_of(id).is_none());
        let only = decls.next()?;
        let same_name = &self.by_name[name.as_str()];
        let shared = same_name.iter().any(|&id| {
            id != only && id != from && self.trait_of(id).is_none() && self.is_fn(id)
        });
        (decls.next().is_none() && !shared).then_some(only)
    }

    fn is_fn(&self, id: ItemId) -> bool {
        matches!(
            self.items[id].kind,
            SymbolKind::Method | SymbolKind::Function
        )
    }

    /// Narrows candidates by proximity; gives up rather than guessing between equals.
    fn closest(&self, from: ItemId, pool: Vec<ItemId>) -> Option<ItemId> {
        if pool.len() <= 1 {
            return pool.first().copied();
        }
        let me = &self.items[from];
        let same = |f: &dyn Fn(&ReviewItem) -> bool| -> Option<ItemId> {
            let mut hits = pool.iter().copied().filter(|&id| f(&self.items[id]));
            let first = hits.next()?;
            hits.next().is_none().then_some(first)
        };
        same(&|i| i.file_path == me.file_path && i.container == me.container)
            .or_else(|| same(&|i| i.file_path == me.file_path))
            .or_else(|| same(&|i| i.crate_name == me.crate_name))
    }

    /// The trait a method implements: `Tr` for a method in `impl Tr<X> for Y`.
    fn trait_of(&self, id: ItemId) -> Option<&'a str> {
        trait_in_container(self.items[id].container.as_deref()?)
    }

    fn trait_implementations(&self) -> Vec<(ItemId, ItemId)> {
        let mut out = Vec::new();
        for imp in self.items {
            let Some(tr) = self.trait_of(imp.id) else {
                continue;
            };
            let decls: HashSet<ItemId> = self.by_name[imp.name.as_str()]
                .iter()
                .copied()
                .filter(|&id| {
                    id != imp.id
                        && self.trait_of(id).is_none()
                        && self.inputs[id].owner.as_deref() == Some(tr)
                })
                .collect();
            if decls.len() == 1 {
                out.extend(decls.into_iter().map(|d| (d, imp.id)));
            }
        }
        out
    }
}

/// `world::Tr<X> for Y` -> `Tr`
pub fn trait_in_container(container: &str) -> Option<&str> {
    let (tr, _) = container.split_once(" for ")?;
    let base = tr.split('<').next().unwrap_or(tr);
    Some(base.rsplit("::").next().unwrap_or(base).trim())
}

fn snake_case(type_name: &str) -> String {
    let mut out = String::new();
    for (i, c) in type_name.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

pub fn is_type_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Union
            | SymbolKind::Trait
            | SymbolKind::TypeAlias
    )
}

/// Private items are visible to child modules too (`use super::helper`).
fn is_ancestor_module(parent: &ReviewItem, child: &ReviewItem) -> bool {
    parent.crate_name == child.crate_name
        && (matches!(parent.module_path.as_str(), "lib" | "main")
            || child
                .module_path
                .strip_prefix(parent.module_path.as_str())
                .is_some_and(|rest| rest.starts_with("::")))
}

/// Calls present in one version of a function but not the other, as readable names.
pub fn call_delta(old: &[RefSite], new: &[RefSite]) -> (Vec<String>, Vec<String>) {
    let calls = |refs: &[RefSite]| -> Vec<(String, String)> {
        let mut seen = HashSet::new();
        refs.iter()
            .filter(|r| r.is_call && seen.insert(r.name.clone()))
            .map(|r| {
                let label = match &r.qual {
                    RefQual::Path(q) => format!("{q}::{}", r.name),
                    RefQual::Method(_) | RefQual::On(_) => format!(".{}", r.name),
                    RefQual::SelfType => format!("self.{}", r.name),
                    RefQual::Bare => r.name.clone(),
                };
                (r.name.clone(), label)
            })
            .collect()
    };
    let (old, new) = (calls(old), calls(new));
    let missing_from = |a: &[(String, String)], b: &[(String, String)]| -> Vec<String> {
        a.iter()
            .filter(|(name, _)| !is_noisy_ident(name) && !b.iter().any(|(n, _)| n == name))
            .map(|(_, label)| label.clone())
            .collect()
    };
    (missing_from(&new, &old), missing_from(&old, &new))
}
