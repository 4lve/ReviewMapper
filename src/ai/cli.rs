use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::ai::{
    AiBackend, CLUSTER_JSON_SCHEMA, QaResponse, build_anchored_qa_prompt, build_cluster_prompt,
    parse_enrichment_json,
};
use crate::model::{AiEnrichment, ItemId, ReviewMap};

const AI_CLUSTER_TIMEOUT: Duration = Duration::from_secs(120);
const AI_QA_TIMEOUT: Duration = Duration::from_secs(90);

pub fn binary_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Integration with Antigravity CLI (`agy --sandbox --disable-slash-commands --output-format json ... --print <prompt>`).
/// Note: Intentionally omits `--mode plan` because Antigravity's plan mode creates an
/// implementation-plan artifact and pauses for approval instead of replying directly.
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
        let prompt = clamp_argv_prompt(&build_cluster_prompt(map), 64 * 1024);
        let stdout = run_cli(
            "agy",
            &[
                "--sandbox",
                "--disable-slash-commands",
                "--effort",
                "low",
                "--print-timeout",
                "115s",
                "--output-format",
                "json",
                "--json-schema",
                CLUSTER_JSON_SCHEMA,
                "--print",
                &prompt,
            ],
            None,
            &map.target.repo_root,
            AI_CLUSTER_TIMEOUT,
        )?;
        let json_payload = extract_structured_json(&stdout)?;
        parse_enrichment_json("agy", &json_payload, map.items.len())
    }

    fn ask_anchored(&self, map: &ReviewMap, item_id: ItemId, question: &str) -> Result<QaResponse> {
        let prompt = clamp_argv_prompt(&build_anchored_qa_prompt(map, item_id, question), 64 * 1024);
        let stdout = run_cli(
            "agy",
            &[
                "--sandbox",
                "--disable-slash-commands",
                "--effort",
                "low",
                "--print-timeout",
                "85s",
                "--output-format",
                "json",
                "--print",
                &prompt,
            ],
            None,
            &map.target.repo_root,
            AI_QA_TIMEOUT,
        )?;
        extract_qa_response(&stdout)
    }
}

/// Integration with Claude Code CLI (`claude -p --output-format json ...`).
/// Uses `--permission-mode plan` + read-only `--tools Read,Grep,Glob` so:
/// 1. Claude's internal `StructuredOutput` tool stays enabled for `--json-schema`, and
/// 2. Anchored Q&A can inspect surrounding callers/callees in the repo read-only.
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
        let stdout = run_cli(
            "claude",
            &[
                "-p",
                "--output-format",
                "json",
                "--json-schema",
                CLUSTER_JSON_SCHEMA,
                "--no-session-persistence",
                "--strict-mcp-config",
                "--permission-mode",
                "plan",
                "--tools",
                "Read,Grep,Glob",
            ],
            Some(&prompt),
            &map.target.repo_root,
            AI_CLUSTER_TIMEOUT,
        )?;
        let json_payload = extract_structured_json(&stdout)?;
        parse_enrichment_json("claude", &json_payload, map.items.len())
    }

    fn ask_anchored(&self, map: &ReviewMap, item_id: ItemId, question: &str) -> Result<QaResponse> {
        let prompt = build_anchored_qa_prompt(map, item_id, question);
        // Omit `--no-session-persistence` on Q&A so the returned `session_id` can be promoted
        // seamlessly into a full interactive `claude --resume <id>` session when pressing `A`!
        let stdout = run_cli(
            "claude",
            &[
                "-p",
                "--output-format",
                "json",
                "--strict-mcp-config",
                "--permission-mode",
                "plan",
                "--tools",
                "Read,Grep,Glob",
                "--allowedTools",
                "Read,Grep,Glob",
            ],
            Some(&prompt),
            &map.target.repo_root,
            AI_QA_TIMEOUT,
        )?;
        extract_qa_response(&stdout)
    }
}

