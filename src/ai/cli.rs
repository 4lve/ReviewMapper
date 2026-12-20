use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::ai::{
    AiBackend, CLUSTER_JSON_SCHEMA, build_anchored_qa_prompt, build_cluster_prompt,
    parse_enrichment_json,
};
use crate::model::{AiEnrichment, ItemId, ReviewMap};

pub fn binary_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Integration with Antigravity CLI (`agy -p --output-format json --json-schema ...`).
pub struct AgyBackend;

impl AgyBackend {
    pub fn new() -> Self {
        Self
    }
}

impl AiBackend for AgyBackend {
    fn name(&self) -> &'static str {
        "agy"
    }

    fn cluster_and_flag(&self, map: &ReviewMap) -> Result<AiEnrichment> {
        let prompt = build_cluster_prompt(map);
        let stdout = run_cli_with_stdin(
            "agy",
            &[
                "-p",
                "--output-format",
                "json",
                "--json-schema",
                CLUSTER_JSON_SCHEMA,
                "--disable-slash-commands",
            ],
            &prompt,
        )?;
        let json_payload = extract_structured_json(&stdout)?;
        parse_enrichment_json("agy", &json_payload, map.items.len())
    }

    fn ask_anchored(&self, map: &ReviewMap, item_id: ItemId, question: &str) -> Result<String> {
        let prompt = build_anchored_qa_prompt(map, item_id, question);
        let stdout = run_cli_with_stdin(
            "agy",
            &["-p", "--output-format", "text", "--disable-slash-commands"],
            &prompt,
        )?;
        Ok(stdout.trim().to_string())
    }
}

/// Integration with Claude Code CLI (`claude -p --output-format json --json-schema ...`).
pub struct ClaudeBackend;

impl ClaudeBackend {
    pub fn new() -> Self {
        Self
    }
}

impl AiBackend for ClaudeBackend {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn cluster_and_flag(&self, map: &ReviewMap) -> Result<AiEnrichment> {
        let prompt = build_cluster_prompt(map);
        let stdout = run_cli_with_stdin(
            "claude",
            &[
                "-p",
                "--output-format",
                "json",
                "--json-schema",
                CLUSTER_JSON_SCHEMA,
                "--no-session-persistence",
                "--tools",
                "",
            ],
            &prompt,
        )?;
        let json_payload = extract_structured_json(&stdout)?;
        parse_enrichment_json("claude", &json_payload, map.items.len())
    }

    fn ask_anchored(&self, map: &ReviewMap, item_id: ItemId, question: &str) -> Result<String> {
        let prompt = build_anchored_qa_prompt(map, item_id, question);
        let stdout = run_cli_with_stdin(
            "claude",
            &[
                "-p",
                "--output-format",
                "text",
                "--no-session-persistence",
                "--tools",
                "",
            ],
            &prompt,
        )?;
        Ok(stdout.trim().to_string())
    }
}

fn run_cli_with_stdin(bin: &str, args: &[&str], stdin_data: &str) -> Result<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to launch `{bin}`"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_data.as_bytes())
            .with_context(|| format!("failed to write prompt to `{bin}` stdin"))?;
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("failed waiting for `{bin}`"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("`{bin}` exited with {}: {}", output.status, detail);
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Unwraps CLI JSON envelopes (such as Claude's `{"structured_output": ...}` or `{"result": "..."}`
/// or raw JSON / markdown-fenced JSON) into the inner cluster JSON object string.
pub fn extract_structured_json(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if val.get("chapters").is_some() {
            return Ok(trimmed.to_string());
        }
        if let Some(so) = val.get("structured_output") {
            if so.is_object() {
                return Ok(so.to_string());
            }
            if let Some(s) = so.as_str() {
                return extract_from_text_blob(s);
            }
        }
        for key in ["result", "response", "text", "output", "content"] {
            if let Some(inner) = val.get(key) {
                if inner.get("chapters").is_some() {
                    return Ok(inner.to_string());
                }
                if let Some(s) = inner.as_str() {
                    if let Ok(extracted) = extract_from_text_blob(s) {
                        return Ok(extracted);
                    }
                }
            }
        }
    }

    extract_from_text_blob(trimmed)
}

fn extract_from_text_blob(text: &str) -> Result<String> {
    let start = text
        .find('{')
        .context("AI response did not contain a JSON object")?;
    let end = text
        .rfind('}')
        .context("AI response did not contain a closing JSON brace")?;
    if end < start {
        bail!("malformed JSON braces in AI response");
    }
    Ok(text[start..=end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_claude_structured_output_envelope() {
        let raw = r#"{"type":"result","structured_output":{"chapters":[{"title":"Storage","intent":"Unify engine","item_ids":[0,1]}],"risk_flags":[]}}"#;
        let inner = extract_structured_json(raw).unwrap();
        let enriched = parse_enrichment_json("claude", &inner, 3).unwrap();
        assert_eq!(enriched.chapters.len(), 1);
        assert_eq!(enriched.chapters[0].title, "Storage");
        assert_eq!(enriched.chapters[0].item_ids, vec![0, 1]);
    }

    #[test]
    fn unwraps_fenced_result_string() {
        let raw = r#"{"result":"```json\n{\"chapters\":[{\"title\":\"API\",\"intent\":\"Types\",\"item_ids\":[2]}],\"risk_flags\":[{\"item_id\":2,\"severity\":\"high\",\"reason\":\"breaking field\"}]}\n```"}"#;
        let inner = extract_structured_json(raw).unwrap();
        let enriched = parse_enrichment_json("agy", &inner, 5).unwrap();
        assert_eq!(enriched.chapters.len(), 1);
        assert_eq!(enriched.risk_flags.len(), 1);
    }
}
