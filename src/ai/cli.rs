use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::ai::{
    AiBackend, CLUSTER_JSON_SCHEMA, QaResponse, Question, build_cluster_prompt,
    parse_enrichment_json,
};
use crate::ai::chat::{BackgroundDir, Focus, background, message, plan_command};
use crate::git::reviewed_checkout;
use crate::model::{AiEnrichment, ReviewMap};

const AI_CLUSTER_TIMEOUT: Duration = Duration::from_secs(300);
const AI_QA_TIMEOUT: Duration = Duration::from_secs(180);
/// Reading a large change closely, or fixing several issues, takes a while.
const AI_WORK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Linux caps a single argument at 128 KiB.
const MAX_ARGV_PROMPT: usize = 110 * 1024;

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
        let prompt = build_cluster_prompt(map, MAX_ARGV_PROMPT);
        let stdout = run_cli(
            "agy",
            &[
                "--sandbox",
                "--disable-slash-commands",
                "--effort",
                "low",
                "--print-timeout",
                "295s",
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
        parse_enrichment_json("agy", &json_payload, map)
    }

    fn ask_anchored(&self, map: &ReviewMap, question: &Question) -> Result<QaResponse> {
        let prompt = clamp_argv_prompt(&message(map, question), MAX_ARGV_PROMPT);
        let background = question_background(map, question)?;
        let handed_over = background.args("agy", question.session.as_deref());
        let mut args: Vec<&str> = handed_over.iter().map(String::as_str).collect();
        args.extend([
                "--sandbox",
                "--disable-slash-commands",
                "--effort",
                "low",
                "--print-timeout",
                "175s",
                "--output-format",
                "json",
                "--print",
                &prompt,
        ]);
        let stdout = run_cli(
            "agy",
            &args,
            None,
            &reviewed_checkout(&map.target)?,
            AI_QA_TIMEOUT,
        )?;
        extract_qa_response(&stdout)
    }

    fn investigate(&self, prompt: &str, schema: &str, cwd: &Path) -> Result<String> {
        let args = ["--sandbox", "--disable-slash-commands", "--effort", "high"];
        let output = ["--output-format", "json", "--json-schema", schema, "--print", prompt];
        let args = [&args[..], &output].concat();
        extract_structured_json(&run_cli("agy", &args, None, cwd, AI_WORK_TIMEOUT)?)
    }

    fn edit(&self, prompt: &str, cwd: &Path) -> Result<String> {
        let args = ["--sandbox", "--mode", "accept-edits", "--disable-slash-commands"];
        let output = ["--output-format", "json", "--print", prompt];
        let args = [&args[..], &output].concat();
        extract_text_response(&run_cli("agy", &args, None, cwd, AI_WORK_TIMEOUT)?)
    }

    fn prompt_room(&self) -> usize {
        MAX_ARGV_PROMPT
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
        let prompt = build_cluster_prompt(map, 160 * 1024);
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
        parse_enrichment_json("claude", &json_payload, map)
    }

    fn ask_anchored(&self, map: &ReviewMap, question: &Question) -> Result<QaResponse> {
        let prompt = message(map, question);
        let background = question_background(map, question)?;
        let handed_over = background.args("claude", question.session.as_deref());
        // The session is kept, so later questions and `A` continue it
        let mut args: Vec<&str> = handed_over.iter().map(String::as_str).collect();
        args.extend([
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
        ]);
        let stdout = run_cli(
            "claude",
            &args,
            Some(&prompt),
            &reviewed_checkout(&map.target)?,
            AI_QA_TIMEOUT,
        )?;
        extract_qa_response(&stdout)
    }

    fn investigate(&self, prompt: &str, schema: &str, cwd: &Path) -> Result<String> {
        let reading = [&CLAUDE_WORK[..], &["--permission-mode", "dontAsk"]].concat();
        let tools = ["--tools", "Read,Grep,Glob", "--json-schema", schema];
        let args = [&reading[..], &tools].concat();
        extract_structured_json(&run_cli("claude", &args, Some(prompt), cwd, AI_WORK_TIMEOUT)?)
    }

    fn edit(&self, prompt: &str, cwd: &Path) -> Result<String> {
        // Accepts edits inside `cwd` only, and there is no tool that runs anything
        let args = ["--permission-mode", "acceptEdits", "--tools", "Read,Grep,Glob,Edit,Write"];
        let args = [&CLAUDE_WORK[..], &args].concat();
        extract_text_response(&run_cli("claude", &args, Some(prompt), cwd, AI_WORK_TIMEOUT)?)
    }

    fn prompt_room(&self) -> usize {
        160 * 1024
    }
}

/// Restricted mode keeps file access inside the directory and ignores settings that a reviewed
/// change could bring along.
const CLAUDE_WORK: [&str; 8] = [
    "-p",
    "--output-format",
    "json",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--restricted",
    "--allowedTools",
    "Read,Grep,Glob",
];

