use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::model::{DiffTarget, FileStatus, RawFileDiff, RawHunk};

/// Empty git tree SHA used when diffing root commits or unborn HEADs.
const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Maximum size for reading untracked worktree files into RAM (4 MiB).
const MAX_UNTRACKED_BYTES: u64 = 4 * 1024 * 1024;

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

/// Reads a single file at `head_ref` (git commit, `:INDEX`, or working tree when `head_ref` is `None`).
pub fn read_file_at_target(target: &DiffTarget, rel_path: &str) -> Option<String> {
    match target.head_ref.as_deref() {
        None => read_worktree_file(&target.repo_root, rel_path),
        Some(":INDEX") => git_show_single(&target.repo_root, &format!(":{rel_path}")),
        Some(rev) => git_show_single(&target.repo_root, &format!("{rev}:{rel_path}")),
    }
}

/// Runs `git grep` at the target revision (`head_ref`, `--cached`, or working tree) for fast,
/// revision-exact blast-radius lookup across `.rs` files.
pub fn git_grep_rust_symbols(
    target: &DiffTarget,
    symbols: &[String],
) -> Result<Vec<(String, usize, String)>> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }

    let mut args: Vec<String> = vec![
        "-c".into(),
        "core.quotePath=false".into(),
        "grep".into(),
        "-n".into(),
        "-w".into(),
        "-F".into(),
        "-I".into(),
        "--no-color".into(),
    ];

    for sym in symbols {
        args.push("-e".into());
        args.push(sym.clone());
    }

    let strip_rev_prefix = match target.head_ref.as_deref() {
        None => false,
        Some(":INDEX") => {
            args.push("--cached".into());
            false
        }
        Some(rev) => {
            args.push(rev.to_string());
            true
        }
    };

    args.push("--".into());
    args.push("*.rs".into());

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = Command::new("git")
        .current_dir(&target.repo_root)
        .args(&arg_refs)
        .output()
        .context("failed to run git grep")?;

    // Exit code 1 means "no matches", which is not an error.
    if !out.status.success() && out.status.code() != Some(1) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git grep failed: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut results = Vec::new();
    for line in stdout.lines() {
        // Format:
        //   when rev specified: <rev>:<path>:<line>:<text>
        //   when working/cached: <path>:<line>:<text>
        let rest = if strip_rev_prefix {
            let Some((_, after_rev)) = line.split_once(':') else {
                continue;
            };
            after_rev
        } else {
            line
        };

        let Some((path, after_path)) = rest.split_once(':') else {
            continue;
        };
        let Some((line_str, text)) = after_path.split_once(':') else {
            continue;
        };
        let Ok(line_no) = line_str.parse::<usize>() else {
            continue;
        };
        results.push((path.to_string(), line_no, text.to_string()));
    }

    Ok(results)
}

fn resolve_repo_root(path: &Path) -> Result<PathBuf> {
    let out = run_git(path, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(out.trim()))
}

fn has_valid_head(repo: &Path) -> bool {
    run_git(repo, &["rev-parse", "--verify", "HEAD"]).is_ok()
}

