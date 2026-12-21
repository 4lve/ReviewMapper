use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::model::{DiffLine, DiffLineKind};

/// Safe, fast, UTF-8-aware Rust syntax highlighter for single code/diff lines
/// with word-level inline diff emphasis overlays and optional horizontal scroll offset.
pub fn highlight_diff_line(
    line: &DiffLine,
    is_rust: bool,
    h_scroll_chars: usize,
) -> Vec<Span<'static>> {
    if line.kind == DiffLineKind::Separator {
        return vec![Span::styled(
            "────────────  ⋯  (unchanged lines elided — press [e] to expand full symbol)  ────────────",
            Style::default().fg(Color::Rgb(112, 122, 140)),
        )];
    }

    let base_bg = match line.kind {
        DiffLineKind::Added => Some(Color::Rgb(20, 48, 28)),
        DiffLineKind::Removed => Some(Color::Rgb(58, 22, 26)),
        DiffLineKind::Context | DiffLineKind::Separator => None,
    };
    let emph_bg = match line.kind {
        DiffLineKind::Added => Color::Rgb(38, 92, 52),
        DiffLineKind::Removed => Color::Rgb(115, 38, 44),
        DiffLineKind::Context | DiffLineKind::Separator => Color::Rgb(60, 60, 80),
    };

    let tokens = if is_rust {
        tokenize_rust_line(&line.text)
    } else {
        vec![(0..line.text.len(), Color::Rgb(215, 220, 230))]
    };

    if tokens.is_empty() {
        return vec![Span::styled(
            String::new(),
            bg_style(Color::Reset, base_bg),
        )];
    }

    let mut boundaries: Vec<usize> =
        Vec::with_capacity(tokens.len() * 2 + line.emphasized_spans.len() * 2);
    boundaries.push(0);
    boundaries.push(line.text.len());
    for (range, _) in &tokens {
        if line.text.is_char_boundary(range.start) && line.text.is_char_boundary(range.end) {
            boundaries.push(range.start);
            boundaries.push(range.end);
        }
    }
    for &(s, e) in &line.emphasized_spans {
        let s = s.min(line.text.len());
        let e = e.min(line.text.len());
        if line.text.is_char_boundary(s) && line.text.is_char_boundary(e) {
            boundaries.push(s);
            boundaries.push(e);
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut spans = Vec::new();
    for pair in boundaries.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start >= end || !line.text.is_char_boundary(start) || !line.text.is_char_boundary(end) {
            continue;
        }
        let fg = tokens
            .iter()
            .find(|(r, _)| r.start <= start && end <= r.end)
            .map(|(_, c)| *c)
            .unwrap_or(Color::Rgb(215, 220, 230));
        let emphasized = line
            .emphasized_spans
            .iter()
            .any(|&(es, ee)| start >= es && end <= ee);

        let mut style = if emphasized {
            Style::default()
                .fg(fg)
                .bg(emph_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            bg_style(fg, base_bg)
        };
        if line.kind == DiffLineKind::Removed && !emphasized {
            style = style.fg(dim_for_removed(fg));
        }

        spans.push(Span::styled(line.text[start..end].to_string(), style));
    }

    apply_horizontal_scroll(spans, h_scroll_chars)
}

pub fn highlight_plain_code_line(
    text: &str,
    is_rust: bool,
    is_focus: bool,
    h_scroll_chars: usize,
) -> Vec<Span<'static>> {
    let bg = if is_focus {
        Some(Color::Rgb(65, 58, 25))
    } else {
        None
    };
    let tokens = if is_rust {
        tokenize_rust_line(text)
    } else {
        vec![(0..text.len(), Color::Rgb(215, 220, 230))]
    };
    let spans: Vec<Span<'static>> = tokens
        .into_iter()
        .filter(|(r, _)| text.is_char_boundary(r.start) && text.is_char_boundary(r.end))
        .map(|(r, fg)| {
            let mut style = bg_style(fg, bg);
            if is_focus {
                style = style.add_modifier(Modifier::BOLD);
            }
            Span::styled(text[r].to_string(), style)
        })
        .collect();
    apply_horizontal_scroll(spans, h_scroll_chars)
}

pub fn apply_horizontal_scroll(spans: Vec<Span<'static>>, skip_chars: usize) -> Vec<Span<'static>> {
    if skip_chars == 0 {
        return spans;
    }
    let mut remaining = skip_chars;
    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        if remaining == 0 {
            out.push(span);
            continue;
        }
        let char_len = span.content.chars().count();
        if remaining >= char_len {
            remaining -= char_len;
            continue;
        }
        let sliced: String = span.content.chars().skip(remaining).collect();
        remaining = 0;
        out.push(Span::styled(sliced, span.style));
    }
    out
}

fn bg_style(fg: Color, bg: Option<Color>) -> Style {
    match bg {
        Some(c) => Style::default().fg(fg).bg(c),
        None => Style::default().fg(fg),
    }
}

fn dim_for_removed(fg: Color) -> Color {
    match fg {
        Color::Rgb(r, g, b) => Color::Rgb(
            r.saturating_add(15),
            g.saturating_sub(15),
            b.saturating_sub(15),
        ),
        other => other,
    }
}

