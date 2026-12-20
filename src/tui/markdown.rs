use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::highlight::highlight_plain_code_line;

const MD_TEXT: Color = Color::Rgb(215, 222, 232);
const MD_BOLD: Color = Color::White;
const MD_HEADING: Color = Color::Rgb(122, 182, 255);
const MD_SUBHEADING: Color = Color::Rgb(95, 200, 210);
const MD_CODE_FG: Color = Color::Rgb(235, 198, 110);
const MD_CODE_BG: Color = Color::Rgb(36, 42, 56);
const MD_LINK: Color = Color::Rgb(122, 182, 255);
const MD_MUTED: Color = Color::Rgb(132, 142, 160);
const MD_BORDER: Color = Color::Rgb(68, 76, 92);
const MD_GREEN: Color = Color::Rgb(120, 210, 140);
const MD_RED: Color = Color::Rgb(235, 110, 115);
const MD_PURPLE: Color = Color::Rgb(198, 130, 230);

/// Renders a Markdown answer string into styled `ratatui::text::Line`s with:
/// - Headings (`#`, `##`, `###`)
/// - Fenced code blocks (`rust`/`rs` with full Rust syntax highlighting, `diff` with +/- colors)
/// - Bullet & numbered lists (preserving indentation)
/// - Blockquotes & horizontal rules
/// - Inline `**bold**`, `*italic*`, `` `code` ``, and `[label](url)` links (stripping noisy `file://` URLs)
pub fn render_markdown(input: &str, indent: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_code_block = false;
    let mut code_lang = String::new();

    for raw_line in input.lines() {
        let trimmed = raw_line.trim();

        // Fenced code block open / close
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_block {
                in_code_block = true;
                code_lang = rest.trim().to_ascii_lowercase();
                let label = if code_lang.is_empty() {
                    "code".to_string()
                } else {
                    code_lang.clone()
                };
                out.push(Line::from(vec![
                    Span::raw(indent.to_string()),
                    Span::styled(
                        format!("┌─ {label} "),
                        Style::default().fg(MD_BORDER),
                    ),
                    Span::styled("────────────────────", Style::default().fg(MD_BORDER)),
                ]));
            } else {
                in_code_block = false;
                code_lang.clear();
                out.push(Line::from(vec![
                    Span::raw(indent.to_string()),
                    Span::styled("└─────────────────────────", Style::default().fg(MD_BORDER)),
                ]));
            }
            continue;
        }

        if in_code_block {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled("│ ", Style::default().fg(MD_BORDER)),
            ];
            let is_rust = matches!(code_lang.as_str(), "rust" | "rs");
            let is_diff = code_lang == "diff";
            if is_rust {
                spans.extend(highlight_plain_code_line(raw_line, true, false, 0));
            } else if is_diff {
                let col = if raw_line.starts_with('+') && !raw_line.starts_with("+++") {
                    MD_GREEN
                } else if raw_line.starts_with('-') && !raw_line.starts_with("---") {
                    MD_RED
                } else if raw_line.starts_with("@@") {
                    MD_SUBHEADING
                } else {
                    MD_TEXT
                };
                spans.push(Span::styled(raw_line.to_string(), Style::default().fg(col)));
            } else {
                spans.push(Span::styled(
                    raw_line.to_string(),
                    Style::default().fg(MD_CODE_FG),
                ));
            }
            out.push(Line::from(spans));
            continue;
        }

        if trimmed.is_empty() {
            out.push(Line::from(""));
            continue;
        }

        // Horizontal rule
        if (trimmed.len() >= 3)
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                || trimmed.chars().all(|c| c == '*' || c == ' ')
                || trimmed.chars().all(|c| c == '_' || c == ' '))
            && trimmed.chars().any(|c| c != ' ')
        {
            out.push(Line::from(vec![
                Span::raw(indent.to_string()),
                Span::styled(
                    "────────────────────────────────────────",
                    Style::default().fg(MD_BORDER),
                ),
            ]));
            continue;
        }

        // Headings (`#`, `##`, `###`, `####`)
        if let Some((level, heading_text)) = parse_heading(trimmed) {
            let col = if level <= 2 { MD_HEADING } else { MD_SUBHEADING };
            let mut spans = vec![Span::raw(indent.to_string())];
            spans.extend(parse_inline(
                heading_text,
                Style::default().fg(col).add_modifier(Modifier::BOLD),
            ));
            out.push(Line::from(spans));
            continue;
        }

        // Blockquote (`> ...`)
        if let Some(quoted) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled("▎ ", Style::default().fg(MD_PURPLE)),
            ];
            spans.extend(parse_inline(
                quoted.trim_start(),
                Style::default()
                    .fg(MD_MUTED)
                    .add_modifier(Modifier::ITALIC),
            ));
            out.push(Line::from(spans));
            continue;
        }

        // Unordered bullet (`- `, `* `) with preserved leading indentation
        let leading_spaces = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let after_spaces = &raw_line[leading_spaces..];
        if let Some(item_text) = after_spaces
            .strip_prefix("- ")
            .or_else(|| after_spaces.strip_prefix("* "))
        {
            let mut spans = vec![
                Span::raw(format!("{indent}{}", " ".repeat(leading_spaces))),
                Span::styled(
                    "• ",
                    Style::default()
                        .fg(MD_SUBHEADING)
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            spans.extend(parse_inline(item_text, Style::default().fg(MD_TEXT)));
            out.push(Line::from(spans));
            continue;
        }

        // Ordered list (`1. `, `2. `, ...)
        if let Some((num_prefix, rest)) = parse_numbered_list(after_spaces) {
            let mut spans = vec![
                Span::raw(format!("{indent}{}", " ".repeat(leading_spaces))),
                Span::styled(
                    format!("{num_prefix} "),
                    Style::default()
                        .fg(MD_SUBHEADING)
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            spans.extend(parse_inline(rest, Style::default().fg(MD_TEXT)));
            out.push(Line::from(spans));
            continue;
        }

        // Normal paragraph line
        let mut spans = vec![Span::raw(format!("{indent}{}", " ".repeat(leading_spaces)))];
        spans.extend(parse_inline(after_spaces, Style::default().fg(MD_TEXT)));
        out.push(Line::from(spans));
    }

    if in_code_block {
        out.push(Line::from(vec![
            Span::raw(indent.to_string()),
            Span::styled("└─────────────────────────", Style::default().fg(MD_BORDER)),
        ]));
    }

    out
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((hashes, text.trim()));
        }
    }
    None
}

