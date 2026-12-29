//! Comments on a GitHub pull request: drafts kept locally, and sending them as one review.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git::{read_file_at, pull_files};
use crate::model::{DiffTarget, PullRef, RawHunk};

/// Which version of a file a line number counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    /// Before the change
    Left,
    /// After the change
    Right,
}

/// A comment that hasn't been sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub path: String,
    pub side: Side,
    pub start: usize,
    pub end: usize,
    /// GitHub takes no comment on these lines, so it goes on the file and names them.
    pub on_file: bool,
    /// The lines as they were, to find them again after a push.
    pub code: String,
    pub body: String,
    /// The PR's head commit that the line numbers are for.
    pub head: String,
}

impl Draft {
    pub fn place(&self) -> String {
        let lines = if self.start == self.end {
            self.start.to_string()
        } else {
            format!("{}-{}", self.start, self.end)
        };
        let old = if self.side == Side::Left { " (old)" } else { "" };
        format!("{}:{lines}{old}", self.path)
    }

    pub fn same_lines(&self, other: &Self) -> bool {
        (&self.path, self.side, self.start, self.end)
            == (&other.path, other.side, other.start, other.end)
    }

    /// What a comment on the whole file says, which has no line of its own to point at.
    fn file_body(&self) -> String {
        let old = if self.side == Side::Left { " before this change" } else { "" };
        let lines = if self.start == self.end {
            format!("Line {}", self.start)
        } else {
            format!("Lines {}-{}", self.start, self.end)
        };
        format!("{lines}{old}:\n\n{}", self.body)
    }
}

/// What the reviewer has written about one pull request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Drafts {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub comments: Vec<Draft>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Verdict {
    #[default]
    Comment,
    Approve,
    RequestChanges,
}

impl Verdict {
    pub const ALL: [Verdict; 3] = [Verdict::Comment, Verdict::Approve, Verdict::RequestChanges];

