mod ai;
mod analyze;
mod git;
mod lang;
mod model;
mod state_store;
mod tui;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};

use crate::ai::AiBackendKind;
use crate::analyze::{AnalyzeOptions, analyze_diff};
use crate::git::{GitLoadOptions, load_git_diff};
use crate::model::{ImpactCategory, ReviewMap};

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
    /// Git commit, ref, or range (e.g. HEAD, 46bd4bf470, master..HEAD, master...HEAD, working, staged)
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

    /// Print the semantic review map to stdout instead of launching the TUI
    #[arg(long)]
    dump: bool,

    /// Output the full analyzed review map as JSON
    #[arg(long)]
    json: bool,

    /// Skip scanning unchanged repository files for blast-radius callers
    #[arg(long)]
    no_blast_radius: bool,

    /// Maximum items per category shown in --dump mode
    #[arg(long, default_value_t = 12)]
    limit: usize,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let (target, raw_files) = load_git_diff(&GitLoadOptions {
        repo_path: cli.repo.clone(),
        target: cli.target.clone(),
        staged: cli.staged,
    })?;

    let map = analyze_diff(
        target,
        &raw_files,
        &AnalyzeOptions {
            scan_blast_radius: !cli.no_blast_radius,
            max_blast_refs_per_item: 15,
        },
    );

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&map)?);
        return Ok(());
    }

    if cli.dump {
        print_dump(&map, cli.limit);
        return Ok(());
    }

    tui::run_tui(map, cli.ai.into())
}

fn print_dump(map: &ReviewMap, limit: usize) {
    println!(
        "review-mapper :: {} ({})",
        map.target.title, map.target.spec
    );
    println!(
        "  files: {} | items: {} | git +{}/-{} (items +{}/-{}) | hazards: {} | edges: {} | chapters: {} | blast hits: {}",
        map.stats.total_files,
        map.stats.total_items,
        map.stats.git_additions,
        map.stats.git_deletions,
        map.stats.total_additions,
        map.stats.total_deletions,
        map.stats.hazard_items,
        map.edges.len(),
        map.deterministic_chapters.len(),
        map.stats.unchanged_caller_hits
    );
    println!("  crates: {}", map.stats.crates_touched.join(", "));
    println!();

    for cat in ImpactCategory::all() {
        let items: Vec<_> = map
            .reading_order
            .iter()
            .filter_map(|&id| map.item(id))
            .filter(|i| i.category == cat)
            .collect();
        if items.is_empty() {
            continue;
        }
        println!("=== {} ({}) ===", cat.title(), items.len());
        for item in items.iter().take(limit) {
            let vis = item.visibility.label();
            let vis_pad = if vis.is_empty() {
                String::new()
            } else {
                format!("{vis} ")
            };
            let links = format!(
                "←{} →{}{}{}",
                item.callers.len(),
                item.callees.len(),
                if item.covering_tests.is_empty() {
                    String::new()
                } else {
                    format!(" ✓{}t", item.covering_tests.len())
                },
                if item.unchanged_callers.is_empty() {
                    String::new()
                } else {
                    format!(" ⚠{} ext", item.unchanged_callers.len())
                }
            );
            let container = item
                .container
                .as_deref()
                .map(|c| format!("{c}::"))
                .unwrap_or_default();
            let hazard_tags = if item.hazards.is_empty() {
                String::new()
            } else {
                let tags: Vec<&str> = item.hazards.iter().map(|h| h.kind.badge()).collect();
                format!(" [{}]", tags.join(","))
            };
            println!(
                "  [{:>3}] {:<6} {}{}{}{}  (+{}/-{})  [{}]  {}",
                item.change_kind.badge(),
                item.kind.short_tag(),
                vis_pad,
                container,
                item.name,
                hazard_tags,
                item.additions,
                item.deletions,
                item.crate_name,
                links
            );
            if !item.signals.is_empty() {
                println!("        signals: {}", item.signals.join("; "));
            }
            if let Some(first_ext) = item.unchanged_callers.first() {
                println!(
                    "        blast:   {}:{}  {}",
                    first_ext.file_path, first_ext.line, first_ext.snippet
                );
            }
        }
        if items.len() > limit {
            println!("  ... and {} more", items.len() - limit);
        }
        println!();
    }
}
