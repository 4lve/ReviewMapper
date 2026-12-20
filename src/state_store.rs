use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::model::{AiChapter, AiEnrichment, ItemId, ReviewMap, RiskFlag};

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedReviewState {
    reviewed_keys: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedConceptCache {
    entries: Vec<CachedConceptEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedConceptEntry {
    fingerprint: String,
    backend: String,
    chapters: Vec<CachedChapter>,
    risk_flags: Vec<(String, RiskFlag)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedChapter {
    title: String,
    intent: String,
    #[serde(default)]
    depends_on: Vec<usize>,
    item_keys: Vec<String>,
    #[serde(default)]
    attached_count: usize,
}

/// Resolves `<git-common-dir>/review-mapper` (works in normal repos and worktrees).
fn state_dir_path(repo_root: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .current_dir(repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let git_dir = PathBuf::from(trimmed);
    let resolved = if git_dir.is_absolute() {
        git_dir
    } else {
        repo_root.join(git_dir)
    };
    Some(resolved.join("review-mapper"))
}

fn reviewed_file_path(repo_root: &Path) -> Option<PathBuf> {
    Some(state_dir_path(repo_root)?.join("reviewed.json"))
}

fn concepts_file_path(repo_root: &Path) -> Option<PathBuf> {
    Some(state_dir_path(repo_root)?.join("concepts.json"))
}

/// Computes a deterministic 64-bit FNV-1a fingerprint over all item `review_key`s in this diff.
/// Any edit or new commit automatically produces a new fingerprint so stale concepts are never served.
pub fn diff_fingerprint(map: &ReviewMap) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &id in &map.reading_order {
        if let Some(it) = map.item(id) {
            for &b in it.review_key.as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

/// Loads previously reviewed item IDs matching current `review_key` hashes.
/// Any item whose diff changed in a fixup commit has a new `review_key` and automatically
/// re-opens as unreviewed!
pub fn load_reviewed_items(map: &ReviewMap) -> HashSet<ItemId> {
    let Some(path) = reviewed_file_path(&map.target.repo_root) else {
        return HashSet::new();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    let Ok(persisted) = serde_json::from_str::<PersistedReviewState>(&raw) else {
        return HashSet::new();
    };
    let key_set: HashSet<&str> = persisted.reviewed_keys.iter().map(String::as_str).collect();
    map.items
        .iter()
        .filter(|item| key_set.contains(item.review_key.as_str()))
        .map(|item| item.id)
        .collect()
}

/// Merges the current session's reviewed keys into `<git-dir>/review-mapper/reviewed.json`.
pub fn save_reviewed_items(map: &ReviewMap, reviewed_ids: &HashSet<ItemId>) {
    let Some(path) = reviewed_file_path(&map.target.repo_root) else {
        return;
    };
    let mut existing: HashSet<String> = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedReviewState>(&raw).ok())
        .map(|p| p.reviewed_keys.into_iter().collect())
        .unwrap_or_default();

    // Update keys for all items in the current diff (keeping keys from other branches intact)
    for item in &map.items {
        if reviewed_ids.contains(&item.id) {
            existing.insert(item.review_key.clone());
        } else {
            existing.remove(&item.review_key);
        }
    }

    // Cap stored keys to prevent unbounded growth over months
    let mut keys: Vec<String> = existing.into_iter().collect();
    keys.sort();
    if keys.len() > 5000 {
        keys.drain(0..keys.len() - 5000);
    }

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = PersistedReviewState {
        reviewed_keys: keys,
    };
    if let Ok(json) = serde_json::to_string_pretty(&payload) {
        let _ = fs::write(path, json);
    }
}

/// Loads cached AI concept clusters for this exact diff fingerprint if available.
pub fn load_cached_concepts(map: &ReviewMap) -> Option<AiEnrichment> {
    let path = concepts_file_path(&map.target.repo_root)?;
    let raw = fs::read_to_string(path).ok()?;
    let cache: PersistedConceptCache = serde_json::from_str(&raw).ok()?;
    let fp = diff_fingerprint(map);
    let entry = cache.entries.into_iter().find(|e| e.fingerprint == fp)?;

    let key_to_id: HashMap<&str, ItemId> = map
        .items
        .iter()
        .map(|it| (it.review_key.as_str(), it.id))
        .collect();

    let mut chapters = Vec::new();
    for ch in entry.chapters {
        let ids: Vec<ItemId> = ch
            .item_keys
            .iter()
            .filter_map(|k| key_to_id.get(k.as_str()).copied())
            .collect();
        if !ids.is_empty() {
            chapters.push(AiChapter {
                title: ch.title,
                intent: ch.intent,
                depends_on: ch.depends_on,
                item_ids: ids,
                attached_count: ch.attached_count,
            });
        }
    }
    if chapters.is_empty() {
        return None;
    }

    let mut risk_flags = HashMap::new();
    for (k, rf) in entry.risk_flags {
        if let Some(&id) = key_to_id.get(k.as_str()) {
            risk_flags.insert(id, rf);
        }
    }

    Some(AiEnrichment {
        backend: entry.backend,
        chapters,
        risk_flags,
    })
}

/// Persists AI concept clusters keyed by diff fingerprint to `<git-dir>/review-mapper/concepts.json`.
pub fn save_cached_concepts(map: &ReviewMap, enrichment: &AiEnrichment) {
    let Some(path) = concepts_file_path(&map.target.repo_root) else {
        return;
    };
    let mut cache: PersistedConceptCache = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    let fp = diff_fingerprint(map);
    cache.entries.retain(|e| e.fingerprint != fp);

    let chapters: Vec<CachedChapter> = enrichment
        .chapters
        .iter()
        .map(|ch| CachedChapter {
            title: ch.title.clone(),
            intent: ch.intent.clone(),
            depends_on: ch.depends_on.clone(),
            item_keys: ch
                .item_ids
                .iter()
                .filter_map(|&id| map.item(id).map(|it| it.review_key.clone()))
                .collect(),
            attached_count: ch.attached_count,
        })
        .collect();

    let risk_flags: Vec<(String, RiskFlag)> = enrichment
        .risk_flags
        .iter()
        .filter_map(|(&id, rf)| map.item(id).map(|it| (it.review_key.clone(), rf.clone())))
        .collect();

    cache.entries.push(CachedConceptEntry {
        fingerprint: fp,
        backend: enrichment.backend.clone(),
        chapters,
        risk_flags,
    });

    // Keep the 20 most recent diffs cached
    if cache.entries.len() > 20 {
        let drop_n = cache.entries.len() - 20;
        cache.entries.drain(0..drop_n);
    }

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&cache) {
        let _ = fs::write(path, json);
    }
}
