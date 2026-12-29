//! Splitting a multi-item Notebook code cell into individual logical inputs
//! (`#include`/macros, type/function definitions, statements, `%magic` lines,
//! and optional trailing bare expression) while tracking exact 1-based cell
//! line offsets for diagnostic remapping.

use crate::editor;
use crate::lex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChunkKind {
    Magic,
    C,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CellChunk {
    pub(crate) kind: ChunkKind,
    pub(crate) text: String,
    /// 1-based line number inside the original cell where `text` begins.
    pub(crate) start_line: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LexState {
    Normal,
    LineComment,
    BlockComment,
    String,
    Char,
}

/// Split a Notebook code cell into executable chunks in document order.
pub(crate) fn split_cell(source: &str) -> Vec<CellChunk> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut chunks = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    let mut chunk_start: Option<usize> = None;
    let mut chunk_start_line = 1usize;
    let mut state = LexState::Normal;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut preproc_if_depth = 0usize;
    let mut at_line_start = true;

    let flush = |chunks: &mut Vec<CellChunk>,
                 start: &mut Option<usize>,
                 start_line: usize,
                 end: usize,
                 kind: ChunkKind| {
        if let Some(s) = start.take() {
            let slice = &source[s..end];
            let trimmed = slice.trim();
            if !trimmed.is_empty() && (kind == ChunkKind::Magic || !lex::is_blank(trimmed)) {
                let leading_newlines = slice
                    .find(trimmed)
                    .map(|off| slice[..off].bytes().filter(|&b| b == b'\n').count())
                    .unwrap_or(0);
                chunks.push(CellChunk {
                    kind,
                    text: trimmed.to_string(),
                    start_line: start_line + leading_newlines,
                });
            }
        }
    };

    while i < len {
        let b = bytes[i];
        match state {
            LexState::LineComment => {
                if b == b'\n' {
                    state = LexState::Normal;
                    line += 1;
                    at_line_start = true;
                }
                i += 1;
                continue;
            }
            LexState::BlockComment => {
                if b == b'\n' {
                    line += 1;
                } else if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = LexState::Normal;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            LexState::String => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = LexState::Normal;
                } else if b == b'\n' {
                    line += 1;
                }
                i += 1;
                continue;
            }
            LexState::Char => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = LexState::Normal;
                } else if b == b'\n' {
                    line += 1;
                }
                i += 1;
                continue;
            }
            LexState::Normal => {}
        }

        // Skip leading whitespace before a chunk starts.
        if chunk_start.is_none() {
            if b == b'\n' {
                line += 1;
                at_line_start = true;
                i += 1;
                continue;
            }
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                state = LexState::LineComment;
                at_line_start = false;
                i += 2;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                state = LexState::BlockComment;
                at_line_start = false;
                i += 2;
                continue;
            }
            // Start of a new chunk.
            if at_line_start && paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                if b == b'%' && preproc_if_depth == 0 {
                    let start = i;
                    let start_l = line;
                    let (end, new_line) = consume_logical_line(source, i, line);
                    let text = source[start..end].trim().to_string();
                    if !text.is_empty() {
                        chunks.push(CellChunk {
                            kind: ChunkKind::Magic,
                            text,
                            start_line: start_l,
                        });
                    }
                    i = end;
                    line = new_line;
                    at_line_start = true;
                    continue;
                }
                if b == b'#' {
                    chunk_start = Some(i);
                    chunk_start_line = line;
                    let (end, new_line) = consume_logical_line(source, i, line);
                    let directive = directive_word(&source[i..end]);
                    update_preproc_depth(&mut preproc_if_depth, directive);
                    i = end;
                    line = new_line;
                    at_line_start = true;
                    if preproc_if_depth == 0 {
                        flush(
                            &mut chunks,
                            &mut chunk_start,
                            chunk_start_line,
                            i,
                            ChunkKind::C,
                        );
                    }
                    continue;
                }
            }
            chunk_start = Some(i);
            chunk_start_line = line;
        }

        // Inside an active chunk: handle nested preprocessor lines cleanly so
        // `#if ... #else ... #endif` stays one unit.
        if at_line_start && b == b'#' && paren_depth == 0 && bracket_depth == 0 && brace_depth == 0
        {
            let (end, new_line) = consume_logical_line(source, i, line);
            let directive = directive_word(&source[i..end]);
            update_preproc_depth(&mut preproc_if_depth, directive);
            i = end;
            line = new_line;
            at_line_start = true;
            if preproc_if_depth == 0 {
                flush(
                    &mut chunks,
                    &mut chunk_start,
                    chunk_start_line,
                    i,
                    ChunkKind::C,
                );
            }
            continue;
        }

        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            state = LexState::LineComment;
            at_line_start = false;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            state = LexState::BlockComment;
            at_line_start = false;
            i += 2;
            continue;
        }
        if b == b'"' {
            state = LexState::String;
            at_line_start = false;
            i += 1;
            continue;
        }
        if b == b'\'' {
            state = LexState::Char;
            at_line_start = false;
            i += 1;
            continue;
        }
        if b == b'\n' {
            line += 1;
            at_line_start = true;
            i += 1;
            continue;
        }
        if !b.is_ascii_whitespace() {
            at_line_start = false;
        }

        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                if paren_depth == 0
                    && bracket_depth == 0
                    && brace_depth == 0
                    && preproc_if_depth == 0
                    && let Some(start) = chunk_start
                {
                    let candidate = &source[start..=i];
                    let rest = &source[i + 1..];
                    let waits_for_else =
                        editor::can_accept_else(candidate) && next_token_is_else(rest);
                    if !waits_for_else
                        && !editor::is_structurally_incomplete(candidate)
                        && !brace_needs_semicolon(candidate)
                    {
                        flush(
                            &mut chunks,
                            &mut chunk_start,
                            chunk_start_line,
                            i + 1,
                            ChunkKind::C,
                        );
                    }
                }
            }
            b';' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && preproc_if_depth == 0 =>
            {
                if let Some(start) = chunk_start {
                    let candidate = &source[start..=i];
                    let rest = &source[i + 1..];
                    let waits_for_else =
                        editor::can_accept_else(candidate) && next_token_is_else(rest);
                    if !waits_for_else && !editor::is_structurally_incomplete(candidate) {
                        flush(
                            &mut chunks,
                            &mut chunk_start,
                            chunk_start_line,
                            i + 1,
                            ChunkKind::C,
                        );
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    flush(
        &mut chunks,
        &mut chunk_start,
        chunk_start_line,
        len,
        ChunkKind::C,
    );
    chunks
}

/// Consume a physical line (plus any backslash-newline continuations). Returns
/// `(end_byte_index, updated_line_number)`.
fn consume_logical_line(source: &str, mut i: usize, mut line: usize) -> (usize, usize) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    while i < len {
        let line_end = source[i..].find('\n').map_or(len, |off| i + off);
        let slice = &source[i..line_end];
        let trimmed = slice.trim_end_matches('\r');
        let continued = trimmed.ends_with('\\');
        if line_end < len {
            i = line_end + 1;
            line += 1;
        } else {
            i = len;
        }
        if !continued {
            break;
        }
    }
    (i, line)
}

fn directive_word(line: &str) -> &str {
    let after_hash = line
        .trim_start()
        .strip_prefix('#')
        .unwrap_or("")
        .trim_start();
    let end = after_hash
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(after_hash.len());
    &after_hash[..end]
}

fn update_preproc_depth(depth: &mut usize, directive: &str) {
    match directive {
        "if" | "ifdef" | "ifndef" => *depth += 1,
        "endif" => *depth = depth.saturating_sub(1),
        _ => {}
    }
}

/// Returns true when the next non-whitespace, non-comment token in `rest` is
/// the C keyword `else`.
fn next_token_is_else(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        return editor::starts_with_else(&rest[i..]);
    }
    false
}

