use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::model::{ItemId, ReviewMap};

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedReviewState {
    reviewed_keys: Vec<String>,
}

/// Resolves `<git-dir>/review-mapper/reviewed.json` (works in normal repos and worktrees).
fn state_file_path(repo_root: &Path) -> Option<PathBuf> {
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
    Some(resolved.join("review-mapper").join("reviewed.json"))
}

/// Loads previously reviewed item IDs matching current `review_key` hashes.
/// Any item whose diff changed in a fixup commit has a new `review_key` and automatically
/// re-opens as unreviewed!
pub fn load_reviewed_items(map: &ReviewMap) -> HashSet<ItemId> {
    let Some(path) = state_file_path(&map.target.repo_root) else {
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
    let Some(path) = state_file_path(&map.target.repo_root) else {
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