    pub fn name(self) -> &'static str {
        match self {
            Verdict::Comment => "Comment",
            Verdict::Approve => "Approve",
            Verdict::RequestChanges => "Request changes",
        }
    }

    fn event(self) -> &'static str {
        match self {
            Verdict::Comment => "COMMENT",
            Verdict::Approve => "APPROVE",
            Verdict::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// A file of the PR as GitHub shows it.
#[derive(Debug, Clone)]
pub struct PullFile {
    pub old_path: Option<String>,
    pub hunks: Vec<RawHunk>,
}

pub type PullFiles = HashMap<String, PullFile>;

/// GitHub only takes comments on the lines its diff shows, all of them in one hunk.
pub fn in_diff(files: &PullFiles, draft: &Draft) -> bool {
    files.get(&draft.path).is_some_and(|file| {
        file.hunks.iter().any(|h| {
            let (first, count) = match draft.side {
                Side::Left => (h.old_start, h.old_count),
                Side::Right => (h.new_start, h.new_count),
            };
            draft.start >= first && draft.end < first + count
        })
    })
}

/// The text of some lines, counted from 1.
pub fn lines_of(text: &str, start: usize, end: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    Some(lines.get(start.checked_sub(1)?..end)?.join("\n"))
}

/// Moves drafts written for an earlier version of the PR to where their lines are now. Those whose
/// lines are gone keep their old commit, which marks them as not to be sent.
pub fn catch_up(target: &DiffTarget, pull: &PullRef, comments: &mut [Draft]) -> Result<()> {
    if comments.iter().all(|d| d.head == pull.head) {
        return Ok(());
    }
    let files = pull_files(&target.repo_root, pull)?;
    for draft in comments.iter_mut().filter(|d| d.head != pull.head) {
        let Some(file) = files.get(&draft.path) else {
            continue;
        };
        let (rev, path) = match draft.side {
            Side::Left => (&pull.base, file.old_path.as_ref().unwrap_or(&draft.path)),
            Side::Right => (&pull.head, &draft.path),
        };
        let text = read_file_at(&target.repo_root, rev, path).unwrap_or_default();
        let Some(start) = find_lines(&text, &draft.code, draft.start) else {
            continue;
        };
        let mut moved = draft.clone();
        moved.end = start + (draft.end - draft.start);
        moved.start = start;
        moved.head.clone_from(&pull.head);
        if moved.on_file || in_diff(&files, &moved) {
            *draft = moved;
        }
    }
    Ok(())
}

/// The line where `code` starts, the closest one to `near` if it's there several times.
fn find_lines(text: &str, code: &str, near: usize) -> Option<usize> {
    let text: Vec<&str> = text.lines().collect();
    let code: Vec<&str> = code.split('\n').collect();
    let starts = text.windows(code.len()).enumerate().filter(|(_, w)| *w == code.as_slice());
    starts.map(|(i, _)| i + 1).min_by_key(|start| start.abs_diff(near))
}

/// The body's suggestion block, as a range of its lines including the fences.
fn suggestion_lines(body: &str) -> Option<(usize, usize)> {
    let ticks = |line: &str| line.bytes().take_while(|b| *b == b'`').count();
    let lines: Vec<&str> = body.lines().collect();
    let is_open = |l: &&str| ticks(l) >= 3 && l[ticks(l)..].trim() == "suggestion";
    let open = lines.iter().position(is_open)?;
    let fence = ticks(lines[open]);
    let is_close = |l: &&str| ticks(l) >= fence && l[ticks(l)..].trim().is_empty();
    let close = lines[open + 1..].iter().position(is_close)?;
    Some((open, open + 1 + close))
}

/// The code a comment suggests.
pub fn suggested(body: &str) -> Option<String> {
    let (open, close) = suggestion_lines(body)?;
    Some(body.lines().skip(open + 1).take(close - open - 1).collect::<Vec<_>>().join("\n"))
}

/// The comment with `code` as its suggestion, in place of an earlier one.
pub fn with_suggestion(body: &str, code: &str) -> String {
    let runs = code.split(|c| c != '`').map(str::len);
    let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
    let code = if code.is_empty() { String::new() } else { format!("{code}\n") };
    let block = format!("{fence}suggestion\n{code}{fence}");
    let lines: Vec<&str> = body.lines().collect();
    match suggestion_lines(body) {
        Some((open, close)) => {
            let (before, after) = (&lines[..open], &lines[close + 1..]);
            [before, &[block.as_str()], after].concat().join("\n")
        }
        None if body.trim().is_empty() => block,
        None => format!("{}\n\n{block}", body.trim_end()),
    }
}

/// How the PR is on GitHub right now.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub head_ref_oid: String,
    /// OPEN, CLOSED or MERGED
    pub state: String,
    pub viewer_did_author: bool,
    #[serde(skip)]
    pub login: String,
    /// A review started on GitHub and never submitted; there can only be one.
    #[serde(skip)]
    pub has_pending: bool,
}

pub fn status(pull: &PullRef) -> Result<Status> {
    let query = "query($owner:String!,$name:String!,$number:Int!){viewer{login} \
        repository(owner:$owner,name:$name){pullRequest(number:$number){\
        headRefOid state viewerDidAuthor reviews(states:PENDING,first:1){totalCount}}}}";
    let (owner, name) = pull.slug.split_once('/').context("unexpected repository name")?;
    let variables = json!({"owner": owner, "name": name, "number": pull.number});
    let reply = graphql(pull, query, variables)?;
    let info = &reply["data"]["repository"]["pullRequest"];
    let mut status: Status =
        serde_json::from_value(info.clone()).context("unexpected answer from GitHub")?;
    status.login = reply["data"]["viewer"]["login"].as_str().unwrap_or_default().to_string();
    status.has_pending = info["reviews"]["totalCount"].as_u64().is_some_and(|n| n > 0);
    Ok(status)
}