/// Detect `{ ... }` blocks that belong to an initializer (`int a[] = {1, 2}`)
/// or compound literal (`(struct P){1, 2}`) and therefore still await `;`.
fn brace_needs_semicolon(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    // Find the opening `{` matching the final `}` in `candidate`.
    let mut depth = 0usize;
    let mut open_idx = None;
    let mut state = LexState::Normal;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match state {
            LexState::LineComment => {
                if b == b'\n' {
                    state = LexState::Normal;
                }
                i += 1;
                continue;
            }
            LexState::BlockComment => {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    state = LexState::Normal;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            LexState::String => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = LexState::Normal;
                }
                i += 1;
                continue;
            }
            LexState::Char => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = LexState::Normal;
                }
                i += 1;
                continue;
            }
            LexState::Normal => {}
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            state = LexState::LineComment;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            state = LexState::BlockComment;
            i += 2;
            continue;
        }
        if b == b'"' {
            state = LexState::String;
            i += 1;
            continue;
        }
        if b == b'\'' {
            state = LexState::Char;
            i += 1;
            continue;
        }
        if b == b'{' {
            if depth == 0 {
                open_idx = Some(i);
            }
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
        }
        i += 1;
    }

    let Some(open) = open_idx else {
        return false;
    };
    let prefix = candidate[..open].trim_end();
    if prefix.ends_with('=') {
        return true;
    }
    // `struct Foo { ... }` / `union ...` / `enum ...` / `typedef ... { ... }`
    // always require a trailing declarator or `;`.
    let first_word = prefix
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .find(|w| !w.is_empty());
    matches!(first_word, Some("struct" | "union" | "enum" | "typedef")) && !prefix.ends_with(')')
}

