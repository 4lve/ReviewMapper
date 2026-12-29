# review-mapper

Read a PR as code, in the order it runs.

`review-mapper` splits a diff into the functions, types and constants it touches, links them by
who calls whom, and lays them out as *stories*: an entry point first, then everything it calls,
nested in call order. Works best on Rust; other files are shown as plain hunks.

```sh
cargo install --path .

review-mapper                    # working tree changes
review-mapper 1033               # a GitHub PR (also #1033 or its URL; needs `gh`)
review-mapper my-branch          # a branch, against the branch it's stacked on (or the default)
review-mapper master...my-branch # any git range or commit
review-mapper -C ../repo 1033    # another repository
review-mapper 1033 --dump --code # print the stories instead of opening the TUI
```

## Reading

| Key | |
| --- | --- |
| `v` | every view state in one panel, and how to switch it |
| `Esc` | undo one thing; the footer says which |
| `1`–`6` | Flow, Impact, AI Concepts, Crate, Files, AI Review |
| `j`/`k`, `J`/`K`, `{`/`}` | next line, step, story |
| `Enter` on code | definitions of every name on that line, changed or not |
| `Enter` on a heading | fold or unfold the step |
| `g`, `[` | uses and users of the step, jump back |
| `e`, `w`, `z` | whole functions, wrap, full width |
| `R` | mark reviewed and go on |
| `s` | only the key changes, once the AI has picked them (also `--key`) |
| `i` | the author's description |
| `b` | on a stacked branch: include or leave out the branch below it |
| `F1` | everything else |

The top rows say which view is open, what the AI is doing, and what is shown or filtered out. The
footer names the pane your keys go to and what they do there.

Short on time? Let the AI look first (`C`), then `s` keeps only what it picked as key: the central
ideas, and decisions that are costly to get wrong. These steps carry a `★` in the full view, with a
note at the line saying what idea or rule the code relies on.

Constants sit inside the code or type using them; the rest share one step per file and type.

Underlined names are changed by the same diff; `↓`, `↑` and `→ story 3` say where to read them.
Reviewed marks are stored under `.git/review-mapper` and reopen when that code changes again.

## Commenting on a pull request

When you review a PR, you can write its review here and post it to GitHub.

| Key | |
| --- | --- |
| `m` | comment on the line under the cursor, or edit your comment there |
| `V` | select lines, for a comment or suggestion on all of them |
| `E` | suggest other code: edit the lines, and the author can apply it on GitHub |
| `D` | delete your comment under the cursor (twice) |
| `S` | the review: read it over, write a summary, pick a verdict, and post it with `P` (twice) |

You write in `$EDITOR`. Comments show up under their line (`✎`) and stay in `.git/review-mapper/drafts.json`
until you post them; everything then goes out as one review. If the PR gets new commits, your comments
move along with their lines the next time you open it. If the lines are gone, the comment is kept but not
posted.

GitHub only takes comments within three lines of a change. Further away, the comment goes on the file and
names the lines, and suggestions aren't possible.

## AI

Optional, through the `claude` CLI (or `agy` if `claude` isn't installed), and only when you ask. `--ai agy` picks `agy`, `--ai none` turns it off.

- `C` opens AI Concepts (tab `3`) and starts the AI. It groups the stories into concepts, still in
  call order, picks the key changes, and marks possible defects under the line they're about.
  Results are cached per diff; `C` twice asks again.
- `?` asks about the line under the cursor. `A` opens the same conversation in the CLI itself: it
  knows what you're looking at and what you asked before, and waits for you to type.

### AI Review

Tab `6` has the AI look for defects itself. `Enter` starts it; expect a few minutes, more on a large
change. One pass finds issues, reading the code around the change too. A second one, which only gets
the claims, tries to disprove each of them and looks at the history of the lines. For every issue
you see the code, what goes wrong and when, why it got in, a pattern that would have kept it out,
and other places with the same trap. What was ruled out stays at the end of the list, with the
reason. It won't find everything, so it adds to your own reading rather than replacing it.

| Key | |
| --- | --- |
| `Enter`, `o` | go to the issue's code, open it in `$EDITOR` |
| `Space` | choose an issue: fix the bug, fix it and bring in the pattern, or leave it |
| `F` | fix what's chosen, or the selected issue |
| `T` | compile the fixed code and run the tests of the crates it touches |
| `a`, `x` | apply the fix, throw it away |
| `d` | not an issue; the next review is told so |
| `p`, `P` | keep the issue's pattern, edit the kept ones |

Fixes are made in a copy of the code, so nothing changes until you have read the diff and press `a`.
Then the fix goes into your working tree, uncommitted, if the reviewed version is checked out.
Otherwise it becomes a commit on a `review-fixes/…` branch. Nothing is ever pushed.

The AI has no shell, neither when reviewing nor when fixing. `T` is what compiles and runs code, with
the repository's `target` directory (cargo only). Tests that fail are run again alone and on the code
before the fix, so you see which ones the fix broke. It doesn't run clippy.

Rust files a fix touches are formatted with `rustfmt` and the repository's settings, before you see the
diff. Files that weren't formatted to begin with are left as they are.

Kept patterns are in `.git/review-mapper/patterns.md`. Later reviews and fixes in this repository go by
them. Copy the ones that prove themselves into `CLAUDE.md` or `AGENTS.md`, so agents writing the code
see them as well.

`claude` runs on your Claude plan's included usage: the tool ignores API keys in the environment and
turns fast mode off, since those bill separately.

When the reviewed commit isn't checked out, both read an exported copy of it in
`~/.cache/review-mapper` (the last three are kept), never whatever branch you happen to be on.
`o` opens that copy too.