fn parse_numbered_list(s: &str) -> Option<(&str, &str)> {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let after = &s[digits..];
    if let Some(rest) = after.strip_prefix(". ") {
        return Some((&s[..digits + 1], rest));
    }
    None
}

/// UTF-8-safe inline Markdown parser supporting `` `code` ``, `**bold**`, `*italic*`, and `[label](url)`.
fn parse_inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;

    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style| {
        if !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(buf), style));
        }
    };

    while i < len {
        // Inline code `` `...` ``
        if chars[i] == '`' {
            if let Some(end) = ((i + 1)..len).find(|&j| chars[j] == '`') {
                flush(&mut buf, &mut spans, base);
                let code: String = chars[(i + 1)..end].iter().collect();
                spans.push(Span::styled(
                    format!(" {code} "),
                    Style::default().fg(MD_CODE_FG).bg(MD_CODE_BG),
                ));
                i = end + 1;
                continue;
            }
        }

        // Markdown link `[label](url)` — show clean styled label (strips verbose `file://...` URLs)
        if chars[i] == '[' {
            if let Some(close_bracket) = ((i + 1)..len).find(|&j| chars[j] == ']') {
                if close_bracket + 1 < len && chars[close_bracket + 1] == '(' {
                    if let Some(close_paren) = ((close_bracket + 2)..len).find(|&j| chars[j] == ')')
                    {
                        flush(&mut buf, &mut spans, base);
                        let label: String = chars[(i + 1)..close_bracket].iter().collect();
                        let clean_label = label.trim_matches('`').to_string();
                        spans.push(Span::styled(
                            clean_label,
                            Style::default()
                                .fg(MD_LINK)
                                .add_modifier(Modifier::UNDERLINED),
                        ));
                        i = close_paren + 1;
                        continue;
                    }
                }
            }
        }

        // Bold `**...**`
        if i + 1 < len && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) =
                ((i + 2)..len.saturating_sub(1)).find(|&j| chars[j] == '*' && chars[j + 1] == '*')
            {
                flush(&mut buf, &mut spans, base);
                let inner: String = chars[(i + 2)..end].iter().collect();
                let bold_style = base.fg(MD_BOLD).add_modifier(Modifier::BOLD);
                spans.extend(parse_inline(&inner, bold_style));
                i = end + 2;
                continue;
            }
        }

        // Italic `*...*` (avoid matching lone `* ` or multiplication)
        if chars[i] == '*' && i + 1 < len && chars[i + 1] != ' ' && chars[i + 1] != '*' {
            if let Some(end) =
                ((i + 1)..len).find(|&j| chars[j] == '*' && chars[j - 1] != ' ')
            {
                flush(&mut buf, &mut spans, base);
                let inner: String = chars[(i + 1)..end].iter().collect();
                spans.push(Span::styled(
                    inner,
                    base.add_modifier(Modifier::ITALIC),
                ));
                i = end + 1;
                continue;
            }
        }

        buf.push(chars[i]);
        i += 1;
    }

    flush(&mut buf, &mut spans, base);
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_bullets_links_bold_inline_code_and_rust_blocks() {
        let md = "\
## Lock Ordering
- **Safe:** [`complete_job`](file:///tmp/mod.rs#L10) holds `state.lock()` briefly.
- *Note:* handles UTF-8 `αβγ` cleanly.

```rust
let mut guard = state.lock();
guard.count += 1;
```
";
        let lines = render_markdown(md, "  ");
        let plain: String = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Lock Ordering"));
        assert!(!plain.contains("## "));
        assert!(plain.contains("complete_job"));
        assert!(!plain.contains("file:///tmp/mod.rs"));
        assert!(plain.contains("┌─ rust"));
        assert!(plain.contains("let mut guard = state.lock();"));
        assert!(plain.contains("αβγ"));
    }
}