/// Shift `<input>:LINE` references in a chunk's compiler diagnostics so line
/// numbers match the Notebook cell's 1-based line numbers.
pub(crate) fn remap_chunk_diagnostics(diag: &str, start_line: usize) -> String {
    if start_line <= 1 {
        return diag.to_string();
    }
    let delta = start_line - 1;
    let mut out = String::with_capacity(diag.len());
    for line in diag.lines() {
        if let Some(rest) = line.strip_prefix("<input>:") {
            let digits_end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if digits_end > 0
                && let Ok(n) = rest[..digits_end].parse::<usize>()
            {
                out.push_str(&format!("<input>:{}{}", n + delta, &rest[digits_end..]));
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !diag.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_mixed_includes_functions_statements_magics_and_trailing_expr() {
        let cell = "\
#include <math.h>
#define K 10
struct P { int x; int y; };
int sum(struct P p) {
    return p.x + p.y;
}
struct P p = {3, 4};
%type p
sum(p) + K";
        let chunks = split_cell(cell);
        let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "#include <math.h>",
                "#define K 10",
                "struct P { int x; int y; };",
                "int sum(struct P p) {\n    return p.x + p.y;\n}",
                "struct P p = {3, 4};",
                "%type p",
                "sum(p) + K",
            ]
        );
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[3].start_line, 4);
        assert_eq!(chunks[5].kind, ChunkKind::Magic);
        assert_eq!(chunks[5].start_line, 8);
        assert_eq!(chunks[6].start_line, 9);
    }

    #[test]
    fn keeps_if_else_do_while_initializers_and_ifdef_groups_intact() {
        let cell = "\
int a[] = {1, 2, 3};
if (a[0] > 0) {
    a[0] = 9;
} else {
    a[0] = 0;
}
do {
    a[1]++;
} while (a[1] < 5);
#ifdef NEVER_DEFINED
int z = 1;
#else
int z = 2;
#endif
a[0] + z";
        let chunks = split_cell(cell);
        assert_eq!(chunks.len(), 5, "{chunks:#?}");
        assert_eq!(chunks[0].text, "int a[] = {1, 2, 3};");
        assert!(chunks[1].text.starts_with("if (a[0] > 0)"));
        assert!(chunks[1].text.contains("else"));
        assert!(chunks[2].text.starts_with("do {"));
        assert!(chunks[2].text.ends_with("while (a[1] < 5);"));
        assert!(chunks[3].text.starts_with("#ifdef NEVER_DEFINED"));
        assert!(chunks[3].text.ends_with("#endif"));
        assert_eq!(chunks[4].text, "a[0] + z");
    }

    #[test]
    fn remaps_chunk_diagnostic_line_numbers_into_cell_coordinates() {
        let diag = "<input>:2:5: error: use of undeclared identifier 'foo'\n    2 |     foo();\n";
        let mapped = remap_chunk_diagnostics(diag, 5);
        assert!(mapped.starts_with("<input>:6:5: error:"), "{mapped}");
    }
}