fn question_background(map: &ReviewMap, question: &Question) -> Result<BackgroundDir> {
    let focus = Focus {
        item: question.item_id,
        issue: question.issue.as_ref(),
        line: question.line,
        earlier: &question.earlier,
        ai: question.ai.as_ref(),
    };
    BackgroundDir::new(&background(map, &focus, true))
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

/// Runs one of the AI commands in `cwd` and returns what it printed.
fn run_cli(
    bin: &str,
    args: &[&str],
    stdin_data: Option<&str>,
    cwd: &Path,
    timeout: Duration,
) -> Result<String> {
    let mut cmd = plan_command(bin);
    cmd.args(args).current_dir(cwd);
    let out = capture(cmd, bin, stdin_data, timeout)?;
    if !out.status.success() {
        // Claude reports a used-up plan and the like on stdout, inside its JSON
        if let Some(val) = parse_cli_json(&out.stdout) {
            let entries = val.as_array().cloned().unwrap_or_else(|| vec![val]);
            entries.iter().rev().try_for_each(check_envelope_error)?;
        }
        let detail = if !out.stderr.trim().is_empty() { out.stderr.trim() } else { out.stdout.trim() };
        bail!("`{bin}` exited with {}: {}", out.status, detail);
    }
    Ok(out.stdout)
}

pub struct Captured {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// Processes to stop when the reviewer quits, so none keeps using the plan or editing.
static RUNNING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn stop_running() {
    let pids = RUNNING.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default();
    for pid in pids {
        let _ = Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status();
    }
}

/// Runs a command to its end:
/// - Optionally writes `stdin_data` on a dedicated thread (prevents >64KB pipe deadlocks)
/// - Reads `stdout` and `stderr` concurrently
/// - Enforces a hard timeout and kills the child process if it hangs
pub fn capture(
    mut cmd: Command,
    name: &str,
    stdin_data: Option<&str>,
    timeout: Duration,
) -> Result<Captured> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().with_context(|| format!("failed to launch `{name}`"))?;
    let pid = child.id();
    if let Ok(mut running) = RUNNING.lock() {
        running.push(pid);
    }

    let writer = stdin_data.zip(child.stdin.take()).map(|(data, mut stdin)| {
        let bytes = data.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        })
    });
    fn read_all(mut from: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = from.read_to_end(&mut buf);
            buf
        })
    }
    let stdout = child.stdout.take().map(read_all);
    let stderr = child.stderr.take().map(read_all);

    let start = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Ok(status),
            None if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(anyhow!("`{name}` timed out after {} min", timeout.as_secs() / 60));
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    };
    if let Ok(mut running) = RUNNING.lock() {
        running.retain(|&p| p != pid);
    }
    let status = status?;

    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let text = |handle: Option<thread::JoinHandle<Vec<u8>>>| {
        let bytes = handle.and_then(|h| h.join().ok()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(Captured { status, stdout: text(stdout), stderr: text(stderr) })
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

    if val.get("concepts").is_some() {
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
            if inner.get("concepts").is_some() {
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
            bail!("AI JSON array envelope did not contain `concepts` or `structured_output`");
        }
        if let Some(found) = extract_structured_from_object(&val)? {
            return Ok(found);
        }
        bail!("AI JSON envelope did not contain `concepts` or `structured_output`");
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

/// Finds a balanced top-level JSON object containing `"concepts"` inside a text/markdown blob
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
                                    if v.get("concepts").is_some() {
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
    bail!("AI response did not contain a valid JSON object with `concepts`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_claude_array_structured_output_envelope() {
        let raw = r#"[{"type":"system","subtype":"init"},{"type":"assistant","message":{"content":[]}},{"type":"result","is_error":false,"result":"{\"concepts\":[]}","structured_output":{"concepts":[{"title":"Storage","intent":"Unify engine","stories":[0,1]}],"risk_flags":[]}}]"#;
        let json = extract_structured_json(raw).unwrap();
        let enriched: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(enriched["concepts"].as_array().unwrap().len(), 1);
        assert_eq!(enriched["concepts"][0]["title"], "Storage");
        assert_eq!(enriched["concepts"][0]["stories"], serde_json::json!([0, 1]));
    }

    #[test]
    fn unwraps_agy_envelope_with_leading_warning_line() {
        let raw = "warning: --mode plan notice\n{\"status\":\"SUCCESS\",\"response\":\"...\",\"structured_output\":{\"concepts\":[{\"title\":\"Entity Store\",\"intent\":\"Dedicated columns\",\"stories\":[0]}],\"risk_flags\":[]}}";
        let json = extract_structured_json(raw).unwrap();
        let enriched: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(enriched["concepts"][0]["title"], "Entity Store");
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
    fn unwraps_fenced_result_string() {
        let raw = r#"{"result":"Here is {note}:\n```json\n{\"concepts\":[{\"title\":\"API\",\"intent\":\"Types\",\"stories\":[2,2]},{\"title\":\"Dup\",\"intent\":\"Extra\",\"stories\":[2,1]}],\"risk_flags\":[{\"item_id\":2,\"severity\":\"high\",\"reason\":\"breaking field\"}]}\n```"}"#;
        let json = extract_structured_json(raw).unwrap();
        let enriched: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(enriched["concepts"].as_array().unwrap().len(), 2);
        assert_eq!(enriched["concepts"][0]["stories"], serde_json::json!([2, 2]));
        assert_eq!(enriched["concepts"][1]["stories"], serde_json::json!([2, 1]));
        assert_eq!(enriched["risk_flags"][0]["item_id"], 2);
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
