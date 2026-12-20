use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};

/// Options controlling which git diff to load.
#[derive(Debug, Clone)]
pub struct GitLoadOptions {
    pub repo_path: PathBuf,
    /// Optional git ref/range: e.g. `HEAD`, `46bd4bf470`, `master..HEAD`, `master...HEAD`, `staged`, `working`.
    pub target: Option<String>,
    pub staged: bool,
}

/// Resolved internal git diff mode.
#[derive(Debug, Clone)]
enum ResolvedMode {
    WorkingTree { base: String },
    Staged { base: String },
    Range { base: String, head: String },
    RootCommit { head: String },
}

pub fn load_git_diff(opts: &GitLoadOptions) -> Result<(DiffTarget, Vec<RawFileDiff>)> {
    let repo_root = resolve_repo_root(&opts.repo_path)?;
    let (mode, spec, title) = resolve_mode(&repo_root, opts)?;

    let (base_ref, head_ref) = match &mode {
        ResolvedMode::WorkingTree { base } => (Some(base.clone()), None),
        ResolvedMode::Staged { base } => (Some(base.clone()), Some(":INDEX".to_string())),
        ResolvedMode::Range { base, head } => (Some(base.clone()), Some(head.clone())),
        ResolvedMode::RootCommit { head } => (None, Some(head.clone())),
    };

    let mut files = load_tracked_diffs(&repo_root, &mode)?;

    if matches!(mode, ResolvedMode::WorkingTree { .. }) {
        let untracked = load_untracked_files(&repo_root)?;
        files.extend(untracked);
    }

    let target = DiffTarget {
        repo_root,
        spec,
        base_ref,
        head_ref,
        title,
    };

    Ok((target, files))
}

fn resolve_repo_root(path: &Path) -> Result<PathBuf> {
    let out = run_git(path, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(out.trim()))
}

fn resolve_mode(repo: &Path, opts: &GitLoadOptions) -> Result<(ResolvedMode, String, String)> {
    if opts.staged {
        let base = "HEAD".to_string();
        return Ok((
            ResolvedMode::Staged { base },
            "--staged".to_string(),
            "Staged changes vs HEAD".to_string(),
        ));
    }

    if let Some(raw_target) = opts.target.as_deref() {
        let spec = raw_target.trim();
        if spec == "working" || spec == "worktree" {
            return Ok((
                ResolvedMode::WorkingTree {
                    base: "HEAD".to_string(),
                },
                "working".to_string(),
                "Working tree vs HEAD".to_string(),
            ));
        }
        if spec == "staged" {
            return Ok((
                ResolvedMode::Staged {
                    base: "HEAD".to_string(),
                },
                "staged".to_string(),
                "Staged changes vs HEAD".to_string(),
            ));
        }

        if let Some((left, right)) = spec.split_once("...") {
            let left = if left.is_empty() { "HEAD" } else { left };
            let right = if right.is_empty() { "HEAD" } else { right };
            let merge_base = run_git(repo, &["merge-base", left, right])?
                .trim()
                .to_string();
            let head = run_git(repo, &["rev-parse", right])?.trim().to_string();
            let title = format!("{left}...{right}");
            return Ok((
                ResolvedMode::Range {
                    base: merge_base,
                    head,
                },
                spec.to_string(),
                title,
            ));
        }

        if let Some((left, right)) = spec.split_once("..") {
            let left = if left.is_empty() { "HEAD" } else { left };
            let right = if right.is_empty() { "HEAD" } else { right };
            let base = run_git(repo, &["rev-parse", left])?.trim().to_string();
            let head = run_git(repo, &["rev-parse", right])?.trim().to_string();
            let title = format!("{left}..{right}");
            return Ok((ResolvedMode::Range { base, head }, spec.to_string(), title));
        }

        // Single commit or ref: diff against its first parent
        let head = run_git(repo, &["rev-parse", spec])?.trim().to_string();
        let subject = run_git(repo, &["show", "-s", "--format=%h %s", &head])
            .unwrap_or_else(|_| spec.to_string())
            .trim()
            .to_string();

        let parent_spec = format!("{head}^");
        if let Ok(parent) = run_git(repo, &["rev-parse", "--verify", &parent_spec]) {
            return Ok((
                ResolvedMode::Range {
                    base: parent.trim().to_string(),
                    head,
                },
                spec.to_string(),
                subject,
            ));
        }

        return Ok((ResolvedMode::RootCommit { head }, spec.to_string(), subject));
    }

    // Default when no target is supplied: working tree if dirty, otherwise HEAD commit.
    let status = run_git(repo, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        return Ok((
            ResolvedMode::WorkingTree {
                base: "HEAD".to_string(),
            },
            "working".to_string(),
            "Working tree vs HEAD".to_string(),
        ));
    }

    let head = run_git(repo, &["rev-parse", "HEAD"])?.trim().to_string();
    let subject = run_git(repo, &["show", "-s", "--format=%h %s", &head])
        .unwrap_or_else(|_| "HEAD".to_string())
        .trim()
        .to_string();

    if let Ok(parent) = run_git(repo, &["rev-parse", "--verify", "HEAD^"]) {
        Ok((
            ResolvedMode::Range {
                base: parent.trim().to_string(),
                head,
            },
            "HEAD".to_string(),
            subject,
        ))
    } else {
        Ok((
            ResolvedMode::RootCommit { head },
            "HEAD".to_string(),
            subject,
        ))
    }
}

