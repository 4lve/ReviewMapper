mod ai;
mod analyze;
mod define;
mod fix;
mod flow;
mod git;
mod graph;
mod lang;
mod model;
mod outline;
mod pr;
mod state_store;
mod tui;

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};

use crate::ai::AiBackendKind;
use crate::analyze::{AnalyzeOptions, analyze_diff};
use crate::git::{GitLoadOptions, load_git_diff};
use crate::model::ReviewMap;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAiBackend {
    Auto,
    Agy,
    Claude,
    None,
}

impl From<CliAiBackend> for AiBackendKind {
    fn from(value: CliAiBackend) -> Self {
        match value {
            CliAiBackend::Auto => AiBackendKind::Auto,
            CliAiBackend::Agy => AiBackendKind::Agy,
            CliAiBackend::Claude => AiBackendKind::Claude,
            CliAiBackend::None => AiBackendKind::Disabled,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "review-mapper",
    version,
    about = "Code-first semantic diff mapper and TUI for reviewing Rust & AI-assisted PRs"
)]
struct Cli {
    /// What to review: a PR (123, #123, pr/123, URL), branch, commit, range (master...HEAD),
    /// working, or staged. A branch is compared with the branch it's stacked on, if any.
    target: Option<String>,

    /// Path to the git repository (defaults to current directory)
    #[arg(short = 'C', long = "repo", default_value = ".")]
    repo: PathBuf,

    /// Diff staged changes only
    #[arg(long)]
    staged: bool,

    /// AI backend for optional intent clustering & anchored Q&A
    #[arg(long, value_enum, default_value_t = CliAiBackend::Auto)]
    ai: CliAiBackend,

    /// Print the change as call-ordered stories instead of launching the TUI
    #[arg(long)]
    dump: bool,

    /// With --dump, include each step's diff
    #[arg(long, requires = "dump")]
    code: bool,

    /// Show only the key changes, once the AI has picked them (C in the TUI)
    #[arg(long)]
    key: bool,

    /// Output the full analyzed review map as JSON
    #[arg(long)]
    json: bool,

    /// Skip scanning unchanged repository files for blast-radius callers
    #[arg(long)]
    no_blast_radius: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let load = |target: Option<String>, staged: bool| -> Result<ReviewMap> {
        let (target, raw_files) = load_git_diff(&GitLoadOptions {
            repo_path: cli.repo.clone(),
            target,
            staged,
        })?;
        let options = AnalyzeOptions {
            scan_blast_radius: !cli.no_blast_radius,
            max_blast_refs_per_item: 15,
        };
        Ok(analyze_diff(target, &raw_files, &options))
    };
    let map = load(cli.target.clone(), cli.staged)?;

    if cli.json {
        return print(&serde_json::to_string_pretty(&map)?);
    }

    if cli.dump {
        let key = cli.key.then(|| state_store::load_cached_concepts(&map).map(|ai| ai.key_set()));
        if key.as_ref().is_some_and(|k| k.as_ref().is_none_or(HashSet::is_empty)) {
            anyhow::bail!(
                "The AI hasn't picked key changes for this yet. Open it without --dump and press C."
            );
        }
        return print(&outline::render(&map, cli.code, key.flatten().as_ref()));
    }

    tui::run_tui(map, cli.ai.into(), cli.key, &|spec| load(Some(spec.to_string()), false))
}

/// Prints without panicking when the reader (`head`, `less`) closes the pipe early.
fn print(text: &str) -> Result<()> {
    match writeln!(io::stdout().lock(), "{text}") {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}