fn review_payload(pull: &PullRef, summary: &str, comments: &[&Draft]) -> Value {
    let comments: Vec<Value> = comments
        .iter()
        .map(|d| {
            let mut comment =
                json!({"path": d.path, "body": d.body, "line": d.end, "side": d.side});
            if d.start < d.end {
                comment["start_line"] = json!(d.start);
                comment["start_side"] = json!(d.side);
            }
            comment
        })
        .collect();
    let mut review = json!({"commit_id": pull.head, "comments": comments});
    if !summary.trim().is_empty() {
        review["body"] = json!(summary.trim());
    }
    review
}

/// Sends everything as one review, or nothing at all. Returns its address.
pub fn post(pull: &PullRef, summary: &str, verdict: Verdict, drafts: &[Draft]) -> Result<String> {
    let (on_file, on_lines): (Vec<&Draft>, Vec<&Draft>) = drafts.iter().partition(|d| d.on_file);
    let reviews = format!("repos/{}/pulls/{}/reviews", pull.slug, pull.number);
    let mut review = review_payload(pull, summary, &on_lines);
    let address = |reply: &Value| reply["html_url"].as_str().unwrap_or(&pull.url).to_string();
    if on_file.is_empty() {
        review["event"] = json!(verdict.event());
        return Ok(address(&gh(pull, "POST", &reviews, &review)?));
    }

    // Comments on files can only be added to a review that isn't submitted yet
    let pending = gh(pull, "POST", &reviews, &review)?;
    let id = pending["id"].as_u64().context("GitHub gave the review no id")?;
    let finish = || -> Result<String> {
        for draft in on_file {
            let mutation = "mutation($review:ID!,$path:String!,$body:String!){\
                addPullRequestReviewThread(input:{pullRequestReviewId:$review,path:$path,\
                body:$body,subjectType:FILE}){thread{id}}}";
            let variables = json!({
                "review": pending["node_id"],
                "path": draft.path,
                "body": draft.file_body(),
            });
            let reply = graphql(pull, mutation, variables)?;
            if reply["data"]["addPullRequestReviewThread"]["thread"].is_null() {
                bail!("GitHub took no comment on {}", draft.path);
            }
        }
        let event = json!({"event": verdict.event()});
        Ok(address(&gh(pull, "POST", &format!("{reviews}/{id}/events"), &event)?))
    };
    finish().map_err(|e| match gh(pull, "DELETE", &format!("{reviews}/{id}"), &json!({})) {
        Ok(_) => e,
        Err(_) => e.context("an unfinished review may be left on GitHub, look there first"),
    })
}

fn graphql(pull: &PullRef, query: &str, variables: Value) -> Result<Value> {
    gh(pull, "POST", "graphql", &json!({"query": query, "variables": variables}))
}

