# review-mapper

Read a PR as code, in the order it runs.

`review-mapper` splits a diff into the functions, types and constants it touches, links them by
who calls whom, and lays them out as *stories*: an entry point first, then everything it calls,
nested in call order. Works best on Rust; other files are shown as plain hunks.

```sh
cargo install --path .

review-mapper                    # working tree changes
review-mapper 1033               # a GitHub PR (also #1033 or its URL; needs `gh`)
review-mapper master...my-branch # any git range or commit
review-mapper -C ../repo 1033    # another repository
review-mapper 1033 --dump --code # print the stories instead of opening the TUI
```

## Reading

| Key | |
| --- | --- |
| `1`–`5` | Flow, Impact, AI Concepts, Crate, Files |
| `j`/`k`, `J`/`K`, `{`/`}` | next line, step, story |
| `Enter` on code | definitions of every name on that line, changed or not |
| `Enter` on a heading | fold or unfold the step |
| `g`, `[` | uses and users of the step, jump back |
| `e`, `w`, `z` | full context, wrap, zoom |
| `R` | mark reviewed and go on |
| `i` | the author's description |
| `F1` | everything else |

Underlined names are changed by the same diff; `↓`, `↑` and `→ story 3` say where to read them.
Reviewed marks are stored under `.git/review-mapper` and reopen when that code changes again.

AI (`claude` or `agy`) is optional and only runs when you ask for it. `--ai none` turns it off.
