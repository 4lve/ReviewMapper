use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ai::review::Review;
use crate::model::{AiEnrichment, ItemId, ReviewMap};
use crate::pr::Drafts;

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
    /// Item and story ids are only meaningful for the diff the fingerprint names.
    enrichment: AiEnrichment,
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

/// Patterns the reviewer kept, in a file they can edit.
pub fn patterns_file_path(repo_root: &Path) -> Option<PathBuf> {
    Some(state_dir_path(repo_root)?.join("patterns.md"))
}

pub fn load_patterns(repo_root: &Path) -> String {
    let path = patterns_file_path(repo_root);
    path.and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default()
}

/// Adds a pattern to the end of the file.
pub fn save_pattern(repo_root: &Path, entry: &str) -> Result<()> {
    let path = patterns_file_path(repo_root).context("not a git repository")?;
    let mut text = load_patterns(repo_root);
    if text.is_empty() {
        text.push_str("# Patterns that prevent bugs found in review\n");
    }
    text.push_str(&format!("\n{entry}"));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, text).with_context(|| format!("can't write {}", path.display()))
}

/// A file next to the other state for the reviewer to write in, as git does for commit messages.
pub fn writing_path(repo_root: &Path, name: &str) -> Result<PathBuf> {
    let dir = state_dir_path(repo_root).context("not a git repository")?;
    fs::create_dir_all(&dir)?;
    Ok(dir.join(name))
}

/// Unsent comments of every pull request, by its address.
fn read_drafts(repo_root: &Path) -> Result<BTreeMap<String, Drafts>> {
    let path = writing_path(repo_root, "drafts.json")?;
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = fs::read_to_string(&path)?;
    serde_json::from_str(&raw).with_context(|| format!("can't read {}", path.display()))
}

pub fn load_drafts(repo_root: &Path, pull_url: &str) -> Result<Drafts> {
    Ok(read_drafts(repo_root)?.remove(pull_url).unwrap_or_default())
}

/// Written by hand, so unlike the caches a failure is reported and never overwrites the file.
pub fn save_drafts(repo_root: &Path, pull_url: &str, drafts: &Drafts) -> Result<()> {
    let mut all = read_drafts(repo_root)?;
    if drafts.comments.is_empty() && drafts.summary.is_empty() {
        all.remove(pull_url);
    } else {
        all.insert(pull_url.to_string(), drafts.clone());
    }
    let partial = writing_path(repo_root, &format!("drafts.json.{}", std::process::id()))?;
    fs::write(&partial, serde_json::to_string_pretty(&all)?)?;
    fs::rename(&partial, writing_path(repo_root, "drafts.json")?)?;
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedReviews {
    entries: Vec<ReviewEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReviewEntry {
    fingerprint: String,
    review: Review,
}

fn reviews_file_path(repo_root: &Path) -> Option<PathBuf> {
    Some(state_dir_path(repo_root)?.join("reviews.json"))
}

fn read_reviews(repo_root: &Path) -> PersistedReviews {
    let path = reviews_file_path(repo_root);
    let raw = path.and_then(|p| fs::read_to_string(p).ok());
    raw.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

/// The AI review of this exact diff, with what the reviewer decided about it.
pub fn load_review(map: &ReviewMap) -> Option<Review> {
    let fp = diff_fingerprint(map);
    let entries = read_reviews(&map.target.repo_root).entries;
    entries.into_iter().find(|e| e.fingerprint == fp).map(|e| e.review)
}

pub fn save_review(map: &ReviewMap, review: &Review) {
    let Some(path) = reviews_file_path(&map.target.repo_root) else {
        return;
    };
    let fp = diff_fingerprint(map);
    let mut all = read_reviews(&map.target.repo_root);
    all.entries.retain(|e| e.fingerprint != fp);
    all.entries.push(ReviewEntry { fingerprint: fp, review: review.clone() });
    let excess = all.entries.len().saturating_sub(20);
    all.entries.drain(..excess);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&all) {
        let _ = fs::write(path, json);
    }
}

fn concepts_file_path(repo_root: &Path) -> Option<PathBuf> {
    Some(state_dir_path(repo_root)?.join("concepts.json"))
}

/// FNV-1a over the stories and the contents of their items. A new commit, or a version of this tool
/// that tells the stories differently, gives a new fingerprint, so stale concepts are never served.
pub fn diff_fingerprint(map: &ReviewMap) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut add = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    for story in &map.stories {
        add(&[0xfe]);
        for step in &story.steps {
            add(&step.item.to_le_bytes());
            add(map.items[step.item].review_key.as_bytes());
            add(&[0xff]);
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
    Some(entry.enrichment)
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

    cache.entries.push(CachedConceptEntry {
        fingerprint: fp,
        enrichment: enrichment.clone(),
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