fn load_tracked_diffs(repo: &Path, mode: &ResolvedMode) -> Result<Vec<RawFileDiff>> {
    let mut args: Vec<String> = vec![
        "diff".into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "-M".into(),
        "-U0".into(),
    ];

    match mode {
        ResolvedMode::WorkingTree { base } => {
            args.push(base.clone());
        }
        ResolvedMode::Staged { base } => {
            args.push("--cached".into());
            args.push(base.clone());
        }
        ResolvedMode::Range { base, head } => {
            args.push(base.clone());
            args.push(head.clone());
        }
        ResolvedMode::RootCommit { head } => {
            // Empty tree hash in Git
            args.push("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into());
            args.push(head.clone());
        }
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw_patch = run_git_lossy(repo, &arg_refs)?;
    let mut parsed = parse_unified_diff(&raw_patch);

    for file in &mut parsed {
        if file.is_binary {
            continue;
        }
        if let Some(old_p) = &file.old_path {
            file.old_content = match mode {
                ResolvedMode::WorkingTree { base }
                | ResolvedMode::Staged { base }
                | ResolvedMode::Range { base, .. } => git_show_file(repo, base, old_p),
                ResolvedMode::RootCommit { .. } => None,
            };
        }
        if let Some(new_p) = &file.new_path {
            file.new_content = match mode {
                ResolvedMode::WorkingTree { .. } => read_worktree_file(repo, new_p),
                ResolvedMode::Staged { .. } => git_show_index_file(repo, new_p),
                ResolvedMode::Range { head, .. } | ResolvedMode::RootCommit { head } => {
                    git_show_file(repo, head, new_p)
                }
            };
        }
    }

    Ok(parsed)
}

fn load_untracked_files(repo: &Path) -> Result<Vec<RawFileDiff>> {
    let out = run_git(repo, &["ls-files", "--others", "--exclude-standard"])?;
    let mut files = Vec::new();
    for rel in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some(content) = read_worktree_file(repo, rel) else {
            continue;
        };
        let line_count = content.lines().count().max(1);
        files.push(RawFileDiff {
            old_path: None,
            new_path: Some(rel.to_string()),
            status: FileStatus::Added,
            old_content: None,
            new_content: Some(content),
            is_binary: false,
            hunks: vec![RawHunk {
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: line_count,
                added_lines: (1..=line_count).collect(),
                removed_lines: Vec::new(),
            }],
        });
    }
    Ok(files)
}

fn read_worktree_file(repo: &Path, rel: &str) -> Option<String> {
    let bytes = fs::read(repo.join(rel)).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn git_show_file(repo: &Path, rev: &str, rel: &str) -> Option<String> {
    let spec = format!("{rev}:{rel}");
    let out = Command::new("git")
        .current_dir(repo)
        .args(["show", &spec])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.contains(&0) {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn git_show_index_file(repo: &Path, rel: &str) -> Option<String> {
    let spec = format!(":{rel}");
    let out = Command::new("git")
        .current_dir(repo)
        .args(["show", &spec])
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.contains(&0) {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn run_git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    String::from_utf8(out.stdout).context("git output was not valid UTF-8")
}

fn run_git_lossy(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parses `git diff -M -U0` output into `RawFileDiff` entries with exact added/removed line numbers.
fn parse_unified_diff(patch: &str) -> Vec<RawFileDiff> {
    let mut files = Vec::new();
    let mut current: Option<RawFileDiff> = None;
    let mut cur_old_line: usize = 0;
    let mut cur_new_line: usize = 0;

    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(f) = current.take() {
                files.push(f);
            }
            let (a_path, b_path) = parse_diff_git_header(rest);
            current = Some(RawFileDiff {
                old_path: Some(a_path),
                new_path: Some(b_path),
                status: FileStatus::Modified,
                old_content: None,
                new_content: None,
                is_binary: false,
                hunks: Vec::new(),
            });
            continue;
        }

        let Some(file) = current.as_mut() else {
            continue;
        };

        if line.starts_with("new file mode ") {
            file.status = FileStatus::Added;
            file.old_path = None;
        } else if line.starts_with("deleted file mode ") {
            file.status = FileStatus::Deleted;
            file.new_path = None;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.status = FileStatus::Renamed;
            file.old_path = Some(unquote_git_path(from));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.status = FileStatus::Renamed;
            file.new_path = Some(unquote_git_path(to));
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.is_binary = true;
        } else if let Some(path) = line.strip_prefix("--- ") {
            if path == "/dev/null" {
                file.old_path = None;
                file.status = FileStatus::Added;
            } else {
                file.old_path = Some(strip_git_prefix(path, "a/"));
            }
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if path == "/dev/null" {
                file.new_path = None;
                file.status = FileStatus::Deleted;
            } else {
                file.new_path = Some(strip_git_prefix(path, "b/"));
            }
        } else if line.starts_with("@@ ") {
            if let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(line) {
                cur_old_line = old_start;
                cur_new_line = new_start;
                file.hunks.push(RawHunk {
                    old_start,
                    old_count,
                    new_start,
                    new_count,
                    added_lines: Vec::new(),
                    removed_lines: Vec::new(),
                });
            }
        } else if let Some(hunk) = file.hunks.last_mut() {
            if line.starts_with('+') && !line.starts_with("+++") {
                hunk.added_lines.push(cur_new_line);
                cur_new_line += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                hunk.removed_lines.push(cur_old_line);
                cur_old_line += 1;
            } else if line.starts_with(' ') {
                cur_old_line += 1;
                cur_new_line += 1;
            }
        }
    }

    if let Some(f) = current {
        files.push(f);
    }

    files
}

fn parse_diff_git_header(rest: &str) -> (String, String) {
    if let Some(idx) = rest.find(" b/") {
        let a = strip_git_prefix(&rest[..idx], "a/");
        let b = strip_git_prefix(&rest[idx + 1..], "b/");
        return (a, b);
    }
    let mut parts = rest.split_whitespace();
    let a = parts
        .next()
        .map(|s| strip_git_prefix(s, "a/"))
        .unwrap_or_default();
    let b = parts
        .next()
        .map(|s| strip_git_prefix(s, "b/"))
        .unwrap_or_else(|| a.clone());
    (a, b)
}

fn strip_git_prefix(raw: &str, prefix: &str) -> String {
    let unquoted = unquote_git_path(raw.trim());
    unquoted
        .strip_prefix(prefix)
        .unwrap_or(&unquoted)
        .to_string()
}

fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        s.to_string()
    }
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    // @@ -old_start[,old_count] +new_start[,new_count] @@ ...
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let header = &rest[..end];
    let mut parts = header.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

fn parse_range_pair(s: &str) -> Option<(usize, usize)> {
    if let Some((start, count)) = s.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((s.parse().ok()?, 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunk_headers() {
        assert_eq!(
            parse_hunk_header("@@ -10,4 +12,7 @@ fn foo()"),
            Some((10, 4, 12, 7))
        );
        assert_eq!(
            parse_hunk_header("@@ -5 +5,0 @@"),
            Some((5, 1, 5, 0))
        );
    }

    #[test]
    fn parses_simple_patch() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -3,1 +3,2 @@ fn alpha()
-    old();
+    new_one();
+    new_two();
";
        let files = parse_unified_diff(patch);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].display_path(), "src/lib.rs");
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].removed_lines, vec![3]);
        assert_eq!(files[0].hunks[0].added_lines, vec![3, 4]);
    }
}