fn clamp_argv_prompt(prompt: &str, max_bytes: usize) -> String {
    if prompt.len() <= max_bytes {
        return prompt.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !prompt.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (truncated to fit CLI argument limit)", &prompt[..end])
}

/// Runs a CLI binary safely in `cwd`:
/// - Optionally writes `stdin_data` on a dedicated thread (prevents >64KB pipe deadlocks)
/// - Reads `stdout` and `stderr` concurrently
/// - Enforces a hard timeout and kills the child process if it hangs
fn run_cli(
    bin: &str,
    args: &[&str],
    stdin_data: Option<&str>,
    cwd: &Path,
    timeout: Duration,
) -> Result<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch `{bin}`"))?;

    let writer_handle = if let Some(data) = stdin_data {
        let stdin_bytes = data.as_bytes().to_vec();
        child.stdin.take().map(|mut stdin| {
            thread::spawn(move || {
                let _ = stdin.write_all(&stdin_bytes);
            })
        })
    } else {
        None
    };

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

/// Parses the top-level JSON value from CLI stdout, tolerating leading warning lines
/// (e.g., `warning: ...` before `{...}` or `[...]`).
fn parse_cli_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    // Try parsing from the first line that starts with `{` or `[`
    for (idx, line) in trimmed.lines().enumerate() {
        let lt = line.trim();
        if lt.starts_with('{') || lt.starts_with('[') {
            if let Ok(v) = serde_json::from_str::<Value>(lt) {
                return Some(v);
            }
            let tail: String = trimmed.lines().skip(idx).collect::<Vec<_>>().join("\n");
            if let Ok(v) = serde_json::from_str::<Value>(&tail) {
                return Some(v);
            }
        }
    }
    None
}

fn check_envelope_error(val: &Value) -> Result<()> {
    if val.get("is_error").and_then(Value::as_bool) == Some(true) {
        let msg = val
            .get("result")
            .or_else(|| val.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("AI CLI returned is_error=true");
        bail!("{msg}");
    }
    if val
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("error"))
    {
        let msg = val
            .get("error")
            .or_else(|| val.get("response"))
            .and_then(Value::as_str)
            .unwrap_or("AI CLI returned status=ERROR");
        bail!("{msg}");
    }
    if let Some(err) = val.get("error") {
        if let Some(s) = err.as_str() {
            if !s.trim().is_empty() {
                bail!("AI CLI error: {s}");
            }
        } else if !err.is_null() {
            bail!("AI CLI error: {err}");
        }
    }
    Ok(())
}

fn extract_structured_from_object(val: &Value) -> Result<Option<String>> {
    check_envelope_error(val)?;

    if val.get("chapters").is_some() {
        return Ok(Some(val.to_string()));
    }
    if let Some(so) = val.get("structured_output") {
        if so.is_object() {
            return Ok(Some(so.to_string()));
        }
        if let Some(s) = so.as_str() {
            return Ok(Some(extract_balanced_json_object(s)?));
        }
    }
    for key in ["result", "response", "text", "output", "content"] {
        if let Some(inner) = val.get(key) {
            if inner.get("chapters").is_some() {
                return Ok(Some(inner.to_string()));
            }
            if let Some(s) = inner.as_str() {
                if let Ok(extracted) = extract_balanced_json_object(s) {
                    return Ok(Some(extracted));
                }
            }
        }
    }
    Ok(None)
}

/// Unwraps CLI JSON envelopes — supports:
/// - Claude Code's JSON array (`[{"type":"system",...}, ..., {"type":"result","structured_output":...}]`)
/// - Single JSON objects (`{"structured_output": ...}`, `{"result": ...}`, `{"response": ...}`)
/// - Leading `warning:` lines before JSON
/// Rejects error envelopes (`is_error: true`, `status: "ERROR"`, non-empty `error`) loudly.
pub fn extract_structured_json(raw: &str) -> Result<String> {
    if let Some(val) = parse_cli_json(raw) {
        if let Some(arr) = val.as_array() {
            // Inspect from the end so final `type == "result"` envelope wins
            for item in arr.iter().rev() {
                if let Some(found) = extract_structured_from_object(item)? {
                    return Ok(found);
                }
            }
            bail!("AI JSON array envelope did not contain `chapters` or `structured_output`");
        }
        if let Some(found) = extract_structured_from_object(&val)? {
            return Ok(found);
        }
        bail!("AI JSON envelope did not contain `chapters` or `structured_output`");
    }

    extract_balanced_json_object(raw.trim())
}

/// Extracts both the text answer AND optional `session_id` / `conversation_id` from
/// `--output-format json` (handling Claude JSON array envelopes, Agy JSON objects, and plain text).
pub fn extract_qa_response(raw: &str) -> Result<QaResponse> {
    let text = extract_text_response(raw)?;
    let session_id = parse_cli_json(raw).and_then(|val| extract_session_id(&val));
    Ok(QaResponse { text, session_id })
}

