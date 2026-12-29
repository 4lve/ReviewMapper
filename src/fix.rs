//! Fixes happen in a private copy of the reviewed code, so nothing changes until the reviewer says so.
//!
//! The copy has no `.git`. Git sees it through a separate index and the repository's own object store,
//! which turns the copy into a tree to diff, apply or commit without touching branch, index or files.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::ai::cli::capture;
use crate::ai::review::{Checks, Fix};
use crate::git::head_is_checked_out;
use crate::model::DiffTarget;

const CHECK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const FORMAT_TIMEOUT: Duration = Duration::from_secs(60);
/// Enough to hold the last errors without flooding the panel or a prompt.
const OUTPUT_LINES: usize = 120;

fn copies_dir() -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
        .unwrap_or_else(env::temp_dir)
        .join("review-mapper-fixes")
}

/// A copy of the code at some tree, gone when dropped.
pub struct Copy {
    root: PathBuf,
    pub code: PathBuf,
    git_dir: PathBuf,
}

impl Copy {
    pub fn of(repo: &Path, tree: &str) -> Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self::at(repo, tree, &format!("{}-{n}", std::process::id()))
    }

    fn at(repo: &Path, tree: &str, name: &str) -> Result<Self> {
        let root = copies_dir().join(name);
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        let code = root.join("code");
        fs::create_dir_all(&code)?;
        let copy = Self { root, code, git_dir: git_dir(repo)? };
        copy.git(&["read-tree", tree])?;
        copy.git(&["checkout-index", "--all", "--force"])?;
        Ok(copy)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        plumbing(&self.git_dir, &self.root.join("index"), &self.code, args)
    }

    /// Turns the copy into another tree. Files that stay the same keep their timestamps.
    fn reset_to(&self, tree: &str) -> Result<()> {
        self.git(&["add", "--all"])?;
        self.git(&["read-tree", "-u", "--reset", tree])?;
        Ok(())
    }

    /// The copy as it is now, as a tree.
    pub fn tree(&self) -> Result<String> {
        self.git(&["add", "--all"])?;
        self.git(&["write-tree"])
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Removes copies this process still has, for when it ends in the middle of a fix.
pub fn remove_copies() {
    let prefix = format!("{}-", std::process::id());
    for entry in fs::read_dir(copies_dir()).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn git_dir(repo: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(repo, &["rev-parse", "--absolute-git-dir"])?))
}