fn gh(pull: &PullRef, method: &str, endpoint: &str, body: &Value) -> Result<Value> {
    let mut child = Command::new("gh")
        .args(["api", "--hostname", &pull.host, "--method", method, endpoint, "--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("this needs the GitHub CLI (`gh`)")?;
    let mut input = child.stdin.take().context("gh has no input")?;
    // If gh stops early, its own message says why
    let _ = input.write_all(body.to_string().as_bytes());
    drop(input);
    let out = child.wait_with_output()?;
    let reply = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    if !out.status.success() {
        bail!("{}", refusal(&reply, &String::from_utf8_lossy(&out.stderr)));
    }
    Ok(reply)
}

/// GitHub's reason: the details are in the reply, the status in what gh prints.
fn refusal(reply: &Value, stderr: &str) -> String {
    let details = reply["errors"].as_array().into_iter().flatten().filter_map(|e| {
        let text = e.as_str().or_else(|| e["message"].as_str());
        text.or_else(|| e["field"].as_str()).map(str::to_string)
    });
    let details: Vec<String> = details.collect();
    // gh may print hints around its own message
    let status = stderr.lines().find_map(|l| l.strip_prefix("gh: ")).unwrap_or(stderr.trim());
    match details.as_slice() {
        [] => status.to_string(),
        list => format!("{} ({status})", list.join("; ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(side: Side, start: usize, end: usize) -> Draft {
        Draft {
            path: "a.rs".into(),
            side,
            start,
            end,
            on_file: false,
            code: String::new(),
            body: "why?".into(),
            head: "abc".into(),
        }
    }

    #[test]
    fn a_suggestion_replaces_the_earlier_one_and_keeps_the_words() {
        let first = with_suggestion("Shorter:", "let a = 1;\nlet b = 2;");
        assert_eq!(first, "Shorter:\n\n```suggestion\nlet a = 1;\nlet b = 2;\n```");
        assert_eq!(suggested(&first).unwrap(), "let a = 1;\nlet b = 2;");
        let second = with_suggestion(&format!("{first}\nOk?"), "");
        assert_eq!(second, "Shorter:\n\n```suggestion\n```\nOk?");
        assert_eq!(suggested(&second).unwrap(), "");

        // Code with fences of its own needs a longer one around it
        let doc = "/// ```\n/// x();\n/// ```";
        let body = with_suggestion("", doc);
        assert!(body.starts_with("````suggestion\n"), "{body}");
        assert_eq!(suggested(&body).unwrap(), doc);
        assert_eq!(suggested("plain"), None);
    }

    #[test]
    fn comments_stay_within_one_hunk_of_their_side() {
        let hunk = |old_start, new_start| RawHunk {
            old_start,
            old_count: 7,
            new_start,
            new_count: 8,
            added_lines: vec![],
            removed_lines: vec![],
        };
        let file = PullFile { old_path: None, hunks: vec![hunk(10, 10), hunk(30, 31)] };
        let files = HashMap::from([("a.rs".to_string(), file)]);
        assert!(in_diff(&files, &draft(Side::Right, 10, 17)));
        assert!(!in_diff(&files, &draft(Side::Left, 10, 17)));
        assert!(!in_diff(&files, &draft(Side::Right, 17, 31)));
        assert!(!in_diff(&files, &draft(Side::Right, 9, 10)));
    }

    #[test]
    fn code_is_found_again_where_it_is_closest() {
        let text = "x\na\nb\ny\nz\na\nb\n";
        assert_eq!(find_lines(text, "a\nb", 5), Some(6));
        assert_eq!(find_lines(text, "a\nb", 1), Some(2));
        assert_eq!(find_lines(text, "a\nc", 1), None);
        assert_eq!(lines_of(text, 2, 3).unwrap(), "a\nb");
        assert_eq!(lines_of(text, 7, 8), None);
    }

    #[test]
    fn a_review_names_line_ranges_and_the_commit_that_was_read() {
        let pull = PullRef {
            host: "github.com".into(),
            slug: "o/r".into(),
            number: 1,
            url: String::new(),
            base: "b".into(),
            head: "abc".into(),
        };
        let (one, many) = (draft(Side::Left, 3, 3), draft(Side::Right, 3, 5));
        let review = review_payload(&pull, " ", &[&one, &many]);
        let expected = json!({"commit_id": "abc", "comments": [
            {"path": "a.rs", "body": "why?", "line": 3, "side": "LEFT"},
            {"path": "a.rs", "body": "why?", "line": 5, "side": "RIGHT",
             "start_line": 3, "start_side": "RIGHT"},
        ]});
        assert_eq!(review, expected);
    }

    #[test]
    fn githubs_reasons_are_shown() {
        let reply = json!({"message": "Unprocessable Entity", "errors": ["Line could not be resolved"]});
        let text = refusal(&reply, "hint: wait\ngh: Unprocessable Entity (HTTP 422)\n");
        assert_eq!(text, "Line could not be resolved (Unprocessable Entity (HTTP 422))");
    }
}