/// Strictly UTF-8-safe lexical Rust syntax colorizer (handles Unicode in strings/chars,
/// raw strings `r#"..."#`, escaped chars `'\''`, comments, attributes, macros, keywords, types).
fn tokenize_rust_line(line: &str) -> Vec<(std::ops::Range<usize>, Color)> {
    const FG_DEFAULT: Color = Color::Rgb(216, 222, 233);
    const FG_KEYWORD: Color = Color::Rgb(198, 120, 221);
    const FG_TYPE: Color = Color::Rgb(229, 192, 123);
    const FG_STRING: Color = Color::Rgb(152, 195, 121);
    const FG_COMMENT: Color = Color::Rgb(112, 122, 140);
    const FG_NUMBER: Color = Color::Rgb(209, 154, 102);
    const FG_ATTR: Color = Color::Rgb(97, 175, 239);
    const FG_MACRO: Color = Color::Rgb(86, 182, 194);
    const FG_FN: Color = Color::Rgb(122, 182, 255);

    let trimmed = line.trim_start();
    if trimmed.starts_with("//") {
        return vec![(0..line.len(), FG_COMMENT)];
    }
    if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
        return vec![(0..line.len(), FG_ATTR)];
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < len {
        // Line comment
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            out.push((i..len, FG_COMMENT));
            break;
        }

        // Raw string literal: r"..." or r#"..."# (and br#"..."#)
        if (bytes[i] == b'r' || (bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'r'))
            && let Some(end) = scan_raw_string(line, i)
        {
            out.push((i..end, FG_STRING));
            i = end;
            continue;
        }

        // Regular string literal (advances strictly by UTF-8 char widths!)
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < len {
                let ch = next_char(line, i);
                if ch == '\\' {
                    i += ch.len_utf8();
                    if i < len {
                        let escaped = next_char(line, i);
                        i += escaped.len_utf8();
                    }
                    continue;
                }
                i += ch.len_utf8();
                if ch == '"' {
                    break;
                }
            }
            out.push((start..i, FG_STRING));
            continue;
        }

        // Char literal (handles `'a'`, `'é'`, `'\''`, `'\n'`) or lifetime (`'a`, `'static`)
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            if i < len {
                let first = next_char(line, i);
                if first == '\\' {
                    // Escaped char literal like `'\''` or `'\n'`
                    let mut j = i + first.len_utf8();
                    if j < len {
                        let esc = next_char(line, j);
                        j += esc.len_utf8();
                        while j < len && bytes[j] != b'\'' {
                            let c = next_char(line, j);
                            j += c.len_utf8();
                            if j - start > 10 {
                                break;
                            }
                        }
                        if j < len && bytes[j] == b'\'' {
                            i = j + 1;
                            out.push((start..i, FG_STRING));
                            continue;
                        }
                    }
                } else {
                    let after_first = i + first.len_utf8();
                    if after_first < len && bytes[after_first] == b'\'' {
                        i = after_first + 1;
                        out.push((start..i, FG_STRING));
                        continue;
                    }
                    // Lifetime `'a`, `'static`
                    if first.is_ascii_alphabetic() || first == '_' {
                        while i < len
                            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                        {
                            i += 1;
                        }
                        out.push((start..i, FG_NUMBER));
                        continue;
                    }
                }
            }
            out.push((start..i, FG_DEFAULT));
            continue;
        }

        // Number literal
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            out.push((start..i, FG_NUMBER));
            continue;
        }

        // Identifier / keyword / type / macro / fn call
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            if i < len && bytes[i] == b'!' {
                i += 1;
                out.push((start..i, FG_MACRO));
                continue;
            }
            let color = if is_rust_keyword(word) {
                FG_KEYWORD
            } else if word
                .chars()
                .next()
                .map(|c| c.is_ascii_uppercase())
                .unwrap_or(false)
                || is_rust_primitive(word)
            {
                FG_TYPE
            } else if i < len && bytes[i] == b'(' {
                FG_FN
            } else {
                FG_DEFAULT
            };
            out.push((start..i, color));
            continue;
        }

        // Advance safely by 1 full UTF-8 character
        let start = i;
        let ch = next_char(line, i);
        i += ch.len_utf8();
        out.push((start..i, FG_DEFAULT));
    }

    out
}

fn next_char(s: &str, byte_idx: usize) -> char {
    s[byte_idx..].chars().next().unwrap_or('\0')
}

fn scan_raw_string(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1; // past opening `"`
    while i < bytes.len() {
        let ch = next_char(line, i);
        i += ch.len_utf8();
        if ch == '"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + matched);
            }
        }
    }
    // Unclosed multi-line raw string: highlight to end of line safely
    Some(line.len())
}

fn is_rust_keyword(w: &str) -> bool {
    matches!(
        w,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
    )
}

fn is_rust_primitive(w: &str) -> bool {
    matches!(
        w,
        "bool"
            | "char"
            | "str"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "usize"
            | "f32"
            | "f64"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_unicode_escapes_raw_strings_and_escaped_chars_without_panicking() {
        let nasty_lines = [
            r##"let s = "hello \é world";"##,
            r##"let raw = r#"path\é\foo"#;"##,
            r##"let c = '\''; let u = 'é'; let q = '"';"##,
            r##"let tail = "\🔥";"##,
        ];
        for text in nasty_lines {
            let dl = DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(1),
                text: text.to_string(),
                emphasized_spans: vec![(0, text.len())],
            };
            let spans = highlight_diff_line(&dl, true, 0);
            let rejoined: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(rejoined, text);
            // Also verify horizontal scrolling doesn't panic on Unicode
            let _ = highlight_diff_line(&dl, true, 12);
        }
    }
}
