use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::ai::{
    AiBackend, CLUSTER_JSON_SCHEMA, build_anchored_qa_prompt, build_cluster_prompt,
    parse_enrichment_json,
};
use crate::model::{AiEnrichment, ItemId, ReviewMap};

const AI_CLI_TIMEOUT: Duration = Duration::from_secs(90);

pub fn binary_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Integration with Antigravity CLI (`agy -p --sandbox --mode plan --output-format json --json-schema ...`).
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
                "--sandbox",
                "--mode",
                "plan",
                "--print-timeout",
                "90s",
                "--output-format",
                "json",
                "--json-schema",
                CLUSTER_JSON_SCHEMA,
                "--disable-slash-commands",
            ],
            &prompt,
            AI_CLI_TIMEOUT,
        )?;
        let json_payload = extract_structured_json(&stdout)?;
        parse_enrichment_json("agy", &json_payload, map.items.len())
    }

    fn ask_anchored(&self, map: &ReviewMap, item_id: ItemId, question: &str) -> Result<String> {
        let prompt = build_anchored_qa_prompt(map, item_id, question);
        let stdout = run_cli_with_stdin(
            "agy",
            &[
                "-p",
                "--sandbox",
                "--mode",
                "plan",
                "--print-timeout",
                "90s",
                "--output-format",
                "text",
                "--disable-slash-commands",
            ],
            &prompt,
            AI_CLI_TIMEOUT,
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
                "--strict-mcp-config",
            ],
            &prompt,
            AI_CLI_TIMEOUT,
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
                "--strict-mcp-config",
            ],
            &prompt,
            AI_CLI_TIMEOUT,
        )?;
        Ok(stdout.trim().to_string())
    }
}

/// Runs a CLI binary safely:
/// - Writes `stdin` on a dedicated thread (prevents >64KB pipe deadlocks and avoids masking stderr on EPIPE)
/// - Reads `stdout` and `stderr` concurrently
/// - Enforces a hard timeout and kills the child process if it hangs!
fn run_cli_with_stdin(bin: &str, args: &[&str], stdin_data: &str, timeout: Duration) -> Result<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to launch `{bin}`"))?;

    let stdin_bytes = stdin_data.as_bytes().to_vec();
    let writer_handle = child.stdin.take().map(|mut stdin| {
        thread::spawn(move || {
            let _ = stdin.write_all(&stdin_bytes);
        })
    });

    let stdout_handle = child.stdout.take().map(|mut out| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });

    let stderr_handle = child.stderr.take().map(|mut err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("`{bin}` timed out after {}s", timeout.as_secs());
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    };

    if let Some(h) = writer_handle {
        let _ = h.join();
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    if !status.success() {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("`{bin}` exited with {}: {}", status, detail);
    }

    Ok(stdout)
}

/// Unwraps CLI JSON envelopes (Claude's `{"structured_output": ...}`, `{"result": ...}`, or raw JSON)
/// while explicitly rejecting error envelopes (`"is_error": true` or `"error": ...`).
pub fn extract_structured_json(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if val.get("is_error").and_then(Value::as_bool) == Some(true) {
            let msg = val
                .get("result")
                .or_else(|| val.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("AI CLI returned is_error=true");
            bail!("{msg}");
        }
        if let Some(err) = val.get("error") {
            if !err.is_null() {
                bail!("AI CLI error: {err}");
            }
        }
        if val.get("chapters").is_some() {
            return Ok(trimmed.to_string());
        }
        if let Some(so) = val.get("structured_output") {
            if so.is_object() {
                return Ok(so.to_string());
            }
            if let Some(s) = so.as_str() {
                return extract_balanced_json_object(s);
            }
        }
        for key in ["result", "response", "text", "output", "content"] {
            if let Some(inner) = val.get(key) {
                if inner.get("chapters").is_some() {
                    return Ok(inner.to_string());
                }
                if let Some(s) = inner.as_str() {
                    if let Ok(extracted) = extract_balanced_json_object(s) {
                        return Ok(extracted);
                    }
                }
            }
        }
        bail!("AI JSON envelope did not contain `chapters` or `structured_output`");
    }

    extract_balanced_json_object(trimmed)
}

/// Finds a balanced top-level JSON object containing `"chapters"` inside a text/markdown blob
/// (avoids breaking if prose outside the JSON contains braces).
fn extract_balanced_json_object(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i;
            let mut depth = 0usize;
            let mut in_str = false;
            let mut escape = false;
            let mut j = i;
            while j < bytes.len() {
                let b = bytes[j];
                if in_str {
                    if escape {
                        escape = false;
                    } else if b == b'\\' {
                        escape = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' => depth += 1,
                        b'}' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                let candidate = &text[start..=j];
                                if let Ok(v) = serde_json::from_str::<Value>(candidate) {
                                    if v.get("chapters").is_some() {
                                        return Ok(candidate.to_string());
                                    }
                                }
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
        }
        i += 1;
    }
    bail!("AI response did not contain a valid JSON object with `chapters`")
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
    fn unwraps_fenced_result_string_and_dedups_ids() {
        let raw = r#"{"result":"Here is {note}:\n```json\n{\"chapters\":[{\"title\":\"API\",\"intent\":\"Types\",\"item_ids\":[2,2]},{\"title\":\"Dup\",\"intent\":\"Extra\",\"item_ids\":[2,1]}],\"risk_flags\":[{\"item_id\":2,\"severity\":\"high\",\"reason\":\"breaking field\"}]}\n```"}"#;
        let inner = extract_structured_json(raw).unwrap();
        let enriched = parse_enrichment_json("agy", &inner, 5).unwrap();
        assert_eq!(enriched.chapters.len(), 2);
        assert_eq!(enriched.chapters[0].item_ids, vec![2]);
        assert_eq!(enriched.chapters[1].item_ids, vec![1]);
        assert_eq!(enriched.risk_flags.len(), 1);
    }

    #[test]
    fn rejects_error_envelopes_loudly() {
        let raw = r#"{"type":"result","is_error":true,"result":"rate limited"}"#;
        let err = extract_structured_json(raw).unwrap_err();
        assert!(format!("{err}").contains("rate limited"));
    }
}