fn finish(mut cmd: Command, args: &[&str]) -> Result<String> {
    let out = cmd.output().context("failed to run git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo).args(args);
    finish(cmd, args)
}

fn plumbing(git_dir: &Path, index: &Path, work_tree: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(work_tree)
        .env("GIT_DIR", git_dir)
        .env("GIT_INDEX_FILE", index)
        .env("GIT_WORK_TREE", work_tree)
        .args(["-c", "core.fsmonitor=false"])
        .args(args);
    finish(cmd, args)
}

/// The reviewed version as a tree. Uncommitted work is captured as it is on disk right now.
pub fn reviewed_tree(target: &DiffTarget) -> Result<String> {
    let repo = &target.repo_root;
    match target.head_ref.as_deref() {
        Some(":INDEX") => git(repo, &["write-tree"]),
        Some(head) => git(repo, &["rev-parse", &format!("{head}^{{tree}}")]),
        None => {
            let git_dir = git_dir(repo)?;
            let scratch = copies_dir().join(format!("{}-snapshot", std::process::id()));
            fs::create_dir_all(&scratch)?;
            let index = scratch.join("index");
            // Starting from the real index spares hashing every file
            let real = git(repo, &["rev-parse", "--git-path", "index"])?;
            let _ = fs::copy(repo.join(real), &index);
            let tree = plumbing(&git_dir, &index, repo, &["add", "--all"])
                .and_then(|_| plumbing(&git_dir, &index, repo, &["write-tree"]));
            let _ = fs::remove_dir_all(&scratch);
            tree
        }
    }
}

/// Flags that keep the reviewer's diff settings from making a patch `git apply` can't read.
const PATCH_ARGS: [&str; 8] = [
    "diff",
    "--binary",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

fn patch_bytes(repo: &Path, base: &str, tree: &str) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(PATCH_ARGS)
        .args([base, tree])
        .output()
        .context("failed to run git diff")?;
    if !out.status.success() {
        bail!("git diff failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub fn patch(repo: &Path, base: &str, tree: &str) -> Result<String> {
    Ok(String::from_utf8_lossy(&patch_bytes(repo, base, tree)?).into_owned())
}

/// Where a fix can go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The reviewed version is what's on disk.
    WorkingTree,
    /// Something else is checked out, so the fix becomes a commit on its own branch.
    Branch,
}

pub fn destination(target: &DiffTarget) -> Destination {
    if head_is_checked_out(target) { Destination::WorkingTree } else { Destination::Branch }
}

/// Puts a fix where the reviewer can use it. Applying changes files or nothing, never half of it.
pub fn apply(target: &DiffTarget, fix: &mut Fix, titles: &[String]) -> Result<()> {
    let repo = &target.repo_root;
    match destination(target) {
        Destination::WorkingTree => {
            let patch = patch_bytes(repo, &fix.base, &fix.tree)?;
            let mut child = Command::new("git")
                .current_dir(repo)
                .args(["apply", "--whitespace=nowarn", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed to run git apply")?;
            child.stdin.take().context("git apply has no input")?.write_all(&patch)?;
            let out = child.wait_with_output()?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr);
                let why = why.lines().next().unwrap_or_default().trim_start_matches("error: ");
                bail!("nothing changed, your files differ from the reviewed ones: {why}");
            }
            fix.applied = Some("in your working tree, not committed".into());
        }
        Destination::Branch => {
            let head = target.head_ref.clone().context("no reviewed commit to branch from")?;
            let (name, parent) = match fix.branch.clone() {
                Some(earlier) => earlier,
                None => (free_branch(repo, &head)?, head),
            };
            let message = match titles {
                [title] => format!("fix: {title}"),
                _ => {
                    let list: String = titles.iter().map(|t| format!("- {t}\n")).collect();
                    format!("fix: issues found in review\n\n{list}")
                }
            };
            let commit =
                git(repo, &["commit-tree", &fix.tree, "-p", &parent, "-m", message.trim()])?;
            let old = if fix.branch.is_some() { parent.as_str() } else { "" };
            // Fails if the branch moved since, instead of dropping someone's commits
            git(repo, &["update-ref", &format!("refs/heads/{name}"), &commit, old])?;
            fix.applied = Some(format!("on branch {name}, not pushed"));
            fix.branch = Some((name, commit));
        }
    }
    Ok(())
}

fn free_branch(repo: &Path, head: &str) -> Result<String> {
    let short: String = head.chars().take(9).collect();
    for n in 1..100 {
        let name = match n {
            1 => format!("review-fixes/{short}"),
            _ => format!("review-fixes/{short}-{n}"),
        };
        let taken = ["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")];
        if git(repo, &taken).is_err() {
            return Ok(name);
        }
    }
    bail!("too many review-fixes branches for {short}")
}

/// Files a patch touches, relative to the repository.
pub fn files_in(patch: &str) -> Vec<String> {
    let mut files: Vec<String> = patch
        .lines()
        .filter_map(|l| l.strip_prefix("diff --git a/"))
        .filter_map(|l| l.split_once(" b/").map(|(file, _)| file.to_string()))
        .collect();
    files.dedup();
    files
}

/// Formats the Rust files a fix touches, as the AI has no shell to do it. Files that weren't formatted
/// before keep their layout, so the diff stays about the fix. Returns what the reviewer should know.
pub fn format(repo: &Path, copy: &Copy, base: &str) -> Result<String> {
    let patch = patch(repo, base, &copy.tree()?)?;
    let (mut left, mut failed) = (Vec::new(), Vec::new());
    for name in files_in(&patch).into_iter().filter(|f| f.ends_with(".rs")) {
        let path = copy.code.join(&name);
        // A link could lead out of the copy
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let code = fs::read_to_string(&path)?;
        let formatted = match rustfmt(repo, &copy.code, &name, &code) {
            Ok(formatted) => formatted,
            Err(e) => {
                failed.push(format!("{name} ({e:#})"));
                continue;
            }
        };
        if formatted == code {
            continue;
        }
        let before = Command::new("git")
            .current_dir(repo)
            .args(["cat-file", "blob", &format!("{base}:{name}")])
            .output()?;
        if before.status.success() {
            let before = String::from_utf8_lossy(&before.stdout);
            if !rustfmt(repo, &copy.code, &name, &before).is_ok_and(|f| f == before) {
                left.push(name);
                continue;
            }
        }
        fs::write(&path, formatted)?;
    }
    let mut notes = Vec::new();
    if !left.is_empty() {
        notes.push(format!("Not formatted, as they weren't before the fix: {}.", left.join(", ")));
    }
    if !failed.is_empty() {
        notes.push(format!("rustfmt failed on {}.", failed.join(", ")));
    }
    Ok(notes.join("\n"))
}

/// Goes through stdin, since rustfmt follows `mod` lines and rewrites files wherever they point. It
/// runs in the reviewer's checkout, so the reviewed code can't pick the toolchain.
fn rustfmt(repo: &Path, root: &Path, file: &str, code: &str) -> Result<String> {
    let mut cmd = Command::new("rustfmt");
    cmd.current_dir(repo).args(["--emit", "stdout", "--edition", &edition_of(root, file)]);
    let config = root.join(file).ancestors().skip(1).take_while(|d| d.starts_with(root)).find_map(
        |dir| ["rustfmt.toml", ".rustfmt.toml"].map(|n| dir.join(n)).into_iter().find(|p| p.is_file()),
    );
    if let Some(config) = config {
        cmd.arg("--config-path").arg(config);
    }
    let out = capture(cmd, "rustfmt", Some(code), FORMAT_TIMEOUT)?;
    if !out.status.success() {
        bail!("{}", out.stderr.lines().next().unwrap_or("no reason given"));
    }
    Ok(out.stdout)
}

/// Compiles everything and runs the tests of the crates a fix touches, in a copy of the fixed code.
pub fn check(repo: &Path, name: &str, fix: &Fix) -> Result<Checks> {
    // The same path every time lets cargo reuse what it built there
    let copy = Copy::at(repo, &fix.tree, &format!("check-{name}"))?;
    if !copy.code.join("Cargo.toml").is_file() {
        bail!("no Cargo.toml at the top of the repository, so there's no known way to test this");
    }
    // Build scripts may ask git for the commit; this repository only borrows objects
    let objects = git(repo, &["rev-parse", "--path-format=absolute", "--git-path", "objects"])?;
    git(&copy.code, &["init", "--quiet"])?;
    fs::write(copy.code.join(".git/objects/info/alternates"), format!("{objects}\n"))?;
    if let Ok(head) = git(repo, &["rev-parse", "HEAD"]) {
        fs::write(copy.code.join(".git/HEAD"), format!("{head}\n"))?;
    }

    let mut packages: Vec<String> =
        files_in(&fix.patch).iter().filter_map(|f| package_of(&copy.code, f)).collect();
    packages.sort();
    packages.dedup();
    let mut test = vec!["test".to_string()];
    if packages.is_empty() {
        test.push("--workspace".into());
    }
    test.extend(packages.into_iter().flat_map(|p| ["-p".to_string(), p]));
    test.push("--no-fail-fast".into());
    let check = ["check", "--workspace", "--all-targets"].map(String::from).to_vec();

    let cargo = Cargo {
        // Dependencies are already built there
        target_dir: env::var_os("CARGO_TARGET_DIR")
            .unwrap_or_else(|| OsString::from(repo.join("target"))),
        code: copy.code.clone(),
    };
    let checked = cargo.run(&check)?;
    if !checked.passed {
        // Only the fix's own failures count against it
        copy.reset_to(&fix.base)?;
        let before = cargo.run(&check)?;
        let note = if before.passed { "" } else { "It didn't compile before the fix either." };
        return Ok(Checks { note: note.into(), ..checked });
    }
    let tested = cargo.run(&test)?;
    let failed = failed_tests(&tested.output);
    if tested.passed || failed.is_empty() {
        return Ok(tested);
    }

    // A test may fail by chance, or have failed all along
    let only = |names: &[String]| {
        let mut args = test.clone();
        args.extend(["--".to_string(), "--exact".into()]);
        args.extend(names.iter().cloned());
        args
    };
    let alone = cargo.run(&only(&failed))?;
    let again = failed_tests(&alone.output);
    let (still, flaky): (Vec<String>, Vec<String>) =
        failed.into_iter().partition(|name| !alone.passed && again.contains(name));
    let (old, new) = if still.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        copy.reset_to(&fix.base)?;
        let before = failed_tests(&cargo.run(&only(&still))?.output);
        still.into_iter().partition(|name| before.contains(name))
    };
    let mut notes = Vec::new();
    for (names, what) in [
        (&new, "Broken by the fix"),
        (&old, "Failed before the fix too"),
        (&flaky, "Failed once, then passed when run alone"),
    ] {
        if !names.is_empty() {
            notes.push(format!("{what}: {}.", names.join(", ")));
        }
    }
    Ok(Checks {
        passed: new.is_empty(),
        command: tested.command,
        output: if new.is_empty() { String::new() } else { alone.output },
        note: notes.join("\n"),
    })
}