fn resolve_mode(repo: &Path, opts: &GitLoadOptions) -> Result<(ResolvedMode, String, String)> {
    let head_exists = has_valid_head(repo);
    let head_or_empty = if head_exists {
        "HEAD".to_string()
    } else {
        EMPTY_TREE_SHA.to_string()
    };

    if opts.staged {
        if opts.target.is_some() {
            bail!("--staged cannot be combined with a commit/range target");
        }
        return Ok((
            ResolvedMode::Staged {
                base: head_or_empty,
            },
            "--staged".to_string(),
            "Staged changes vs HEAD".to_string(),
        ));
    }

    if let Some(raw_target) = opts.target.as_deref() {
        let spec = raw_target.trim();

        // Only treat "working"/"staged" as special keywords when not an actual git ref
        let is_real_ref = run_git(repo, &["rev-parse", "--verify", spec]).is_ok();
        if !is_real_ref && (spec == "working" || spec == "worktree") {
            return Ok((
                ResolvedMode::WorkingTree {
                    base: head_or_empty,
                },
                "working".to_string(),
                "Working tree vs HEAD".to_string(),
            ));
        }
        if !is_real_ref && spec == "staged" {
            return Ok((
                ResolvedMode::Staged {
                    base: head_or_empty,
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

    // Default when no target is supplied: working tree if dirty (or unborn HEAD), otherwise HEAD commit.
    let status = run_git(repo, &["status", "--porcelain"])?;
    if !status.trim().is_empty() || !head_exists {
        return Ok((
            ResolvedMode::WorkingTree {
                base: head_or_empty,
            },
            "working".to_string(),
            if head_exists {
                "Working tree vs HEAD".to_string()
            } else {
                "Working tree (unborn HEAD)".to_string()
            },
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
    // Force canonical git diff formatting regardless of user ~/.gitconfig settings
    let mut args: Vec<String> = vec![
        "-c".into(),
        "core.quotePath=false".into(),
        "-c".into(),
        "diff.mnemonicPrefix=false".into(),
        "-c".into(),
        "diff.noprefix=false".into(),
        "diff".into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "--src-prefix=a/".into(),
        "--dst-prefix=b/".into(),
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
            args.push(EMPTY_TREE_SHA.into());
            args.push(head.clone());
        }
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw_patch = run_git_lossy(repo, &arg_refs)?;
    let mut parsed = parse_unified_diff(&raw_patch);

    // Collect all git blob specs we need so we can fetch them in ONE `git cat-file --batch` call!
    let mut batch_specs: Vec<String> = Vec::new();
    for file in &parsed {
        if file.is_binary {
            continue;
        }
        if let Some(old_p) = &file.old_path {
            match mode {
                ResolvedMode::WorkingTree { base }
                | ResolvedMode::Staged { base }
                | ResolvedMode::Range { base, .. }
                    if base != EMPTY_TREE_SHA =>
                {
                    batch_specs.push(format!("{base}:{old_p}"));
                }
                _ => {}
            }
        }
        if let Some(new_p) = &file.new_path {
            match mode {
                ResolvedMode::WorkingTree { .. } => {}
                ResolvedMode::Staged { .. } => {
                    batch_specs.push(format!(":{new_p}"));
                }
                ResolvedMode::Range { head, .. } | ResolvedMode::RootCommit { head } => {
                    batch_specs.push(format!("{head}:{new_p}"));
                }
            }
        }
    }

    let blobs = git_cat_file_batch(repo, &batch_specs).unwrap_or_default();

    for file in &mut parsed {
        if file.is_binary {
            continue;
        }
        if let Some(old_p) = &file.old_path {
            file.old_content = match mode {
                ResolvedMode::WorkingTree { base }
                | ResolvedMode::Staged { base }
                | ResolvedMode::Range { base, .. }
                    if base != EMPTY_TREE_SHA =>
                {
                    let spec = format!("{base}:{old_p}");
                    match blobs.get(&spec) {
                        Some(BlobResult::Text(s)) => Some(s.clone()),
                        Some(BlobResult::Binary) => {
                            file.is_binary = true;
                            None
                        }
                        None => None,
                    }
                }
                _ => None,
            };
        }
        if file.is_binary {
            continue;
        }
        if let Some(new_p) = &file.new_path {
            file.new_content = match mode {
                ResolvedMode::WorkingTree { .. } => read_worktree_file(repo, new_p),
                ResolvedMode::Staged { .. } => {
                    let spec = format!(":{new_p}");
                    match blobs.get(&spec) {
                        Some(BlobResult::Text(s)) => Some(s.clone()),
                        Some(BlobResult::Binary) => {
                            file.is_binary = true;
                            None
                        }
                        None => None,
                    }
                }
                ResolvedMode::Range { head, .. } | ResolvedMode::RootCommit { head } => {
                    let spec = format!("{head}:{new_p}");
                    match blobs.get(&spec) {
                        Some(BlobResult::Text(s)) => Some(s.clone()),
                        Some(BlobResult::Binary) => {
                            file.is_binary = true;
                            None
                        }
                        None => None,
                    }
                }
            };
        }
    }

    Ok(parsed)
}

enum BlobResult {
    Text(String),
    Binary,
}

/// Loads all requested `<rev>:<path>` blobs in a single `git cat-file --batch` subprocess.
fn git_cat_file_batch(repo: &Path, specs: &[String]) -> Result<HashMap<String, BlobResult>> {
    if specs.is_empty() {
        return Ok(HashMap::new());
    }

    let mut child = Command::new("git")
        .current_dir(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to spawn `git cat-file --batch`")?;

    let mut stdin_buf = String::with_capacity(specs.len() * 64);
    for s in specs {
        stdin_buf.push_str(s);
        stdin_buf.push('\n');
    }

    // Write stdin on a background thread to guarantee zero pipe deadlocks on huge PRs
    let mut stdin = child.stdin.take().context("missing stdin")?;
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(stdin_buf.as_bytes());
    });

    let stdout = child.stdout.take().context("missing stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut map = HashMap::with_capacity(specs.len());

    for spec in specs {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let trimmed = header.trim_end_matches(&['\n', '\r'][..]);
        if trimmed.ends_with(" missing") || trimmed.ends_with(" ambiguous") {
            continue;
        }
        // Format: `<oid> <type> <size>`
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let Ok(size) = parts[2].parse::<usize>() else {
            continue;
        };

        let mut buf = vec![0u8; size];
        reader.read_exact(&mut buf)?;
        // Consume trailing newline after blob payload
        let mut nl = [0u8; 1];
        let _ = reader.read_exact(&mut nl);

        if buf.contains(&0) {
            map.insert(spec.clone(), BlobResult::Binary);
        } else {
            match String::from_utf8(buf) {
                Ok(text) => {
                    map.insert(spec.clone(), BlobResult::Text(text));
                }
                Err(_) => {
                    map.insert(spec.clone(), BlobResult::Binary);
                }
            }
        }
    }

    let _ = writer.join();
    let _ = child.wait();
    Ok(map)
}

fn load_untracked_files(repo: &Path) -> Result<Vec<RawFileDiff>> {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        .context("failed to list untracked files")?;
    if !out.status.success() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    for raw in out.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw) else {
            continue;
        };
        let Some(content) = read_worktree_file(repo, rel) else {
            continue;
        };
        let line_count = content.lines().count();
        let added_lines = if line_count == 0 {
            Vec::new()
        } else {
            (1..=line_count).collect()
        };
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
                new_start: if line_count > 0 { 1 } else { 0 },
                new_count: line_count,
                added_lines,
                removed_lines: Vec::new(),
            }],
        });
    }
    Ok(files)
}

fn read_worktree_file(repo: &Path, rel: &str) -> Option<String> {
    let path = repo.join(rel);
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_UNTRACKED_BYTES {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn git_show_single(repo: &Path, spec: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["show", spec])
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

/// Parses `git diff -M -U0` output into `RawFileDiff` entries.
/// Tracks exact remaining old/new lines inside each hunk so content lines starting with
/// `-- `, `++ `, `---`, or `diff --git` NEVER get mistaken for file headers!
fn parse_unified_diff(patch: &str) -> Vec<RawFileDiff> {
    let mut files = Vec::new();
    let mut current: Option<RawFileDiff> = None;
    let mut cur_old_line: usize = 0;
    let mut cur_new_line: usize = 0;
    let mut rem_old: usize = 0;
    let mut rem_new: usize = 0;

    for line in patch.lines() {
        // While inside an active hunk body, consume lines strictly by hunk counts
        if rem_old > 0 || rem_new > 0 {
            if let Some(file) = current.as_mut() {
                if let Some(hunk) = file.hunks.last_mut() {
                    if line.starts_with('\\') {
                        // `\ No newline at end of file` metadata line does not decrement counts
                        continue;
                    }
                    if line.starts_with('+') && rem_new > 0 {
                        hunk.added_lines.push(cur_new_line);
                        cur_new_line += 1;
                        rem_new -= 1;
                        continue;
                    }
                    if line.starts_with('-') && rem_old > 0 {
                        hunk.removed_lines.push(cur_old_line);
                        cur_old_line += 1;
                        rem_old -= 1;
                        continue;
                    }
                    if line.starts_with(' ') && rem_old > 0 && rem_new > 0 {
                        cur_old_line += 1;
                        cur_new_line += 1;
                        rem_old -= 1;
                        rem_new -= 1;
                        continue;
                    }
                }
            }
            // Fallback reset if malformed patch ended early
            rem_old = 0;
            rem_new = 0;
        }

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

        if line.starts_with("@@ ") {
            if let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(line) {
                cur_old_line = old_start;
                cur_new_line = new_start;
                rem_old = old_count;
                rem_new = new_count;
                file.hunks.push(RawHunk {
                    old_start,
                    old_count,
                    new_start,
                    new_count,
                    added_lines: Vec::new(),
                    removed_lines: Vec::new(),
                });
            }
            continue;
        }

        // Only parse file headers BEFORE the first hunk of this file
        if !file.hunks.is_empty() {
            continue;
        }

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
    if let Some(idx) = rest.find(" \"b/") {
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

/// Decodes Git's C-style quoted path escapes including octal UTF-8 sequences (`\303\251`).
fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if !(s.starts_with('"') && s.ends_with('"') && s.len() >= 2) {
        return s.to_string();
    }
    let inner = &s.as_bytes()[1..s.len() - 1];
    let mut out: Vec<u8> = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' && i + 1 < inner.len() {
            match inner[i + 1] {
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'0'..=b'7' if i + 3 < inner.len() => {
                    let oct = &inner[i + 1..i + 4];
                    if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                        let val = ((oct[0] - b'0') << 6)
                            | ((oct[1] - b'0') << 3)
                            | (oct[2] - b'0');
                        out.push(val);
                        i += 4;
                    } else {
                        out.push(inner[i + 1]);
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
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
    fn hunk_lines_starting_with_dashes_or_pluses_do_not_corrupt_paths() {
        let patch = "\
diff --git a/notes.sql b/notes.sql
index 3f6e631..67ff466 100644
--- a/notes.sql
+++ b/notes.sql
@@ -2 +1,0 @@ intro
--- removed sql comment
@@ -4 +2,0 @@ keep
----
@@ -5,0 +4 @@ last
+++ added pluses
";
        let files = parse_unified_diff(patch);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].old_path.as_deref(), Some("notes.sql"));
        assert_eq!(files[0].new_path.as_deref(), Some("notes.sql"));
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!(files[0].hunks.len(), 3);
        assert_eq!(files[0].hunks[0].removed_lines, vec![2]);
        assert_eq!(files[0].hunks[1].removed_lines, vec![4]);
        assert_eq!(files[0].hunks[2].added_lines, vec![4]);
    }

    #[test]
    fn decodes_octal_utf8_git_paths() {
        assert_eq!(unquote_git_path("\"src/caf\\303\\251.rs\""), "src/café.rs");
    }
}
