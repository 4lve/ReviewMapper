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

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    if !out.status.success() {
        let msg = extract_hc_error(&stderr)
            .or_else(|| extract_hc_error(&stdout))
            .unwrap_or_else(|| {
                if !stderr.trim().is_empty() {
                    stderr.trim().to_string()
                } else {
                    stdout.trim().to_string()
                }
            });
        bail!("`hc ls --json` failed: {msg}");
    }

    parse_hc_ls_json(&stdout)
}

/// Sends a concise, single-message symbol-anchored note directly into a live `hc` agent terminal.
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
    let abs_path = map.target.repo_root.join(&item.file_path);

    // Keep the message compact and single-paragraph-friendly so terminal TUIs don't submit early
    // on embedded newlines, while still giving exact path, line span, symbol, and key changed lines.
    let note = if user_note.trim().is_empty() {
        "Please inspect this change and check for subtle bugs or broken invariants."
    } else {
        user_note.trim()
    };

    let changed_summary: Vec<String> = item
        .diff_lines
        .iter()
        .filter(|dl| matches!(dl.kind, DiffLineKind::Added | DiffLineKind::Removed))
        .take(6)
        .map(|dl| {
            let p = if dl.kind == DiffLineKind::Added { '+' } else { '-' };
            let t: String = dl.text.trim().chars().take(70).collect();
            format!("{p}{t}")
        })
        .collect();

    let payload = if changed_summary.is_empty() {
        format!(
            "[review-mapper] {}{} ({}, {}) — {}",
            abs_path.display(),
            line_span,
            item.qualified_name,
            item.change_kind.badge(),
            note
        )
    } else {
        format!(
            "[review-mapper] {}{} ({}, {}) — {} | Key diff: {}",
            abs_path.display(),
            line_span,
            item.qualified_name,
            item.change_kind.badge(),
            note,
            changed_summary.join(" ; ")
        )
    };

    let out = Command::new("hc")
        .args(["send", "--", terminal_id, &payload])
        .output()
        .context("failed to execute `hc send`")?;

    if !out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = extract_hc_error(&stderr)
            .or_else(|| extract_hc_error(&stdout))
            .unwrap_or_else(|| {
                if !stderr.trim().is_empty() {
                    stderr.trim().to_string()
                } else {
                    stdout.trim().to_string()
                }
            });
        bail!("`hc send` failed: {msg}");
    }

    Ok(())
}

fn extract_hc_error(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let err = val.get("error")?;
    if let Some(msg) = err.get("message").and_then(Value::as_str) {
        return Some(msg.to_string());
    }
    err.as_str().map(str::to_string)
}

/// Parses `hc ls --json` output (handling real `herdr-core` fields: `address`, nested `status.state`,
/// `argv` array, `foreground.name`, `machine` prefix, and structured `{"error": ...}` envelopes).
pub fn parse_hc_ls_json(raw: &str) -> Result<Vec<HerdrTerminal>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let val: Value = serde_json::from_str(trimmed)
        .context("failed to parse JSON output from `hc ls --json`")?;

    if let Some(msg) = extract_hc_error(trimmed) {
        bail!("{msg}");
    }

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
        let base_id = pick_str(entry, &["address", "id", "addr", "handle"])
            .unwrap_or_else(|| "?".to_string());
        let id = match entry.get("machine").and_then(Value::as_str) {
            Some(m) if !m.is_empty() && !base_id.contains('/') => format!("{m}/{base_id}"),
            _ => base_id,
        };
        let name = pick_str(entry, &["name", "title", "label"]).unwrap_or_else(|| id.clone());
        let command = extract_command(entry);
        let status = extract_status(entry);

        terminals.push(HerdrTerminal {
            id,
            name,
            command,
            status,
        });
    }

    Ok(terminals)
}

fn extract_status(entry: &Value) -> String {
    if let Some(status_obj) = entry.get("status").and_then(Value::as_object) {
        let st = status_obj
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("live");
        if let Some(app) = status_obj.get("app").and_then(Value::as_str) {
            return format!("{st}:{app}");
        }
        return st.to_string();
    }
    pick_str(entry, &["status", "state"]).unwrap_or_else(|| "live".to_string())
}

fn extract_command(entry: &Value) -> String {
    if let Some(fg_name) = entry
        .get("foreground")
        .and_then(|fg| fg.get("name"))
        .and_then(Value::as_str)
    {
        if !fg_name.is_empty() {
            return fg_name.to_string();
        }
    }
    if let Some(argv) = entry.get("argv").and_then(Value::as_array) {
        if let Some(first) = argv.first().and_then(Value::as_str) {
            return first.to_string();
        }
    }
    pick_str(entry, &["command", "cmd", "program", "template"]).unwrap_or_default()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_herdr_core_json_schema() {
        let raw = r#"[{"address":"t1b","name":"review-mapper-claude","argv":["claude","review"],"foreground":{"name":"claude"},"status":{"app":"claude-code","state":"idle"}}]"#;
        let list = parse_hc_ls_json(raw).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "t1b");
        assert_eq!(list[0].name, "review-mapper-claude");
        assert_eq!(list[0].command, "claude");
        assert_eq!(list[0].status, "idle:claude-code");
    }

    #[test]
    fn surfaces_hc_error_envelopes() {
        let raw = r#"{"error":{"kind":"unavailable","message":"core stopped"}}"#;
        let err = parse_hc_ls_json(raw).unwrap_err();
        assert!(format!("{err}").contains("core stopped"));
    }
}
