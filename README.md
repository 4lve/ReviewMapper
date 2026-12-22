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
| `1`–`5` | Flow, Impact, AI Concepts, Crate, Files |
| `j`/`k`, `J`/`K`, `{`/`}` | next line, step, story |
| `Enter` on code | definitions of every name on that line, changed or not |
| `Enter` on a heading | fold or unfold the step |
| `g`, `[` | uses and users of the step, jump back |
| `e`, `w`, `z` | whole functions, wrap, full width |
| `R` | mark reviewed and go on |
| `s` | only the key changes, about a fifth of the code (also `--key`) |
| `i` | the author's description |
| `b` | on a stacked branch: include or leave out the branch below it |
| `F1` | everything else |

The top rows say which view is open, what the AI is doing, and what is shown or filtered out. The
footer names the pane your keys go to and what they do there.

Short on time? `s` keeps only the code that matters most: core logic, locking, disk writes and
changed behavior, spread over the whole change. These steps carry a `★` in the full view. After an
AI run (`C`) the AI picks them instead, and says at the line what idea or rule the code relies on.

Constants sit inside the code or type using them; the rest share one step per file and type.

Underlined names are changed by the same diff; `↓`, `↑` and `→ story 3` say where to read them.
Reviewed marks are stored under `.git/review-mapper` and reopen when that code changes again.

## AI

Optional, through the `claude` CLI (or `agy` if `claude` isn't installed), and only when you ask. `--ai agy` picks `agy`, `--ai none` turns it off.

- `C` opens AI Concepts (tab `3`) and starts the AI. It groups the stories into concepts, still in
  call order, picks the key changes, and marks possible defects under the line they're about.
  Results are cached per diff; `C` twice asks again.
- `?` asks about the line under the cursor; `A` continues in the CLI itself.

When the reviewed commit isn't checked out, both read an exported copy of it in
`~/.cache/review-mapper` (the last three are kept), never whatever branch you happen to be on.
`o` opens that copy too.
