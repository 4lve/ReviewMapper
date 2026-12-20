use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::model::{DiffLineKind, ItemId, ReviewMap};
use crate::tui::state::HerdrTerminal;

/// Lists live terminals managed by `herdr-core` via `hc ls --json`.
pub fn list_terminals() -> Result<Vec<HerdrTerminal>> {
    let out = Command::new("hc")
        .args(["ls", "--json"])
        .output()
        .context("failed to run `hc ls --json` — is herdr-core (`hc`) installed?")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("`hc ls --json` failed: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_hc_ls_json(&stdout)
}

/// Sends a symbol-anchored note / prompt directly into a live `hc` agent terminal.
pub fn send_symbol_context(
    terminal_id: &str,
    map: &ReviewMap,
    item_id: ItemId,
    user_note: &str,
) -> Result<()> {
    let Some(item) = map.item(item_id) else {
        bail!("invalid symbol id {item_id}");
    };

    let line_span = match item.new_line_range.or(item.old_line_range) {
        Some((s, e)) => format!(":{s}-{e}"),
        None => String::new(),
    };

    let mut payload = format!(
        "[review-mapper] {}{} ({}) [{}]\n",
        item.file_path,
        line_span,
        item.qualified_name,
        item.change_kind.badge()
    );
    if !user_note.trim().is_empty() {
        payload.push_str(&format!("Note: {}\n", user_note.trim()));
    } else {
        payload.push_str("Please inspect this change and explain any subtle risks or invariants.\n");
    }

    // Include a tight diff snippet (up to 40 lines) so the agent has immediate anchor context
    payload.push_str("```diff\n");
    for dl in item.diff_lines.iter().take(40) {
        let p = match dl.kind {
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
            DiffLineKind::Context => ' ',
        };
        payload.push(p);
        payload.push_str(&dl.text);
        payload.push('\n');
    }
    if item.diff_lines.len() > 40 {
        payload.push_str("... (truncated)\n");
    }
    payload.push_str("```");

    let out = Command::new("hc")
        .args(["send", terminal_id, &payload])
        .output()
        .context("failed to execute `hc send`")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("`hc send` failed: {}", stderr.trim());
    }

    Ok(())
}

pub fn parse_hc_ls_json(raw: &str) -> Result<Vec<HerdrTerminal>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let val: Value = serde_json::from_str(trimmed)
        .context("failed to parse JSON output from `hc ls --json`")?;

    let arr = if let Some(a) = val.as_array() {
        a.as_slice()
    } else if let Some(a) = val.get("terminals").and_then(Value::as_array) {
        a.as_slice()
    } else if let Some(a) = val.get("items").and_then(Value::as_array) {
        a.as_slice()
    } else {
        return Ok(Vec::new());
    };

    let mut terminals = Vec::new();
    for entry in arr {
        let id = pick_str(entry, &["id", "address", "addr", "handle"])
            .unwrap_or_else(|| "?".to_string());
        let name = pick_str(entry, &["name", "title", "label"]).unwrap_or_else(|| id.clone());
        let command = pick_str(entry, &["command", "cmd", "program", "template"])
            .unwrap_or_default();
        let status = pick_str(entry, &["status", "state"]).unwrap_or_else(|| "live".to_string());
        terminals.push(HerdrTerminal {
            id,
            name,
            command,
            status,
        });
    }

    Ok(terminals)
}

fn pick_str(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}