struct Cargo {
    target_dir: OsString,
    code: PathBuf,
}

impl Cargo {
    fn run(&self, args: &[String]) -> Result<Checks> {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(&self.code)
            .env("CARGO_TARGET_DIR", &self.target_dir)
            .env("CARGO_TERM_COLOR", "never")
            .args(args);
        let out = capture(cmd, "cargo", None, CHECK_TIMEOUT)?;
        Ok(Checks {
            passed: out.status.success(),
            command: format!("cargo {}", args.join(" ")),
            output: tail(&format!("{}\n{}", out.stderr.trim_end(), out.stdout.trim_end())),
            note: String::new(),
        })
    }
}

/// Names cargo lists under `failures:`.
fn failed_tests(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut listing = false;
    for line in output.lines() {
        if line == "failures:" {
            listing = true;
        } else if listing && let Some(name) = line.strip_prefix("    ") {
            let name = name.trim().to_string();
            // The same heading comes before the panic messages, which aren't names
            if !name.contains(' ') && !names.contains(&name) {
                names.push(name);
            }
        } else if !line.is_empty() {
            listing = false;
        }
    }
    names
}

fn tail(text: &str) -> String {
    let progress = ["Compiling ", "Checking ", "Downloading ", "Downloaded ", "Fresh ", "Blocking "];
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| !progress.iter().any(|p| l.trim_start().starts_with(p)))
        .filter(|l| !(l.starts_with("test ") && (l.ends_with("... ok") || l.contains("... ignored"))))
        .collect();
    lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n").trim().to_string()
}

