//! Plain-text rendering of the stories for pipes, terminals without a TUI, and other tools.

use std::collections::HashSet;
use std::fmt::Write;

use crate::flow::keep_steps;
use crate::model::{DiffLineKind, FlowStep, ItemId, ReviewItem, ReviewMap};

/// `key` limits the output to those items.
pub fn render(map: &ReviewMap, with_code: bool, key: Option<&HashSet<ItemId>>) -> String {
    let mut out = String::new();
    let s = &map.stats;
    let _ = writeln!(
        out,
        "{}\n+{} -{} in {} files, {} stories",
        map.target.title,
        s.git_additions,
        s.git_deletions,
        s.total_files,
        map.stories.len()
    );
    for (i, story) in map.stories.iter().enumerate() {
        let wanted = |s: &FlowStep| key.is_none_or(|key| s.parts().any(|id| key.contains(&id)));
        let steps = keep_steps(&story.steps, wanted);
        if steps.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{}. {}  ({})", i + 1, story.title, story.subtitle);
        let depths: Vec<usize> = steps.iter().map(|s| s.depth).collect();
        for (step, prefix) in steps.iter().zip(tree_prefixes_for(&depths)) {
            let item = &map.items[step.item];
            let _ = writeln!(out, "   {prefix}{}", describe(map, step));
            if !with_code && !item.is_constant() && !step.attached.is_empty() {
                let names: Vec<&str> = step
                    .attached
                    .iter()
                    .map(|&id| map.items[id].name.as_str())
                    .collect();
                let indent = "  ".repeat(step.depth + 1);
                let _ = writeln!(out, "   {indent}with {}", names.join(", "));
            }
            if with_code {
                for &id in step.attached.iter().chain([&step.item]) {
                    write_diff(&mut out, &map.items[id]);
                }
            }
        }
    }
    out
}

fn describe(map: &ReviewMap, step: &FlowStep) -> String {
    let item = &map.items[step.item];
    let parts = || step.parts().map(|id| &map.items[id]);
    let mut line = format!(
        "{} {} +{} -{}  {}:{}",
        item.change_kind.badge(),
        step.label(&map.items),
        parts().map(|i| i.additions).sum::<usize>(),
        parts().map(|i| i.deletions).sum::<usize>(),
        item.file_path,
        item.start_line()
    );
    let mut seen = Vec::new();
    for h in &item.hazards {
        if seen.contains(&h.kind) {
            continue;
        }
        seen.push(h.kind);
        let at = h.line.map(|l| format!(" L{l}")).unwrap_or_default();
        let _ = write!(line, "  [{}{at}]", h.kind.badge());
    }
    if item.breaks_callers() && !item.unchanged_callers.is_empty() {
        let _ = write!(line, "  [{} unchanged uses]", item.unchanged_callers.len());
    }
    line
}

fn write_diff(out: &mut String, item: &ReviewItem) {
    for dl in &item.diff_lines {
        let (sign, line) = match dl.kind {
            DiffLineKind::Added => ('+', dl.new_line),
            DiffLineKind::Removed => ('-', dl.old_line),
            DiffLineKind::Context => (' ', dl.new_line),
            DiffLineKind::Separator => {
                let _ = writeln!(out, "         ...");
                continue;
            }
        };
        let _ = writeln!(out, "    {:>5} {sign} {}", line.unwrap_or(0), dl.text);
    }
    out.push('\n');
}

/// Box-drawing prefixes that turn step depths into a call tree.
pub fn tree_prefixes_for(depths: &[usize]) -> Vec<String> {
    // Walking backwards tells each row whether a later sibling continues its branch
    let mut open: Vec<bool> = Vec::new();
    let mut rows: Vec<String> = depths
        .iter()
        .rev()
        .map(|&depth| {
            open.resize(depth + 1, false);
            let mut prefix = String::new();
            for &continues in open.iter().take(depth).skip(1) {
                prefix.push_str(if continues { "│ " } else { "  " });
            }
            if depth > 0 {
                prefix.push_str(if open[depth] { "├ " } else { "└ " });
            }
            open[depth] = true;
            prefix
        })
        .collect();
    rows.reverse();
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_prefixes_draw_branches() {
        assert_eq!(
            tree_prefixes_for(&[0, 1, 2, 1, 0]),
            ["", "├ ", "│ └ ", "└ ", ""]
        );
    }
}