fn extract_session_id(val: &Value) -> Option<String> {
    if let Some(arr) = val.as_array() {
        for item in arr.iter().rev() {
            if let Some(sid) = extract_session_id_from_obj(item) {
                return Some(sid);
            }
        }
        return None;
    }
    extract_session_id_from_obj(val)
}

fn extract_session_id_from_obj(obj: &Value) -> Option<String> {
    for key in ["conversation_id", "session_id"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

/// Extracts plain text answer from `--output-format json` (handling Claude JSON array envelopes,
/// Agy `{"status":"SUCCESS","response":...}` envelopes, and plain text fallbacks).
pub fn extract_text_response(raw: &str) -> Result<String> {
    if let Some(val) = parse_cli_json(raw) {
        if let Some(arr) = val.as_array() {
            for item in arr.iter().rev() {
                check_envelope_error(item)?;
                if item.get("type").and_then(Value::as_str) == Some("result") {
                    if let Some(s) = item.get("result").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            return Ok(s.trim().to_string());
                        }
                    }
                }
            }
            // Fallback: last assistant text block in array
            for item in arr.iter().rev() {
                if let Some(blocks) = item
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    let texts: Vec<&str> = blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect();
                    if !texts.is_empty() {
                        return Ok(texts.join("\n").trim().to_string());
                    }
                }
            }
            let reason = val
            .get("finished_reason")
            .or_else(|| val.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!("AI JSON response contained no text answer (reason: {reason})");
        }

        check_envelope_error(&val)?;
        for key in ["response", "result", "text", "output", "content"] {
            if let Some(s) = val.get(key).and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    return Ok(s.trim().to_string());
                }
            }
        }
        let reason = val
            .get("finished_reason")
            .or_else(|| val.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!("AI JSON response contained no text answer (reason: {reason})");
    }

    // Fallback plain text (strip leading CLI warning lines)
    let cleaned: Vec<&str> = raw
        .lines()
        .skip_while(|l| l.trim().is_empty() || l.trim_start().starts_with("warning:"))
        .collect();
    let out = cleaned.join("\n").trim().to_string();
    if out.is_empty() {
        bail!("AI CLI returned an empty response");
    }
    Ok(out)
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
    fn unwraps_claude_array_structured_output_envelope() {
        let raw = r#"[{"type":"system","subtype":"init"},{"type":"assistant","message":{"content":[]}},{"type":"result","is_error":false,"result":"{\"chapters\":[]}","structured_output":{"chapters":[{"title":"Storage","intent":"Unify engine","item_ids":[0,1]}],"risk_flags":[]}}]"#;
        let inner = extract_structured_json(raw).unwrap();
        let enriched = parse_enrichment_json("claude", &inner, 3).unwrap();
        assert_eq!(enriched.chapters.len(), 1);
        assert_eq!(enriched.chapters[0].title, "Storage");
        assert_eq!(enriched.chapters[0].item_ids, vec![0, 1]);
    }

    #[test]
    fn unwraps_agy_envelope_with_leading_warning_line() {
        let raw = "warning: --mode plan notice\n{\"status\":\"SUCCESS\",\"response\":\"...\",\"structured_output\":{\"chapters\":[{\"title\":\"Entity Store\",\"intent\":\"Dedicated columns\",\"item_ids\":[0]}],\"risk_flags\":[]}}";
        let inner = extract_structured_json(raw).unwrap();
        let enriched = parse_enrichment_json("agy", &inner, 2).unwrap();
        assert_eq!(enriched.chapters[0].title, "Entity Store");
    }

    #[test]
    fn extracts_text_from_claude_array_and_agy_json() {
        let claude_raw = r#"[{"type":"system"},{"type":"result","is_error":false,"result":"No lock ordering cycle; lock drops before notify."}]"#;
        assert_eq!(
            extract_text_response(claude_raw).unwrap(),
            "No lock ordering cycle; lock drops before notify."
        );

        let agy_raw = r#"{"conversation_id":"conv-123","status":"SUCCESS","response":"Safe: Wait uses wait_once_if."}"#;
        let qa = extract_qa_response(agy_raw).unwrap();
        assert_eq!(qa.text, "Safe: Wait uses wait_once_if.");
        assert_eq!(qa.session_id.as_deref(), Some("conv-123"));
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

        let agy_err = r#"{"status":"ERROR","error":"empty prompt","response":""}"#;
        let err2 = extract_text_response(agy_err).unwrap_err();
        assert!(format!("{err2}").contains("empty prompt"));
    }
}
