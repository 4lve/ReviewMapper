use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use crate::model::{DiffLine, DiffLineKind};

/// Lightweight, fast Rust syntax highlighter for single code/diff lines
/// with word-level inline diff emphasis overlays.
pub fn highlight_diff_line(line: &DiffLine, is_rust: bool) -> Vec<Span<'static>> {
    let base_bg = match line.kind {
        DiffLineKind::Added => Some(Color::Rgb(20, 48, 28)),
        DiffLineKind::Removed => Some(Color::Rgb(58, 22, 26)),
        DiffLineKind::Context => None,
    };
    let emph_bg = match line.kind {
        DiffLineKind::Added => Color::Rgb(38, 92, 52),
        DiffLineKind::Removed => Color::Rgb(115, 38, 44),
        DiffLineKind::Context => Color::Rgb(60, 60, 80),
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

    // Split token spans against word-level emphasis boundaries
    let mut boundaries: Vec<usize> = Vec::with_capacity(tokens.len() * 2 + line.emphasized_spans.len() * 2);
    boundaries.push(0);
    boundaries.push(line.text.len());
    for (range, _) in &tokens {
        boundaries.push(range.start);
        boundaries.push(range.end);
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
            // Keep removed text readable with subtle warmth
            style = style.fg(dim_for_removed(fg));
        }

        spans.push(Span::styled(line.text[start..end].to_string(), style));
    }

    spans
}

pub fn highlight_plain_code_line(text: &str, is_rust: bool, is_focus: bool) -> Vec<Span<'static>> {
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
    tokens
        .into_iter()
        .map(|(r, fg)| {
            let mut style = bg_style(fg, bg);
            if is_focus {
                style = style.add_modifier(Modifier::BOLD);
            }
            Span::styled(text[r].to_string(), style)
        })
        .collect()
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

/// Fast lexical Rust syntax colorizer (keywords, types, strings, comments, attributes, macros, numbers).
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
        // String literal
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push((start..i, FG_STRING));
            continue;
        }
        // Lifetime or char literal
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            if i + 1 < len && bytes[i + 1] == b'\'' {
                i += 2;
                out.push((start..i, FG_STRING));
                continue;
            }
            if i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push((start..i, FG_NUMBER));
                continue;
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
            } else if word.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false)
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

        // Non-ASCII or punctuation chunk
        let start = i;
        let ch = line[i..].chars().next().unwrap();
        i += ch.len_utf8();
        out.push((start..i, FG_DEFAULT));
    }

    out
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
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
    )
}