/// The cargo package a file belongs to.
fn package_of(code: &Path, file: &str) -> Option<String> {
    manifest_of(code, file).map(|(_, name)| name)
}

/// The manifest of the package a file belongs to, and the package's name.
fn manifest_of(code: &Path, file: &str) -> Option<(String, String)> {
    let mut dir = code.join(file);
    while dir.pop() && dir.starts_with(code) {
        if let Ok(manifest) = fs::read_to_string(dir.join("Cargo.toml"))
            && let Some(name) = manifest_value(&manifest, "[package]", "name")
        {
            return Some((manifest, name));
        }
    }
    None
}

/// The edition cargo would format a file with.
fn edition_of(code: &Path, file: &str) -> String {
    let own = manifest_of(code, file).and_then(|(manifest, _)| {
        let inherits = manifest_value(&manifest, "[package]", "edition.workspace").is_some();
        manifest_value(&manifest, "[package]", "edition").filter(|e| !inherits && !e.starts_with('{'))
    });
    let shared = || {
        let root = fs::read_to_string(code.join("Cargo.toml")).ok()?;
        manifest_value(&root, "[workspace.package]", "edition")
    };
    own.or_else(shared).unwrap_or_else(|| "2024".into())
}

fn manifest_value(manifest: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == section;
        } else if inside
            && let Some((k, value)) = line.split_once('=')
            && k.trim() == key
        {
            let value = value.split('#').next().unwrap_or_default();
            return Some(value.trim().trim_matches('"').to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn target(repo: &Path, head: Option<String>) -> DiffTarget {
        DiffTarget {
            repo_root: repo.to_path_buf(),
            spec: "HEAD".into(),
            base_ref: None,
            head_ref: head,
            title: "test".into(),
            description: None,
            other_base: None,
            pull: None,
        }
    }

    fn edit(repo: &Path, base: &str, content: &str) -> Fix {
        let copy = Copy::of(repo, base).unwrap();
        fs::write(copy.code.join("a.txt"), content).unwrap();
        fs::write(copy.code.join("new.txt"), "new\n").unwrap();
        let tree = copy.tree().unwrap();
        Fix {
            base: base.into(),
            patch: patch(repo, base, &tree).unwrap(),
            tree,
            summary: String::new(),
            issues: BTreeMap::new(),
            checks: None,
            applied: None,
            branch: None,
        }
    }

    #[test]
    fn failed_tests_are_read_from_the_summary() {
        let output = "failures:\n\n---- a::b stdout ----\n\nthread 'a::b' panicked at x:\n    left: 1\n\n\nfailures:\n    a::b\n    c\n\ntest result: FAILED. 1 passed";
        assert_eq!(failed_tests(output), ["a::b", "c"]);
        assert!(failed_tests("error[E0308]: mismatched types\n    --> src/a.rs").is_empty());
    }

    #[test]
    fn only_files_that_were_formatted_get_formatted() {
        let repo = env::temp_dir().join(format!("review-mapper-fmt-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        let manifest = "[package]\nname = \"a\"\nedition = { workspace = true }\n\n[workspace.package]\nedition = \"2021\" # old\n";
        fs::write(repo.join("Cargo.toml"), manifest).unwrap();
        fs::write(repo.join("rustfmt.toml"), "tab_spaces = 2\n").unwrap();
        fs::write(repo.join("src/tidy.rs"), "mod messy;\nfn a() {\n  b();\n}\n").unwrap();
        fs::write(repo.join("src/messy.rs"), "fn   a(){}\n").unwrap();
        fs::write(repo.join("src/other.rs"), "fn   a(){}\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        let base = git(&repo, &["write-tree"]).unwrap();

        let copy = Copy::of(&repo, &base).unwrap();
        assert_eq!(edition_of(&copy.code, "src/tidy.rs"), "2021");
        let put = |name: &str, code: &str| fs::write(copy.code.join(name), code).unwrap();
        let read = |name: &str| fs::read_to_string(copy.code.join(name)).unwrap();
        put("src/tidy.rs", "mod messy;\nfn a() {\n      c( );\n}\n");
        put("src/messy.rs", "fn   b(){}\n");
        put("src/new.rs", "fn   n(){ x() }\n");
        let note = format(&repo, &copy, &base).unwrap();
        assert_eq!(read("src/tidy.rs"), "mod messy;\nfn a() {\n  c();\n}\n");
        assert_eq!(read("src/new.rs"), "fn n() {\n  x()\n}\n");
        assert_eq!(read("src/messy.rs"), "fn   b(){}\n");
        assert_eq!(read("src/other.rs"), "fn   a(){}\n");
        assert!(note.contains("src/messy.rs") && !note.contains("tidy"), "{note}");
        fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn fixes_stay_out_of_the_repository_until_applied() {
        let repo = env::temp_dir().join(format!("review-mapper-fix-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "t"],
            // Would break `git apply` if it reached the patch
            &["config", "diff.noprefix", "true"],
        ] {
            git(&repo, args).unwrap();
        }
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-qm", "first"]).unwrap();
        let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let read = |name: &str| fs::read_to_string(repo.join(name)).unwrap_or_default();

        let checked_out = target(&repo, Some(head.clone()));
        let base = reviewed_tree(&checked_out).unwrap();
        let mut fix = edit(&repo, &base, "two\n");
        assert_eq!(files_in(&fix.patch), ["a.txt", "new.txt"]);
        assert_eq!((read("a.txt").as_str(), read("new.txt").as_str()), ("one\n", ""));
        assert_eq!(git(&repo, &["status", "--porcelain"]).unwrap(), "");

        // An edit in the way leaves everything as it was
        fs::write(repo.join("a.txt"), "mine\n").unwrap();
        assert!(apply(&checked_out, &mut fix, &[]).is_err());
        assert_eq!((read("a.txt").as_str(), read("new.txt").as_str()), ("mine\n", ""));
        assert!(fix.applied.is_none());

        // Uncommitted work is part of what gets fixed
        let working = target(&repo, None);
        let mut fix = edit(&repo, &reviewed_tree(&working).unwrap(), "mine, fixed\n");
        assert!(fix.patch.contains("-mine"));
        apply(&working, &mut fix, &[]).unwrap();
        assert_eq!((read("a.txt").as_str(), read("new.txt").as_str()), ("mine, fixed\n", "new\n"));

        // With something else checked out, fixes pile up on a branch
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-qm", "second"]).unwrap();
        let mut fix = edit(&repo, &base, "two\n");
        apply(&checked_out, &mut fix, &["Lost write".into()]).unwrap();
        let (branch, first) = fix.branch.clone().unwrap();
        assert_eq!(git(&repo, &["show", &format!("{branch}:a.txt")]).unwrap(), "two");
        let mut again = edit(&repo, &fix.tree, "three\n");
        again.branch = fix.branch;
        apply(&checked_out, &mut again, &[]).unwrap();
        assert_eq!(git(&repo, &["rev-parse", &format!("{branch}~1")]).unwrap(), first);
        assert_eq!(git(&repo, &["rev-parse", &format!("{branch}~2")]).unwrap(), head);
        assert_eq!(read("a.txt"), "mine, fixed\n");
        fs::remove_dir_all(&repo).unwrap();
    }
}
