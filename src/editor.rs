//! The line editor: C syntax highlighting as you type, deciding when a
//! multi-line input is finished, and the IPython-style completion menu.
//!
//! The editor integration is reedline: the completion dropdown is its
//! `IdeMenu`, multi-line continuation is driven by the [`Validator`], and the
//! prompt aligns wrapped lines under the first line's code. The C-specific
//! completeness and completion logic below is plain, editor-agnostic code.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crossterm::event::{Event, KeyEvent};
use nu_ansi_term::{Color as NuColor, Style as NuStyle};
use reedline::{
    Completer, CompletionResult, EditCommand, EditMode, Editor, Emacs, Highlighter, KeyCode,
    KeyModifiers, Menu, MenuEvent, MenuPlacement, MenuSettings, Painter, Prompt, PromptEditMode,
    PromptHistorySearch, PromptHistorySearchStatus, ReedlineEvent, ReedlineRawEvent, Span,
    StyledText, Suggestion, ValidationResult, Validator,
};
use syntect::easy::HighlightLines;
use syntect::highlighting::{HighlightState, Theme, ThemeSet};
use syntect::parsing::{ParseState, SyntaxReference, SyntaxSet};

use crate::lex;
use crate::ui::Ui;

/// The magic commands, for completion.
const MAGICS: &[&str] = &[
    "%help", "%quit", "%exit", "%clear", "%reset", "%src", "%header", "%edit", "%type", "%bits",
    "%Bits", "%utf8", "%utf16", "%utf32", "%where", "%check", "%time", "%timeit", "%cc", "%std",
];

/// C keywords, common types and stdlib staples worth offering at a C prompt.
const C_WORDS: &[&str] = &[
    "auto",
    "bool",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "false",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
    "_Bool",
    "_Generic",
    "true",
    "size_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "intptr_t",
    "uintptr_t",
    "ptrdiff_t",
    "NULL",
    "printf",
    "scanf",
    "puts",
    "putchar",
    "getchar",
    "malloc",
    "calloc",
    "realloc",
    "free",
    "memcpy",
    "memmove",
    "memset",
    "memcmp",
    "memchr",
    "strlen",
    "strcmp",
    "strncmp",
    "strcpy",
    "strncpy",
    "strcat",
    "strncat",
    "strchr",
    "strrchr",
    "strstr",
    "strtok",
    "atoi",
    "atof",
    "strtol",
    "strtod",
    "abs",
    "qsort",
    "exit",
    "fopen",
    "fclose",
    "fread",
    "fwrite",
    "fprintf",
];

struct CSyntaxAssets {
    syntaxes: SyntaxSet,
    syntax: SyntaxReference,
    theme: Theme,
}

fn c_syntax_assets() -> &'static CSyntaxAssets {
    static ASSETS: OnceLock<CSyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        // Loaded once per process: syntect's default sets are expensive enough
        // that rebuilding them per keystroke or per `%src` would add visible lag.
        let syntaxes = SyntaxSet::load_defaults_newlines();
        let syntax = syntaxes
            .find_syntax_by_extension("c")
            .unwrap_or_else(|| syntaxes.find_syntax_plain_text())
            .clone();
        let theme = ThemeSet::load_defaults().themes["base16-ocean.dark"].clone();
        CSyntaxAssets {
            syntaxes,
            syntax,
            theme,
        }
    })
}

/// Highlight C source code with ANSI truecolor escapes for terminal output
/// (used by `%src` and `%headers` when color is enabled). Plain identifiers,
/// punctuation, and whitespace inherit the terminal's default foreground so
/// output stays legible on both dark and light terminal backgrounds.
pub(crate) fn highlight_c_ansi(code: &str) -> String {
    let assets = c_syntax_assets();
    let default_fg = assets.theme.settings.foreground;
    let mut h = HighlightLines::new(&assets.syntax, &assets.theme);
    let mut out = String::with_capacity(code.len() + code.len() / 2);

    for physical in code.split_inclusive('\n') {
        match h.highlight_line(physical, &assets.syntaxes) {
            Ok(ranges) => {
                for (syn, text) in ranges {
                    let (body, trail) = if let Some(stripped) = text.strip_suffix("\r\n") {
                        (stripped, "\r\n")
                    } else if let Some(stripped) = text.strip_suffix('\n') {
                        (stripped, "\n")
                    } else {
                        (text, "")
                    };
                    let is_bracket_or_punct = body
                        .chars()
                        .any(|ch| matches!(ch, '{' | '}' | '(' | ')' | '[' | ']' | ';' | ','));
                    let c = syn.foreground;
                    if body.is_empty()
                        || body.chars().all(char::is_whitespace)
                        || is_bracket_or_punct
                        || default_fg == Some(c)
                    {
                        out.push_str(text);
                    } else {
                        use std::fmt::Write as _;
                        let _ = write!(
                            out,
                            "\x1b[38;2;{};{};{}m{body}\x1b[0m{trail}",
                            c.r, c.g, c.b
                        );
                    }
                }
            }
            Err(_) => out.push_str(physical),
        }
    }
    out
}

/// Syntax highlighting for the edit buffer. Shares syntect's loaded sets so
/// they are not rebuilt on every keystroke.
pub struct CHighlighter {
    assets: &'static CSyntaxAssets,
    color: bool,
    /// Shared edit-buffer snapshot, updated on every repaint so that
    /// [`CEditMode`] can read both the text and cursor position.
    state: Arc<Mutex<EditState>>,
    cache: Mutex<HighlightCache>,
}

#[derive(Default)]
struct HighlightCache {
    lines: Vec<HighlightedLine>,
    #[cfg(test)]
    parse_count: usize,
}

struct HighlightedLine {
    text: String,
    styled: StyledText,
    state: (HighlightState, ParseState),
}

impl CHighlighter {
    pub fn new(color: bool, state: Arc<Mutex<EditState>>) -> Self {
        CHighlighter {
            assets: c_syntax_assets(),
            color,
            state,
            cache: Mutex::new(HighlightCache::default()),
        }
    }
}

/// The editor information exposed to [`CEditMode`] by the highlighter.
///
/// Reedline's `EditMode` receives only key events, not the current buffer or
/// cursor. The highlighter refreshes this snapshot on every repaint, and
/// [`CEditMode`] projects each emitted edit forward so rapid typing or batched
/// PTY reads see up-to-date buffer and cursor state before the next repaint.
#[derive(Default)]
pub struct EditState {
    buffer: String,
    cursor: usize,
    /// Byte offsets of `}` characters inserted by `{` auto-pairing that have
    /// not yet been consumed or deleted.
    auto_closers: Vec<usize>,
    /// Set when an unmodeled keybinding or Reedline event passed through
    /// before the next highlighter repaint, so custom handlers yield safely
    /// to `Emacs` until [`sync_from_highlighter`] restores ground truth.
    desynced: bool,
}

impl EditState {
    fn clamp_cursor(buffer: &str, pos: usize) -> usize {
        let mut clamped = pos.min(buffer.len());
        while clamped > 0 && !buffer.is_char_boundary(clamped) {
            clamped -= 1;
        }
        clamped
    }

    fn sync_from_highlighter(&mut self, line: &str, cursor: usize) {
        if self.buffer != line {
            self.buffer.clear();
            self.buffer.push_str(line);
            // An external buffer replacement (history recall, `%edit`, prompt
            // reset, completion accept, etc.) invalidates tracked auto-closers.
            self.auto_closers.clear();
        } else {
            self.auto_closers
                .retain(|&pos| line.as_bytes().get(pos) == Some(&b'}'));
        }
        self.cursor = Self::clamp_cursor(&self.buffer, cursor);
        self.desynced = false;
    }

    fn record_auto_closer(&mut self, pos: usize) {
        if self.buffer.as_bytes().get(pos) == Some(&b'}') && !self.auto_closers.contains(&pos) {
            self.auto_closers.push(pos);
            self.auto_closers.sort_unstable();
        }
    }

    fn is_auto_closer(&self, pos: usize) -> bool {
        self.auto_closers.contains(&pos) && self.buffer.as_bytes().get(pos) == Some(&b'}')
    }

    fn consume_auto_closer(&mut self, pos: usize) {
        self.auto_closers.retain(|&p| p != pos);
    }

    fn has_auto_closer_at_or_after(&self, pos: usize) -> bool {
        self.auto_closers
            .iter()
            .any(|&p| p >= pos && self.buffer.as_bytes().get(p) == Some(&b'}'))
    }

    fn insert_at_cursor(&mut self, text: &str) {
        let pos = Self::clamp_cursor(&self.buffer, self.cursor);
        self.buffer.insert_str(pos, text);
        let delta = text.len();
        for closer in &mut self.auto_closers {
            if *closer >= pos {
                *closer += delta;
            }
        }
        self.cursor = pos + delta;
    }

    fn delete_range(&mut self, start: usize, end: usize) {
        if start >= end || end > self.buffer.len() {
            return;
        }
        self.buffer.drain(start..end);
        let len = end - start;
        self.auto_closers.retain(|&p| p < start || p >= end);
        for closer in &mut self.auto_closers {
            if *closer >= end {
                *closer -= len;
            }
        }
        if self.cursor > end {
            self.cursor -= len;
        } else if self.cursor > start {
            self.cursor = start;
        }
    }

    fn prev_char_boundary(&self, pos: usize) -> usize {
        let pos = Self::clamp_cursor(&self.buffer, pos);
        self.buffer[..pos]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_char_boundary(&self, pos: usize) -> usize {
        let pos = Self::clamp_cursor(&self.buffer, pos);
        self.buffer[pos..]
            .chars()
            .next()
            .map_or(pos, |ch| pos + ch.len_utf8())
    }

    fn apply_edits(&mut self, edits: &[EditCommand]) {
        for cmd in edits {
            match cmd {
                EditCommand::InsertChar(ch) => {
                    let mut buf = [0u8; 4];
                    self.insert_at_cursor(ch.encode_utf8(&mut buf));
                }
                EditCommand::InsertString(text) => self.insert_at_cursor(text),
                EditCommand::InsertNewline => self.insert_at_cursor("\n"),
                EditCommand::Backspace => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    if pos > 0 {
                        let prev = self.prev_char_boundary(pos);
                        self.delete_range(prev, pos);
                    }
                }
                EditCommand::Delete => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    if pos < self.buffer.len() {
                        let next = self.next_char_boundary(pos);
                        self.delete_range(pos, next);
                    }
                }
                EditCommand::MoveLeft { .. } => {
                    self.cursor = self.prev_char_boundary(self.cursor);
                }
                EditCommand::MoveRight { .. } => {
                    self.cursor = self.next_char_boundary(self.cursor);
                }
                EditCommand::MoveToPosition { position, .. } => {
                    self.cursor = Self::clamp_cursor(&self.buffer, *position);
                }
                EditCommand::MoveToStart { .. } => self.cursor = 0,
                EditCommand::MoveToEnd { .. } => self.cursor = self.buffer.len(),
                EditCommand::MoveToLineStart { .. } => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    self.cursor = self.buffer[..pos].rfind('\n').map_or(0, |i| i + 1);
                }
                EditCommand::MoveToLineEnd { .. } => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    self.cursor = self.buffer[pos..]
                        .find('\n')
                        .map_or(self.buffer.len(), |i| pos + i);
                }
                EditCommand::Clear => {
                    self.buffer.clear();
                    self.cursor = 0;
                    self.auto_closers.clear();
                }
                EditCommand::CutFromStart => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    self.delete_range(0, pos);
                }
                EditCommand::CutToEnd => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    self.delete_range(pos, self.buffer.len());
                }
                EditCommand::CutFromLineStart => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    let start = self.buffer[..pos].rfind('\n').map_or(0, |i| i + 1);
                    self.delete_range(start, pos);
                }
                EditCommand::ClearToLineEnd | EditCommand::CutToLineEnd => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    let end = self.buffer[pos..]
                        .find('\n')
                        .map_or(self.buffer.len(), |i| pos + i);
                    self.delete_range(pos, end);
                }
                EditCommand::KillLine => {
                    let pos = Self::clamp_cursor(&self.buffer, self.cursor);
                    let end = self.buffer[pos..]
                        .find('\n')
                        .map_or(self.buffer.len(), |i| pos + i);
                    if pos == end {
                        if pos < self.buffer.len() {
                            let next = self.next_char_boundary(pos);
                            self.delete_range(pos, next);
                        }
                    } else {
                        self.delete_range(pos, end);
                    }
                }
                _ => {
                    self.desynced = true;
                }
            }
        }
    }
}

/// Tab completion against magics, C vocabulary and session identifiers. The
/// vocabulary is shared with the REPL loop, which refreshes it after each input.
pub struct CCompleter {
    idents: Arc<Mutex<Vec<String>>>,
}

impl CCompleter {
    pub fn new(idents: Arc<Mutex<Vec<String>>>) -> Self {
        CCompleter { idents }
    }
}

/// Decides, through [`is_incomplete`], whether Enter submits the buffer or
/// opens a continuation line.
pub struct CValidator;

/// The `In [n]:` prompt. reedline colors it, and for continuation lines
/// substitutes the multiline indicator — spaces as wide as the prompt so that
/// wrapped code aligns under the first line's code.
pub struct CPrompt {
    pub n: usize,
}

/// What Tab should offer at `pos`: `(replace_from, candidates)`.
///
/// A word starting the line with `%` completes against the magic commands;
/// an identifier completes against C keywords, stdlib staples and every name
/// the session has mentioned.
pub(crate) fn completion_candidates(
    line: &str,
    pos: usize,
    idents: &[String],
) -> (usize, Vec<String>) {
    let b = line.as_bytes();
    let mut start = pos;
    while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
        start -= 1;
    }
    // `%word` is a magic only at the start of the line; elsewhere `%` is the
    // modulo operator and no part of the word.
    if start > 0 && b[start - 1] == b'%' && line[..start - 1].trim_start().is_empty() {
        let word = &line[start - 1..pos];
        let m = MAGICS
            .iter()
            .filter(|c| c.starts_with(word))
            .map(|s| s.to_string())
            .collect();
        return (start - 1, m);
    }
    let word = &line[start..pos];
    if word.is_empty() || word.as_bytes()[0].is_ascii_digit() {
        return (pos, Vec::new());
    }
    // Only names in code position are worth completing. Characters inside a
    // string or char literal, or a comment, are text — `str` typed in "..."
    // is not the start of `strcat`. `lex::scan` marks each byte code-or-not.
    if !lex::scan(line).code.get(start).copied().unwrap_or(true) {
        return (pos, Vec::new());
    }
    let mut out: Vec<String> = C_WORDS
        .iter()
        .filter(|k| k.starts_with(word))
        .map(|s| s.to_string())
        .chain(idents.iter().filter(|k| k.starts_with(word)).cloned())
        .collect();
    out.sort();
    out.dedup();
    (start, out)
}

impl Highlighter for CHighlighter {
    fn highlight(&self, line: &str, cursor: usize) -> StyledText {
        // Snapshot the buffer for CEditMode; highlight is called after every
        // repaint, reconciling any edits not modeled by CEditMode.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sync_from_highlighter(line, cursor);
        drop(state);

        let mut styled = StyledText::new();
        // Without color, or for a magic line (which is not C), emit one flat
        // segment carrying the whole buffer, newlines included, so reedline
        // can still weave the multiline indicator between continuation lines.
        if !self.color {
            styled.push((NuStyle::new(), line.to_string()));
            return styled;
        }
        if line.trim_start().starts_with('%') {
            styled.push((NuStyle::new().fg(NuColor::Cyan), line.to_string()));
            return styled;
        }
        // Preserve lexical state across physical lines. Reparse only from
        // the first changed line; cursor movement reuses the whole cache.
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        let lines = line.split_inclusive('\n').collect::<Vec<_>>();
        let unchanged = cache
            .lines
            .iter()
            .zip(&lines)
            .take_while(|(cached, text)| cached.text == **text)
            .count();
        cache.lines.truncate(unchanged);
        for physical in lines.into_iter().skip(unchanged) {
            let mut h = match cache.lines.last() {
                Some(previous) => HighlightLines::from_state(
                    &self.assets.theme,
                    previous.state.0.clone(),
                    previous.state.1.clone(),
                ),
                None => HighlightLines::new(&self.assets.syntax, &self.assets.theme),
            };
            let mut rendered = StyledText::new();
            match h.highlight_line(physical, &self.assets.syntaxes) {
                Ok(ranges) => {
                    for (syn, text) in ranges {
                        let c = syn.foreground;
                        let r = c.r;
                        let g = c.g;
                        let b = c.b;
                        let is_bracket_or_punct = text
                            .chars()
                            .any(|ch| matches!(ch, '{' | '}' | '(' | ')' | '[' | ']' | ';' | ','));
                        let brightness =
                            (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;

                        let style = if is_bracket_or_punct || brightness < 150 {
                            NuStyle::new().fg(NuColor::Rgb(220, 224, 230))
                        } else {
                            NuStyle::new().fg(NuColor::Rgb(r, g, b))
                        };
                        rendered.push((style, text.to_string()));
                    }
                }
                Err(_) => rendered.push((NuStyle::new(), physical.to_string())),
            }
            cache.lines.push(HighlightedLine {
                text: physical.to_string(),
                styled: rendered,
                state: h.state(),
            });
            #[cfg(test)]
            {
                cache.parse_count += 1;
            }
        }
        for cached in &cache.lines {
            styled.buffer.extend(cached.styled.buffer.iter().cloned());
        }
        styled
    }
}

/// Is this input grammatically forced to continue? Unlike `is_incomplete`,
/// this has no interactive blank-line policy and is suitable for batch input.
pub fn is_structurally_incomplete(input: &str) -> bool {
    let t = input.trim();
    if t.is_empty() || t.starts_with('%') {
        return false;
    }
    let sc = lex::scan(input);
    // Conditional-preprocessor groups are complete at their matching #endif;
    // braces in an inactive branch must not drive the C bracket heuristic.
    if t.starts_with('#') {
        return sc.unterminated
            || input.trim_end().ends_with('\\')
            || preprocessor_depth(input) > 0;
    }
    sc.depth > 0
        || sc.unterminated
        || input.trim_end().ends_with('\\')
        || lex::awaits_body(input)
        || control_header_awaits_body(input)
        || do_awaits_while(input)
        || tag_definition_awaits_semicolon(input)
}

/// Is this interactive input still waiting for more lines?
///
/// C cannot tell whether a complete `if` will be followed by `else`. A
/// completed leading `if` therefore needs a blank continuation line to confirm
/// submission. Functions and control blocks submit as soon as their required
/// syntax closes; a braced struct/union/enum definition remains structurally
/// incomplete until its mandatory declaration semicolon.
///
/// Single source of truth, shared by the validator and Enter handler.
pub fn is_incomplete(input: &str) -> bool {
    if is_structurally_incomplete(input) {
        return true;
    }
    needs_blank_confirmation(input) && !ends_in_blank_line(input)
}

/// A complete batch input beginning with `if` is held for one-line lookahead,
/// because an `else` on the next physical line belongs to the same C statement.
pub fn can_accept_else(input: &str) -> bool {
    !input.trim_start().starts_with('#')
        && !is_structurally_incomplete(input)
        && first_code_word(input).as_deref() == Some("if")
}

pub fn starts_with_else(input: &str) -> bool {
    !input.trim_start().starts_with('#') && first_code_word(input).as_deref() == Some("else")
}

fn needs_blank_confirmation(input: &str) -> bool {
    !input.trim_start().starts_with('#') && first_code_word(input).as_deref() == Some("if")
}

fn ends_in_blank_line(input: &str) -> bool {
    input
        .rfind('\n')
        .is_some_and(|i| input[i + 1..].trim().is_empty())
}

fn preprocessor_depth(input: &str) -> i32 {
    let mut depth = 0i32;
    for line in input.lines() {
        let Some(directive) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let word = directive
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        match word {
            "if" | "ifdef" | "ifndef" => depth += 1,
            "endif" => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn first_code_word(input: &str) -> Option<String> {
    lex::identifiers(input).into_iter().next()
}

/// `if (x)` / `for (...)` / `while (...)` / `switch (...)` need a body even
/// though their parentheses are balanced. Without this check missing-semicolon
/// repair can silently turn `if (x)` into the empty statement `if (x);`.
fn control_header_awaits_body(input: &str) -> bool {
    let sc = lex::scan(input);
    let b = input.as_bytes();

    // Find the last control keyword in code position
    let mut last_ctrl_end = None;
    let mut i = 0;
    while i < b.len() {
        if !sc.code[i] {
            i += 1;
            continue;
        }
        if b[i] == b'_' || b[i].is_ascii_alphabetic() {
            let start = i;
            while i < b.len() && sc.code[i] && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            let word = &input[start..i];
            if matches!(word, "if" | "for" | "while" | "switch") {
                last_ctrl_end = Some(i);
            }
            continue;
        }
        i += 1;
    }

    let Some(ctrl_end) = last_ctrl_end else {
        return false;
    };

    // Find the first '(' at or after the last control keyword
    let Some(open) = (ctrl_end..b.len()).find(|&idx| sc.code[idx] && b[idx] == b'(') else {
        return true;
    };

    let mut depth = 0i32;
    let mut close = None;
    for (idx, &byte) in b.iter().enumerate().skip(open) {
        if !sc.code[idx] {
            continue;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else { return true };
    !(close + 1..b.len()).any(|idx| sc.code[idx] && !b[idx].is_ascii_whitespace())
}

/// A `do` statement is not complete at its closing body brace; its trailing
/// `while (condition);` is mandatory.
fn do_awaits_while(input: &str) -> bool {
    if first_code_word(input).as_deref() != Some("do") {
        return false;
    }
    let sc = lex::scan(input);
    let b = input.as_bytes();
    let mut depth = 0i32;
    let mut saw_while = false;
    let mut i = 0;
    while i < b.len() {
        if !sc.code[i] {
            i += 1;
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ if depth == 0 && (b[i] == b'_' || b[i].is_ascii_alphabetic()) => {
                let start = i;
                while i < b.len() && sc.code[i] && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                if start > 0 && &input[start..i] == "while" {
                    saw_while = true;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let ends_with_semicolon = (0..b.len())
        .rev()
        .find(|&i| sc.code[i] && !b[i].is_ascii_whitespace())
        .is_some_and(|i| b[i] == b';');
    !saw_while || !ends_with_semicolon
}

/// A braced tag specifier is still a declaration and therefore cannot finish
/// at its `}`. Keep the editor open for `;` (or a declarator followed by `;`).
/// Restrict this to declaration-shaped prefixes so compound literals such as
/// `(struct P){1, 2}` remain complete expressions, and a function returning a
/// previously declared struct still submits at its body brace.
fn tag_definition_awaits_semicolon(input: &str) -> bool {
    const TAGS: &[&str] = &["struct", "union", "enum"];

    let sc = lex::scan(input);
    if sc.depth != 0 || sc.unterminated {
        return false;
    }
    let b = input.as_bytes();
    let Some(first) = next_code_nonspace(b, &sc.code, 0) else {
        return false;
    };
    let Some((first_word, first_end)) = code_identifier(input, &sc.code, first) else {
        return false;
    };
    let Some(last) = (0..b.len())
        .rev()
        .find(|&i| sc.code[i] && !b[i].is_ascii_whitespace())
    else {
        return false;
    };
    if b[last] == b';' {
        return false;
    }

    if TAGS.contains(&first_word) {
        return tag_word_is_followed_by_brace(input, &sc.code, first_end);
    }
    if first_word != "typedef" {
        return false;
    }

    // Qualifiers may occur between `typedef` and the tag keyword. Search code
    // identifiers only; comments and string contents are invisible.
    let mut i = first_end;
    while let Some(next) = next_code_nonspace(b, &sc.code, i) {
        let Some((word, end)) = code_identifier(input, &sc.code, next) else {
            i = next + 1;
            continue;
        };
        if TAGS.contains(&word) && tag_word_is_followed_by_brace(input, &sc.code, end) {
            return true;
        }
        i = end;
    }
    false
}

fn tag_word_is_followed_by_brace(input: &str, code: &[bool], word_end: usize) -> bool {
    let b = input.as_bytes();
    let Some(mut next) = next_code_nonspace(b, code, word_end) else {
        return false;
    };
    // The tag name is optional (`typedef struct { ... } Name;`).
    if let Some((_, end)) = code_identifier(input, code, next) {
        let Some(after_name) = next_code_nonspace(b, code, end) else {
            return false;
        };
        next = after_name;
    }
    b.get(next) == Some(&b'{')
}

fn next_code_nonspace(bytes: &[u8], code: &[bool], mut from: usize) -> Option<usize> {
    while from < bytes.len() && (!code[from] || bytes[from].is_ascii_whitespace()) {
        from += 1;
    }
    (from < bytes.len()).then_some(from)
}

fn code_identifier<'a>(input: &'a str, code: &[bool], start: usize) -> Option<(&'a str, usize)> {
    let b = input.as_bytes();
    if !code.get(start).copied().unwrap_or(false)
        || !(b[start] == b'_' || b[start].is_ascii_alphabetic())
    {
        return None;
    }
    let mut end = start + 1;
    while end < b.len() && code[end] && (b[end] == b'_' || b[end].is_ascii_alphanumeric()) {
        end += 1;
    }
    Some((&input[start..end], end))
}

impl Validator for CValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        if is_incomplete(line) {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

/// Checks whether a single line is an unbraced control header (e.g. `if (...)`,
/// `else if (...)`, `else`, `for (...)`, `while (...)`, `do`) or function signature
/// that awaits a body without using `{`.
fn is_dangling_header(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.starts_with('%') || t.starts_with('#') {
        return false;
    }

    let sc = lex::scan(line);
    let bytes = line.as_bytes();
    let last_code_idx = (0..bytes.len())
        .rev()
        .find(|&i| sc.code[i] && !bytes[i].is_ascii_whitespace());

    let Some(last_idx) = last_code_idx else {
        return false;
    };

    let last_char = bytes[last_idx];
    if last_char == b';' || last_char == b'{' || last_char == b'}' {
        return false;
    }

    if lex::awaits_body(line) {
        return true;
    }

    if control_header_awaits_body(line) {
        return true;
    }

    let words = lex::identifiers(line);
    if let Some(last_word) = words.last()
        && (last_word == "else" || last_word == "do")
    {
        return true;
    }

    false
}

/// Replaces comment/literal bytes with spaces using a code mask obtained from
/// scanning the complete buffer. This lets the line-oriented header heuristic
/// retain lexical state across physical lines.
fn code_only_line(line: &str, code: &[bool]) -> String {
    let mut bytes = line.as_bytes().to_vec();
    for (byte, &is_code) in bytes.iter_mut().zip(code) {
        if !is_code && !byte.is_ascii_whitespace() {
            *byte = b' ';
        }
    }
    String::from_utf8(bytes).expect("masking bytes with ASCII spaces preserves UTF-8")
}

/// Returns true for key modifiers that produce ordinary typed punctuation/text
/// in terminals (matching Reedline's Emacs handler: plain, Shift on Windows and
/// CSI-u/Kitty terminals, and AltGr combinations on international layouts).
fn is_plain_text_modifier(modifiers: KeyModifiers) -> bool {
    modifiers == KeyModifiers::NONE
        || modifiers == KeyModifiers::SHIFT
        || modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT)
        || modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
}

/// True when the position immediately after `prefix` is ordinary C code rather
/// than inside an active comment, string literal, or character literal.
fn is_code_position(prefix: &str) -> bool {
    let mut probe = String::with_capacity(prefix.len() + 1);
    probe.push_str(prefix);
    probe.push('_');
    lex::scan(&probe).code.last().copied().unwrap_or(true)
}

/// Returns the leading horizontal whitespace (`' '` / `'\t'`) of the physical
/// line containing `byte_offset`.
fn line_leading_whitespace(text: &str, byte_offset: usize) -> &str {
    let pos = EditState::clamp_cursor(text, byte_offset);
    let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let rest = &text[line_start..];
    let ws_len = rest
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &rest[..ws_len]
}

/// Finds the byte offset of the innermost unclosed `{` in `prefix` (in code
/// position, ignoring comments and string/char literals).
fn matching_open_brace_offset(prefix: &str) -> Option<usize> {
    let scan = lex::scan(prefix);
    let mut stack = Vec::new();
    for (i, &b) in prefix.as_bytes().iter().enumerate() {
        if !scan.code[i] {
            continue;
        }
        match b {
            b'{' => stack.push(i),
            b'}' => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.pop()
}

/// True when the `{` at `open_brace_offset` is the body opener of a `switch (...)`
/// statement.
fn is_switch_brace(source: &str, open_brace_offset: usize) -> bool {
    let scan = lex::scan(source);
    is_switch_brace_with_code(source, &scan.code, open_brace_offset)
}

fn is_switch_brace_with_code(source: &str, code: &[bool], open_brace_offset: usize) -> bool {
    let bytes = source.as_bytes();
    let Some(close_paren) = (0..open_brace_offset)
        .rev()
        .find(|&i| code[i] && !bytes[i].is_ascii_whitespace())
    else {
        return false;
    };
    if bytes[close_paren] != b')' {
        return false;
    }

    let mut depth = 0i32;
    let mut open_paren = None;
    for i in (0..=close_paren).rev() {
        if !code[i] {
            continue;
        }
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    open_paren = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(open_paren) = open_paren else {
        return false;
    };
    let Some(word_end) = (0..open_paren)
        .rev()
        .find(|&i| code[i] && !bytes[i].is_ascii_whitespace())
    else {
        return false;
    };
    if !(bytes[word_end] == b'_' || bytes[word_end].is_ascii_alphanumeric()) {
        return false;
    }
    let mut word_start = word_end;
    while word_start > 0
        && code[word_start - 1]
        && (bytes[word_start - 1] == b'_' || bytes[word_start - 1].is_ascii_alphanumeric())
    {
        word_start -= 1;
    }
    &source[word_start..=word_end] == "switch"
}

/// Finds the byte index of the label-terminating `:` in a masked `case ...:`
/// or `default:` line, skipping any ternary `? ... :` colons.
fn switch_label_colon_index(code_line: &str) -> Option<usize> {
    let mut question_depth = 0usize;
    for (i, b) in code_line.bytes().enumerate() {
        match b {
            b'?' => question_depth += 1,
            b':' => {
                if question_depth == 0 {
                    return Some(i);
                }
                question_depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// True when `code_line` (comments/literals already space-masked) starts with a
/// completed `case ...:` or `default:` switch label.
fn is_switch_label_line(code_line: &str) -> bool {
    let t = code_line.trim();
    if let Some(rest) = t.strip_prefix("default") {
        let rest = rest.trim_start();
        return rest.starts_with(':');
    }
    if let Some(rest) = t.strip_prefix("case") {
        let first = rest.as_bytes().first().copied();
        if first.is_some_and(|b| b == b'_' || b.is_ascii_alphanumeric()) {
            return false;
        }
        let rest = rest.trim_start();
        return !rest.is_empty() && switch_label_colon_index(rest).is_some();
    }
    false
}

/// True when `code_line` is a `case ...:` or `default:` label whose body opens
/// directly with `{` on the same line (e.g. `case 2: {`).
fn is_braced_switch_label(code_line: &str) -> bool {
    if !is_switch_label_line(code_line) {
        return false;
    }
    let Some(colon) = switch_label_colon_index(code_line) else {
        return false;
    };
    code_line[colon + 1..].trim_start().starts_with('{')
}

/// Parses a line prefix typed immediately before `:` as a `case <expr>` or
/// `default` label, returning `(leading_ws, label_text)` when valid.
fn switch_case_label_prefix(current_prefix: &str) -> Option<(&str, &str)> {
    let ws_len = current_prefix
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let leading_ws = &current_prefix[..ws_len];
    let after_ws = &current_prefix[ws_len..];
    let trimmed = after_ws.trim_end();
    if trimmed == "default" {
        return Some((leading_ws, after_ws));
    }
    let rest = trimmed.strip_prefix("case")?;
    let first = rest.as_bytes().first().copied()?;
    if first == b'_' || first.is_ascii_alphanumeric() {
        return None;
    }
    if rest.trim().is_empty() {
        return None;
    }
    // Reject lines that already ended an earlier statement/label or have an
    // unmatched `?` from a ternary expression inside `case cond ? a : b:`.
    let scan = lex::scan(after_ws);
    let mut question_depth = 0usize;
    for (i, &b) in after_ws.as_bytes().iter().enumerate() {
        if !scan.code[i] {
            continue;
        }
        match b {
            b';' => return None,
            b'?' => question_depth += 1,
            b':' => {
                if question_depth == 0 {
                    return None;
                }
                question_depth -= 1;
            }
            _ => {}
        }
    }
    (question_depth == 0).then_some((leading_ws, after_ws))
}

/// If the last non-blank line in `prefix` is an unbraced control or function
/// header awaiting its body, returns that line's leading whitespace so an
/// Allman-style `{` on the next line can align with it.
fn dangling_header_indent(prefix: &str) -> Option<&str> {
    let scan = lex::scan(prefix);
    let mut offset = 0usize;
    let mut last_nonblank = None;
    for segment in prefix.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let line_code = &scan.code[offset..offset + line.len()];
        let code_line = code_only_line(line, line_code);
        if !code_line.trim().is_empty() {
            last_nonblank = Some((offset, code_line));
        }
        offset += segment.len();
    }
    let (line_offset, code_line) = last_nonblank?;
    is_dangling_header(&code_line).then(|| line_leading_whitespace(prefix, line_offset))
}

/// If `current_prefix` is `<leading_ws>else`, returns `leading_ws`.
fn is_bare_else_prefix(current_prefix: &str) -> Option<&str> {
    let ws_len = current_prefix
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    (&current_prefix[ws_len..] == "else").then_some(&current_prefix[..ws_len])
}

/// Finds the leading whitespace of the matching `if` (or `else if`) at the
/// current brace depth that an `else` after `prefix` attaches to.
fn matching_if_indent(prefix: &str) -> Option<&str> {
    let scan = lex::scan(prefix);
    let bytes = prefix.as_bytes();
    let block_start = matching_open_brace_offset(prefix).map_or(0, |p| p + 1);

    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut pending_ifs = Vec::<usize>::new();
    let mut expect_body = 0usize;

    let mut i = block_start;
    while i < bytes.len() {
        if !scan.code[i] || bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match bytes[i] {
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth -= 1;
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    if expect_body > 0 {
                        expect_body = 0;
                    } else {
                        pending_ifs.clear();
                    }
                }
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = (paren_depth - 1).max(0);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = (bracket_depth - 1).max(0);
                i += 1;
            }
            b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                expect_body = 0;
                i += 1;
            }
            b if brace_depth == 0
                && paren_depth == 0
                && bracket_depth == 0
                && (b == b'_' || b.is_ascii_alphabetic()) =>
            {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && scan.code[i]
                    && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric())
                {
                    i += 1;
                }
                match &prefix[start..i] {
                    "if" => {
                        if expect_body == 0 {
                            pending_ifs.clear();
                        }
                        pending_ifs.push(start);
                        expect_body += 1;
                    }
                    "else" => {
                        pending_ifs.pop();
                        expect_body = expect_body.max(1);
                    }
                    _ => {
                        if expect_body == 0 {
                            pending_ifs.clear();
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }

    pending_ifs
        .pop()
        .map(|offset| line_leading_whitespace(prefix, offset))
}

/// Emits edit commands that replace the leading horizontal whitespace on the
/// line starting at `line_start` while preserving the rest of the line (even
/// with multi-byte UTF-8) and restoring the cursor to the end of `trimmed_len`.
fn reindent_line_edits(
    line_start: usize,
    old_ws: &str,
    target_indent: &str,
    trimmed_len: usize,
) -> Vec<EditCommand> {
    let mut edits = Vec::new();
    edits.push(EditCommand::MoveToPosition {
        position: line_start,
        select: false,
    });
    edits.extend(std::iter::repeat_n(
        EditCommand::Delete,
        old_ws.chars().count(),
    ));
    if !target_indent.is_empty() {
        edits.push(EditCommand::InsertString(target_indent.to_string()));
    }
    edits.push(EditCommand::MoveToPosition {
        position: line_start + target_indent.len() + trimmed_len,
        select: false,
    });
    edits
}

/// Returns `true` when `closer_pos` is a tracked auto-inserted `}` that
/// matches the innermost unclosed `{` in `state.buffer[..cursor]` and all `{}`
/// braces in `state.buffer` are currently balanced.
fn matches_auto_closer(state: &EditState, cursor: usize, closer_pos: usize) -> bool {
    if !state.is_auto_closer(closer_pos) {
        return false;
    }
    let Some(expected_open) = matching_open_brace_offset(&state.buffer[..cursor]) else {
        return false;
    };
    let scan = lex::scan(&state.buffer);
    let mut stack = Vec::new();
    let mut matched_open = None;
    for (i, &b) in state.buffer.as_bytes().iter().enumerate() {
        if !scan.code[i] {
            continue;
        }
        match b {
            b'{' => stack.push(i),
            b'}' => {
                let Some(open) = stack.pop() else {
                    return false;
                };
                if i == closer_pos {
                    matched_open = Some(open);
                }
            }
            _ => {}
        }
    }
    stack.is_empty() && matched_open == Some(expected_open)
}

/// Checks if the suffix right after `cursor` consists of optional horizontal
/// whitespace, a single newline, optional horizontal whitespace, and a tracked
/// auto-closed `}` that closes the current innermost `{`. Returns
/// `(rest_of_line_chars, closer_indent_chars, closer_pos)`.
fn next_line_auto_closer(state: &EditState, cursor: usize) -> Option<(usize, usize, usize)> {
    let after = &state.buffer[cursor..];
    let rest_ws_bytes = after
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    if after.as_bytes().get(rest_ws_bytes) != Some(&b'\n') {
        return None;
    }
    let next_line_start = rest_ws_bytes + 1;
    let closer_ws_bytes = after[next_line_start..]
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let closer_pos = cursor + next_line_start + closer_ws_bytes;
    matches_auto_closer(state, cursor, closer_pos).then_some((
        rest_ws_bytes,
        closer_ws_bytes,
        closer_pos,
    ))
}

struct IndentAnalysis {
    #[cfg(test)]
    level: usize,
    indent: String,
}

fn analyze_indent(input: &str) -> IndentAnalysis {
    #[derive(Clone, Copy)]
    struct BraceFrame<'a> {
        open_indent: &'a str,
        is_switch: bool,
        case_active: bool,
        in_parens: bool,
        base_dangling: usize,
    }

    // `split_inclusive` yields no segment for an empty buffer.
    if input.is_empty() {
        return IndentAnalysis {
            #[cfg(test)]
            level: 0,
            indent: String::new(),
        };
    }

    let scan = lex::scan(input);
    let mut brace_frames = Vec::<BraceFrame<'_>>::new();
    let mut dangling_depth = 0usize;
    let mut paren_depth = 0usize;
    // `(brace depth, dangling floor)`: an outer unbraced statement remains
    // active while the inner braced statement serving as its body is open.
    let mut protected_dangling = Vec::<(usize, usize)>::new();
    let starts_with_do = first_code_word(input).as_deref() == Some("do");
    let mut offset = 0usize;

    for segment in input.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let line_code = &scan.code[offset..offset + line.len()];
        let code_line = code_only_line(line, line_code);
        let bytes = line.as_bytes();
        let line_ws = line_leading_whitespace(input, offset);

        let mut last_code_char = None;
        let mut code_nonspace_count = 0usize;
        let mut has_brace = false;

        for (i, &b) in bytes.iter().enumerate() {
            if line_code[i] {
                if !b.is_ascii_whitespace() {
                    last_code_char = Some(b);
                    code_nonspace_count += 1;
                }
                if b == b'{' || b == b'}' {
                    has_brace = true;
                }
            }
        }

        let bare_open_brace = code_nonspace_count == 1 && last_code_char == Some(b'{');
        let line_is_switch_label = is_switch_label_line(&code_line);
        let line_is_braced_switch_label = has_brace && is_braced_switch_label(&code_line);
        let mut net_braces = 0i32;

        for (i, &b) in bytes.iter().enumerate() {
            if !line_code[i] {
                continue;
            }
            match b {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'{' => {
                    net_braces += 1;
                    let in_parens = paren_depth > 0;
                    if !in_parens {
                        if line_is_braced_switch_label
                            && let Some(frame) = brace_frames.last_mut()
                            && frame.is_switch
                        {
                            // A braced `case 2: {` ends any previous unbraced
                            // `case 1:` indent on the enclosing switch frame.
                            frame.case_active = false;
                        }
                        let floor = protected_dangling.last().map_or(0, |&(_, floor)| floor);
                        if bare_open_brace && dangling_depth > floor {
                            // In `if (x)\n{`, the brace replaces the pending
                            // unbraced indentation level.
                            dangling_depth -= 1;
                        }
                        brace_frames.push(BraceFrame {
                            open_indent: line_ws,
                            is_switch: is_switch_brace_with_code(input, &scan.code, offset + i),
                            case_active: false,
                            in_parens: false,
                            base_dangling: dangling_depth,
                        });
                        if dangling_depth > floor {
                            // Retain any still-active outer unbraced control
                            // level (including `if (x)\n  if (y)\n  {`) until
                            // this compound statement closes.
                            protected_dangling.push((brace_frames.len(), dangling_depth));
                        }
                    } else {
                        brace_frames.push(BraceFrame {
                            open_indent: line_ws,
                            is_switch: false,
                            case_active: false,
                            in_parens: true,
                            base_dangling: dangling_depth,
                        });
                    }
                }
                b'}' => {
                    net_braces -= 1;
                    let popped = brace_frames.pop();
                    if popped.is_none_or(|frame| !frame.in_parens) {
                        let depth = brace_frames.len();
                        protected_dangling.retain(|&(d, _)| d <= depth);
                        dangling_depth = protected_dangling.last().map_or(0, |&(_, floor)| floor);
                    }
                }
                _ => {}
            }
        }

        if !has_brace
            && let Some(frame) = brace_frames.last_mut()
            && frame.is_switch
            && line_is_switch_label
        {
            frame.case_active = true;
        }

        let floor = protected_dangling.last().map_or(0, |&(_, floor)| floor);
        if last_code_char == Some(b';') {
            dangling_depth = floor;
        } else if net_braces <= 0 && is_dangling_header(&code_line) {
            // A top-level `while (...)` after a completed `do` body is waiting
            // for its mandatory semicolon, not for another statement body.
            let is_do_while_tail = starts_with_do
                && brace_frames.is_empty()
                && dangling_depth == 0
                && first_code_word(&code_line).as_deref() == Some("while");
            if !is_do_while_tail {
                dangling_depth += 1;
            }
        }

        offset += segment.len();
    }

    #[cfg(test)]
    let level = {
        let switch_case_depth = brace_frames.iter().filter(|f| f.case_active).count();
        brace_frames.len() + switch_case_depth + dangling_depth
    };
    let indent = if let Some(top) = brace_frames.last() {
        let extra =
            1 + usize::from(top.case_active) + dangling_depth.saturating_sub(top.base_dangling);
        format!("{}{}", top.open_indent, "  ".repeat(extra))
    } else {
        "  ".repeat(dangling_depth)
    };
    IndentAnalysis {
        #[cfg(test)]
        level,
        indent,
    }
}

/// Calculates the auto-indent level (in 2-space units) for a continuation line.
/// Combines `{}` brace nesting, `switch` `case`/`default` labels, and unbraced
/// control structures (like `if`, `else`, `for`, `while`, `do`, or function
/// headers) that introduce an extra level of indentation.
#[cfg(test)]
pub fn compute_indent_level(input: &str) -> usize {
    analyze_indent(input).level
}

/// Calculates the leading whitespace string for a continuation line, anchoring
/// to the innermost open `{` line's actual indentation (preserving custom
/// 4-space or tab indents while adding 2-space inner steps).
fn compute_indent_string(input: &str) -> String {
    analyze_indent(input).indent
}

/// Menu proxy that exposes whether completion is active to [`CEditMode`].
///
/// An active menu must receive Enter itself so Reedline can accept the selected
/// completion. Without this proxy the custom newline event would bypass that
/// higher-priority menu behavior.
pub struct TrackingMenu<M> {
    inner: M,
    active: Arc<AtomicBool>,
}

impl<M: Menu> TrackingMenu<M> {
    pub fn new(inner: M, active: Arc<AtomicBool>) -> Self {
        active.store(inner.is_active(), Ordering::Relaxed);
        Self { inner, active }
    }

    fn sync_active(&self) {
        self.active.store(self.inner.is_active(), Ordering::Relaxed);
    }
}

impl<M: Menu> Menu for TrackingMenu<M> {
    fn settings(&self) -> &MenuSettings {
        self.inner.settings()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn indicator(&self) -> &str {
        self.inner.indicator()
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    fn set_active(&mut self, active: bool) {
        self.inner.set_active(active);
        self.sync_active();
    }

    fn clear_input(&mut self) {
        self.inner.clear_input();
        self.sync_active();
    }

    fn on_activate(&mut self) {
        self.inner.on_activate();
        self.sync_active();
    }

    fn on_deactivate(&mut self) {
        self.inner.on_deactivate();
        self.sync_active();
    }

    fn handle_menu_event(&mut self, event: &MenuEvent) {
        self.inner.handle_menu_event(event);
        self.sync_active();
    }

    fn menu_event(&mut self, event: MenuEvent) {
        self.inner.menu_event(event);
        self.sync_active();
    }

    fn can_quick_complete(&self) -> bool {
        self.inner.can_quick_complete()
    }

    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        let result = self
            .inner
            .can_partially_complete(values_updated, editor, completer);
        self.sync_active();
        result
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        self.inner.update_values(editor, completer);
        self.sync_active();
    }

    fn reset_position(&mut self) {
        self.inner.reset_position();
        self.sync_active();
    }

    fn reload(&mut self, updated: bool, editor: &mut Editor, completer: &mut dyn Completer) {
        self.inner.reload(updated, editor, completer);
        self.sync_active();
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        self.inner
            .update_working_details(editor, completer, painter);
        self.sync_active();
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        self.inner.replace_in_buffer(editor);
    }

    fn menu_required_lines(&self, terminal_columns: u16) -> u16 {
        self.inner.menu_required_lines(terminal_columns)
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        self.inner.menu_string(available_lines, use_ansi_coloring)
    }

    fn min_rows(&self) -> u16 {
        self.inner.min_rows()
    }

    fn get_values(&self) -> &[Suggestion] {
        self.inner.get_values()
    }

    fn results_are_provisional(&self) -> bool {
        self.inner.results_are_provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.inner.is_awaiting_first_answer()
    }

    fn is_visible(&self) -> bool {
        self.inner.is_visible()
    }

    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.inner.set_cursor_pos(pos);
        self.sync_active();
    }

    fn placement(&self, use_ansi_coloring: bool) -> MenuPlacement {
        self.inner.placement(use_ansi_coloring)
    }

    fn selection_at(
        &self,
        column: u16,
        menu_row: u16,
        terminal_columns: u16,
        available_lines: u16,
    ) -> Option<usize> {
        self.inner
            .selection_at(column, menu_row, terminal_columns, available_lines)
    }

    fn set_selection(&mut self, index: usize) {
        self.inner.set_selection(index);
        self.sync_active();
    }
}

/// Wraps [`Emacs`] with C-aware indentation and brace editing:
/// - auto-indents continuation lines on Enter and splits `{|}` into an aligned block;
/// - auto-pairs `{}` in code positions with overtype, next-line collapse, and paired Backspace;
/// - aligns manually typed `}` to the matching unclosed `{` (supporting Shift/AltGr modifiers);
/// - auto-aligns `case ...:` / `default:` labels in `switch` blocks and `else` lines.
pub struct CEditMode {
    inner: Emacs,
    /// Shared with [`CHighlighter`], which snapshots the buffer and cursor on
    /// every repaint.
    state: Arc<Mutex<EditState>>,
    /// Shared with [`TrackingMenu`] so Enter can retain Reedline's normal
    /// completion-accept behavior while a menu is active.
    menu_active: Arc<AtomicBool>,
}

impl CEditMode {
    pub fn new(inner: Emacs, state: Arc<Mutex<EditState>>, menu_active: Arc<AtomicBool>) -> Self {
        CEditMode {
            inner,
            state,
            menu_active,
        }
    }

    fn emit_edits(state: &mut EditState, edits: Vec<EditCommand>) -> ReedlineEvent {
        state.apply_edits(&edits);
        ReedlineEvent::Edit(edits)
    }

    fn handle_enter(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        // Reedline gives active completion menus first refusal on Enter;
        // preserve that behavior instead of inserting a line.
        if self.menu_active.load(Ordering::Relaxed) {
            return Some(ReedlineEvent::Enter);
        }

        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        let after_cursor = &state.buffer[cursor..];
        let line_start = before_cursor.rfind('\n').map_or(0, |i| i + 1);
        let current_prefix = &before_cursor[line_start..];
        let is_preproc_line = current_prefix.trim_start().starts_with('#');

        // Enter directly between `{` and `}` opens an indented block body with
        // the closing `}` aligned under the opening line (skip preprocessor
        // lines, which cannot span newlines without trailing `\`).
        if before_cursor.ends_with('{')
            && after_cursor.starts_with('}')
            && !is_preproc_line
            && is_code_position(before_cursor)
        {
            let outer_indent = line_leading_whitespace(&state.buffer, cursor).to_string();
            let inner_indent = format!("{outer_indent}  ");
            let move_back = 1 + outer_indent.chars().count();
            let mut edits = vec![EditCommand::InsertString(format!(
                "\n{inner_indent}\n{outer_indent}"
            ))];
            edits.extend(std::iter::repeat_n(
                EditCommand::MoveLeft { select: false },
                move_back,
            ));
            return Some(Self::emit_edits(state, edits));
        }

        // Align a bare `else` line to its matching `if` before breaking the line,
        // preserving the `if` line's actual indentation even when custom-indented.
        if let Some(old_ws) = is_bare_else_prefix(current_prefix)
            && is_code_position(before_cursor)
            && let Some(target_indent) = matching_if_indent(&state.buffer[..line_start])
        {
            let target_indent = target_indent.to_string();
            let mut edits = if target_indent != old_ws {
                reindent_line_edits(line_start, old_ws, &target_indent, "else".len())
            } else {
                Vec::new()
            };
            edits.push(EditCommand::InsertString(format!("\n{target_indent}  ")));
            return Some(Self::emit_edits(state, edits));
        }

        let inside_auto_block = !is_preproc_line
            && state.has_auto_closer_at_or_after(cursor)
            && matching_open_brace_offset(before_cursor).is_some();
        if is_incomplete(&state.buffer) || inside_auto_block {
            let indent = compute_indent_string(before_cursor);
            return Some(Self::emit_edits(
                state,
                vec![EditCommand::InsertString(format!("\n{indent}"))],
            ));
        }

        None
    }

    fn handle_open_brace(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        let after_cursor = &state.buffer[cursor..];
        if !is_code_position(before_cursor) {
            return None;
        }

        let line_start = before_cursor.rfind('\n').map_or(0, |i| i + 1);
        let current_prefix = &before_cursor[line_start..];

        // Auto-pair `{}` only when nothing word-like follows the cursor, so
        // wrapping existing code does not drop a stray `}` in front of it.
        let should_auto_close = after_cursor
            .chars()
            .next()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '}' | ')' | ']' | ';' | ','));

        let mut edits = Vec::new();
        if !current_prefix.is_empty() && current_prefix.chars().all(char::is_whitespace) {
            if let Some(header_indent) = dangling_header_indent(&state.buffer[..line_start])
                && header_indent != current_prefix
            {
                let header_indent = header_indent.to_string();
                edits.extend(std::iter::repeat_n(
                    EditCommand::Backspace,
                    current_prefix.chars().count(),
                ));
                if !header_indent.is_empty() {
                    edits.push(EditCommand::InsertString(header_indent));
                }
            }
        } else if let Some(old_ws) = is_bare_else_prefix(current_prefix)
            && let Some(target_indent) = matching_if_indent(&state.buffer[..line_start])
            && target_indent != old_ws
        {
            let target_indent = target_indent.to_string();
            edits.extend(reindent_line_edits(
                line_start,
                old_ws,
                &target_indent,
                "else".len(),
            ));
        }

        if should_auto_close {
            edits.push(EditCommand::InsertString("{}".to_string()));
            edits.push(EditCommand::MoveLeft { select: false });
            let event = Self::emit_edits(state, edits);
            let closer_pos = state.cursor;
            state.record_auto_closer(closer_pos);
            return Some(event);
        }

        if !edits.is_empty() {
            edits.push(EditCommand::InsertChar('{'));
            return Some(Self::emit_edits(state, edits));
        }
        None
    }

    fn handle_close_brace(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        let after_cursor = &state.buffer[cursor..];
        if !is_code_position(before_cursor) {
            return None;
        }

        // Overtype an immediately following auto-inserted `}` only when it
        // actually matches the innermost unclosed `{` and braces are balanced.
        if after_cursor.starts_with('}') && matches_auto_closer(state, cursor, cursor) {
            state.consume_auto_closer(cursor);
            return Some(Self::emit_edits(
                state,
                vec![EditCommand::MoveRight { select: false }],
            ));
        }

        let line_start = before_cursor.rfind('\n').map_or(0, |i| i + 1);
        let current_prefix = &before_cursor[line_start..];

        // On a whitespace-only line directly above an auto-inserted `}` line,
        // collapse the redundant blank line and step past the closing `}`.
        if current_prefix.chars().all(char::is_whitespace)
            && let Some((rest_ws, closer_ws, closer_pos)) = next_line_auto_closer(state, cursor)
        {
            let prefix_chars = current_prefix.chars().count();
            state.consume_auto_closer(closer_pos);
            let mut edits = vec![EditCommand::Backspace; prefix_chars];
            edits.extend(std::iter::repeat_n(EditCommand::Delete, rest_ws + 1));
            edits.extend(std::iter::repeat_n(
                EditCommand::MoveRight { select: false },
                closer_ws + 1,
            ));
            return Some(Self::emit_edits(state, edits));
        }

        // Manual `}` on an indented blank line: align directly with the line
        // that opened the matching `{`.
        if !current_prefix.is_empty()
            && current_prefix.chars().all(char::is_whitespace)
            && let Some(open_pos) = matching_open_brace_offset(&state.buffer[..line_start])
        {
            let target_indent =
                line_leading_whitespace(&state.buffer[..line_start], open_pos).to_string();
            if target_indent == current_prefix {
                return None;
            }
            let prefix_chars = current_prefix.chars().count();
            let mut edits = vec![EditCommand::Backspace; prefix_chars];
            edits.push(EditCommand::InsertString(format!("{target_indent}}}")));
            return Some(Self::emit_edits(state, edits));
        }

        None
    }

    fn handle_colon(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        if !is_code_position(before_cursor) {
            return None;
        }

        let line_start = before_cursor.rfind('\n').map_or(0, |i| i + 1);
        let current_prefix = &before_cursor[line_start..];
        let (old_ws, label_text) = switch_case_label_prefix(current_prefix)?;
        let open_pos = matching_open_brace_offset(&state.buffer[..line_start])?;
        if !is_switch_brace(&state.buffer[..line_start], open_pos) {
            return None;
        }

        let switch_indent = line_leading_whitespace(&state.buffer[..line_start], open_pos);
        let target_indent = format!("{switch_indent}  ");
        if old_ws == target_indent {
            return None;
        }

        let mut edits = reindent_line_edits(line_start, old_ws, &target_indent, label_text.len());
        edits.push(EditCommand::InsertChar(':'));
        Some(Self::emit_edits(state, edits))
    }

    fn handle_space(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        if !is_code_position(before_cursor) {
            return None;
        }

        let line_start = before_cursor.rfind('\n').map_or(0, |i| i + 1);
        let current_prefix = &before_cursor[line_start..];
        let old_ws = is_bare_else_prefix(current_prefix)?;
        let target_indent = matching_if_indent(&state.buffer[..line_start])?;
        if old_ws == target_indent {
            return None;
        }

        let target_indent = target_indent.to_string();
        let mut edits = reindent_line_edits(line_start, old_ws, &target_indent, "else".len());
        edits.push(EditCommand::InsertChar(' '));
        Some(Self::emit_edits(state, edits))
    }

    fn handle_backspace(&self, state: &mut EditState) -> Option<ReedlineEvent> {
        let cursor = EditState::clamp_cursor(&state.buffer, state.cursor);
        let before_cursor = &state.buffer[..cursor];
        let after_cursor = &state.buffer[cursor..];
        if before_cursor.ends_with('{')
            && after_cursor.starts_with('}')
            && state.is_auto_closer(cursor)
        {
            return Some(Self::emit_edits(
                state,
                vec![EditCommand::Backspace, EditCommand::Delete],
            ));
        }
        None
    }
}

impl EditMode for CEditMode {
    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent {
        let raw: Event = event.into();
        if let Event::Key(KeyEvent {
            code, modifiers, ..
        }) = &raw
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let handled = if state.desynced {
                None
            } else {
                match (*code, *modifiers) {
                    (KeyCode::Enter, KeyModifiers::NONE) => self.handle_enter(&mut state),
                    (KeyCode::Char('{'), mods) if is_plain_text_modifier(mods) => {
                        self.handle_open_brace(&mut state)
                    }
                    (KeyCode::Char('}'), mods) if is_plain_text_modifier(mods) => {
                        self.handle_close_brace(&mut state)
                    }
                    (KeyCode::Char(':'), mods) if is_plain_text_modifier(mods) => {
                        self.handle_colon(&mut state)
                    }
                    (KeyCode::Char(' '), KeyModifiers::NONE) => self.handle_space(&mut state),
                    (KeyCode::Backspace, KeyModifiers::NONE) => self.handle_backspace(&mut state),
                    _ => None,
                }
            };
            drop(state);
            if let Some(result) = handled {
                return result;
            }
        }
        // Re-wrap and delegate to the inner Emacs mode for everything else,
        // keeping the shared EditState synchronized across batched keystrokes.
        // The TryFrom can only fail for KeyRelease, which reedline already
        // filters out before calling parse_event.
        let re_wrapped = ReedlineRawEvent::try_from(raw).expect("non-release event");
        let result = self.inner.parse_event(re_wrapped);
        match &result {
            ReedlineEvent::Edit(edits) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.desynced {
                    state.apply_edits(edits);
                }
            }
            ReedlineEvent::None | ReedlineEvent::Resize(_, _) | ReedlineEvent::Repaint => {}
            _ => {
                // Navigation (`UntilFound`), history, menu, or submit events
                // can change Reedline's buffer or cursor before the next
                // highlighter repaint; pause custom edits until resynced.
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.desynced = true;
            }
        }
        result
    }

    fn edit_mode(&self) -> PromptEditMode {
        self.inner.edit_mode()
    }
}

impl Completer for CCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let idents = self.idents.lock().expect("ident vocabulary");
        let (start, candidates) = completion_candidates(line, pos, &idents);
        CompletionResult::fresh(
            candidates
                .into_iter()
                .map(|value| Suggestion {
                    value,
                    span: Span::new(start, pos),
                    ..Suggestion::default()
                })
                .collect::<Vec<_>>(),
        )
    }
}

impl Prompt for CPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Owned(Ui::prompt_label(self.n))
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(" ")
    }

    /// Continuation lines carry no `In [n]:`; padding them to the prompt width
    /// keeps wrapped code aligned under the first line's code.
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Owned(" ".repeat(Ui::prompt_width(self.n)))
    }

    fn render_prompt_history_search_indicator(
        &self,
        history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        let prefix = match history_search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        Cow::Owned(format!(
            "({prefix}reverse-search: {}) ",
            history_search.term
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_highlighting_preserves_comments_and_reuses_unchanged_lines() {
        let highlighter = CHighlighter::new(true, Arc::new(Mutex::new(EditState::default())));
        let source = "/* comment\nreturn 1;\n*/\nreturn 2;";
        let rendered = highlighter.highlight(source, source.len());
        assert_eq!(
            rendered
                .buffer
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<String>(),
            source
        );
        let style_at = |offset: usize| {
            let mut end = 0;
            rendered
                .buffer
                .iter()
                .find_map(|(style, text)| {
                    let start = end;
                    end += text.len();
                    (offset >= start && offset < end).then_some(*style)
                })
                .unwrap()
        };
        assert_ne!(
            style_at(source.find("return").unwrap()),
            style_at(source.rfind("return").unwrap())
        );
        assert_eq!(highlighter.cache.lock().unwrap().parse_count, 4);
        highlighter.highlight(source, 0);
        assert_eq!(
            highlighter.cache.lock().unwrap().parse_count,
            4,
            "cursor movement reparsed the buffer"
        );
        highlighter.highlight("/* comment\nreturn 1;\n*/\nreturn 3;", 0);
        assert_eq!(
            highlighter.cache.lock().unwrap().parse_count,
            5,
            "editing the last line reparsed its unchanged prefix"
        );
        let changed = highlighter.highlight("int value;\nreturn 1;\n*/\nreturn 3;", 0);
        let fresh = CHighlighter::new(true, Arc::new(Mutex::new(EditState::default())))
            .highlight("int value;\nreturn 1;\n*/\nreturn 3;", 0);
        assert_eq!(
            changed.buffer, fresh.buffer,
            "editing a comment opener left stale syntax state"
        );
    }
    use reedline::IdeMenu;

    #[test]
    fn completes_magic_commands_at_line_start_only() {
        // `%h` is an ambiguous prefix and must surface every match, not one.
        let (start, c) = completion_candidates("%h", 2, &[]);
        assert_eq!(start, 0);
        assert!(c.contains(&"%help".to_string()) && c.contains(&"%header".to_string()));
        assert_eq!(
            completion_candidates("%he", 3, &[]).1,
            vec!["%help", "%header"]
        );
        assert_eq!(completion_candidates("%cl", 3, &[]).1, vec!["%clear"]);
        assert_eq!(completion_candidates("%ed", 3, &[]).1, vec!["%edit"]);
        assert_eq!(completion_candidates("%ty", 3, &[]).1, vec!["%type"]);
        assert_eq!(completion_candidates("%bi", 3, &[]).1, vec!["%bits"]);
        assert_eq!(completion_candidates("%Bi", 3, &[]).1, vec!["%Bits"]);
        assert!(completion_candidates("%BI", 3, &[]).1.is_empty());
        assert_eq!(
            completion_candidates("%utf", 4, &[]).1,
            vec!["%utf8", "%utf16", "%utf32"]
        );
        assert_eq!(completion_candidates("%wh", 3, &[]).1, vec!["%where"]);
        // Mid-line `%` is the modulo operator.
        let (_, c) = completion_candidates("a %h", 4, &[]);
        assert!(c.is_empty());
    }

    #[test]
    fn completes_keywords_and_session_names_merged() {
        let idents = vec!["siz_total".to_string()];
        let (start, c) = completion_candidates("x = siz", 7, &idents);
        assert_eq!(start, 4);
        assert_eq!(c, vec!["siz_total", "size_t", "sizeof"]);
    }

    #[test]
    fn an_ambiguous_prefix_offers_every_match_not_just_the_first() {
        // The gripe this addresses: `str` used to jump straight to one word.
        // Every family member must be present so List completion can show them.
        let (start, c) = completion_candidates("str", 3, &[]);
        assert_eq!(start, 0);
        for expected in ["strcat", "strcmp", "strcpy", "strlen", "strstr"] {
            assert!(
                c.contains(&expected.to_string()),
                "{expected} missing: {c:?}"
            );
        }
        assert!(
            c.windows(2).all(|w| w[0] < w[1]),
            "candidates not sorted: {c:?}"
        );
    }

    #[test]
    fn no_candidates_inside_numbers_or_empty() {
        assert!(completion_candidates("x = 0x1", 7, &[]).1.is_empty());
        assert!(completion_candidates("", 0, &[]).1.is_empty());
    }

    #[test]
    fn completes_only_names_in_code_position() {
        // Inside a string or char literal there is no name to complete.
        assert!(
            completion_candidates("printf(\"strc", 12, &[]).1.is_empty(),
            "completed inside a string literal"
        );
        assert!(
            completion_candidates("char c = 'a", 11, &[]).1.is_empty(),
            "completed inside a char literal"
        );
        // Right after `strcat(` the word is empty: nothing to complete.
        assert!(completion_candidates("strcat(", 7, &[]).1.is_empty());
        // An identifier in argument position is still a name worth completing.
        assert!(
            completion_candidates("strcat(s, str", 13, &[])
                .1
                .contains(&"strcat".to_string()),
            "suppressed a real identifier in argument position"
        );
    }

    #[test]
    fn if_waits_for_else_or_blank_confirmation() {
        let closed = "if (x) {\n  puts(\"yes\");\n}";
        assert!(!is_structurally_incomplete(closed));
        assert!(is_incomplete(closed));
        assert!(!is_incomplete(&format!("{closed}\n        ")));

        let with_else = format!("{closed}\nelse {{\n  puts(\"no\");\n}}");
        assert!(is_incomplete(&with_else));
        assert!(!is_incomplete(&format!("{with_else}\n        ")));
    }

    #[test]
    fn control_header_and_do_while_are_structurally_incomplete() {
        assert!(is_structurally_incomplete("if (x)"));
        assert!(is_structurally_incomplete("for (int i = 0; i < 2; ++i)"));
        assert!(is_structurally_incomplete("do { puts(\"x\"); }"));
        assert!(!is_structurally_incomplete(
            "do { puts(\"x\"); } while (0);"
        ));
    }

    #[test]
    fn conditional_preprocessor_group_waits_for_endif() {
        assert!(is_structurally_incomplete("#if FEATURE"));
        assert!(is_structurally_incomplete("#if FEATURE\n#if INNER\n#endif"));
        // An unmatched C brace in an inactive branch does not keep the editor
        // waiting once the preprocessor group itself is closed.
        assert!(!is_structurally_incomplete("#if 0\n{\n#endif"));
        assert!(!is_structurally_incomplete("#if FEATURE\n#endif"));
    }

    #[test]
    fn function_submits_at_its_closing_brace() {
        let function = "int f(void)\n{\n  return 1;\n}";
        assert!(!is_structurally_incomplete(function));
        assert!(!is_incomplete(function));
        assert!(!is_incomplete("struct P *make(void) {\n  return 0;\n}"));
        assert!(!is_incomplete("while (0) {\n}"));
        assert!(!is_incomplete("do {\n} while (0);"));
    }

    #[test]
    fn braced_tag_definitions_wait_for_their_semicolon() {
        let definition = "struct P { int x; int y; }";
        assert!(is_structurally_incomplete(definition));
        assert!(is_incomplete(definition));
        assert!(!is_incomplete(&format!("{definition};")));
        assert!(is_incomplete("typedef union { int i; double d; } Value"));
        assert!(is_incomplete("enum Color { RED, GREEN }"));

        // These braces do not end a tag declaration.
        assert!(!is_incomplete("(struct P){ 1, 2 }"));
        assert!(!is_incomplete(
            "struct P make(void) { return (struct P){0}; }"
        ));
    }

    #[test]
    fn completer_maps_candidates_to_reedline_spans() {
        let mut completer = CCompleter::new(Arc::new(Mutex::new(vec!["siz_total".to_string()])));
        let result = completer.complete("x = siz", 7);
        let suggestions = result.suggestions();
        assert_eq!(
            suggestions.iter().map(|s| &s.value).collect::<Vec<_>>(),
            ["siz_total", "size_t", "sizeof"]
        );
        assert!(
            suggestions.iter().all(|s| s.span == Span::new(4, 7)),
            "completion spans must cover the typed prefix: {suggestions:?}"
        );
    }

    #[test]
    fn compute_indent_level_handles_braces_and_unbraced_control_headers() {
        assert_eq!(compute_indent_level("int add(int a, int b) {"), 1);
        assert_eq!(
            compute_indent_level("int add(int a, int b) {\n  return a + b;"),
            1
        );
        assert_eq!(
            compute_indent_level("int add(int a, int b) {\n  return a + b;\n}"),
            0
        );

        // Unbraced control statements & function signatures
        assert_eq!(compute_indent_level("int add(int a, int b)"), 1);
        assert_eq!(compute_indent_level("if (x > 0)"), 1);
        assert_eq!(compute_indent_level("if (x > 0)\n  return 1;"), 0);
        assert_eq!(compute_indent_level("if (x > 0)\n  if (y > 0)"), 2);
        assert_eq!(compute_indent_level("else"), 1);
        assert_eq!(compute_indent_level("else if (x > 0)"), 1);
        assert_eq!(compute_indent_level("for (int i = 0; i < 10; ++i)"), 1);
        assert_eq!(compute_indent_level("while (condition)"), 1);
        assert_eq!(compute_indent_level("do"), 1);
    }

    #[test]
    fn compute_indent_level_preserves_cross_line_lexical_and_control_state() {
        assert_eq!(
            compute_indent_level("int f(void) {\n  /*\n   * }\n   */"),
            1,
            "a brace inside a multiline comment is not code"
        );
        assert_eq!(
            compute_indent_level("if (x)\n  if (y) {"),
            2,
            "an inner braced statement must retain its unbraced parent"
        );
        assert_eq!(
            compute_indent_level("if (x)\n  if (y) {\n    f();"),
            2,
            "a statement inside the block must not consume its unbraced parent"
        );
        assert_eq!(
            compute_indent_level("if (x)\n  if (y) {\n    f();\n  }"),
            0,
            "closing the inner statement also completes the unbraced parent"
        );
        assert_eq!(
            compute_indent_level("if (x)\n{"),
            1,
            "a brace on its own line replaces the pending control indent"
        );
        assert_eq!(
            compute_indent_level("do\n  f();\nwhile (x)"),
            0,
            "the trailing while awaits a semicolon, not another body"
        );
    }

    #[test]
    fn c_edit_mode_auto_dedents_closing_brace_on_blank_line() {
        let text = "if (4 > 3) {\n  puts(\"4 > 3\");\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let menu_active = Arc::new(AtomicBool::new(false));
        let mut mode = CEditMode::new(Emacs::default(), state, menu_active);

        let event = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Char('}'),
            KeyModifiers::NONE,
        )))
        .unwrap();

        match mode.parse_event(event) {
            ReedlineEvent::Edit(edits) => {
                // Should backspace the 2 leading spaces of the current line, then insert "}"
                assert_eq!(edits.len(), 3);
                assert_eq!(edits[0], EditCommand::Backspace);
                assert_eq!(edits[1], EditCommand::Backspace);
                assert_eq!(edits[2], EditCommand::InsertString("}".to_string()));
            }
            other => panic!("expected ReedlineEvent::Edit, got {other:?}"),
        }
    }

    #[test]
    fn c_edit_mode_uses_the_line_at_the_cursor() {
        let text = "if (x) {\n  \n  puts(\"x\");\n}";
        let cursor = text.find("\n  \n").expect("blank line") + 3;
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor,
            ..Default::default()
        }));
        let menu_active = Arc::new(AtomicBool::new(false));
        let mut mode = CEditMode::new(Emacs::default(), state, menu_active);
        let event = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Char('}'),
            KeyModifiers::NONE,
        )))
        .unwrap();

        match mode.parse_event(event) {
            ReedlineEvent::Edit(edits) => {
                assert_eq!(
                    edits,
                    [
                        EditCommand::Backspace,
                        EditCommand::Backspace,
                        EditCommand::InsertString("}".to_string())
                    ]
                );
            }
            other => panic!("expected ReedlineEvent::Edit, got {other:?}"),
        }
    }

    #[test]
    fn c_edit_mode_never_dedents_from_trailing_whitespace_after_the_cursor() {
        let text = "if (x) {\n  puts(\"x\");\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: 2,
            ..Default::default()
        }));
        let menu_active = Arc::new(AtomicBool::new(false));
        let mut mode = CEditMode::new(Emacs::default(), state, menu_active);
        let event = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Char('}'),
            KeyModifiers::NONE,
        )))
        .unwrap();

        assert_eq!(
            mode.parse_event(event),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );
    }

    #[test]
    fn c_edit_mode_computes_enter_indent_from_the_cursor_prefix() {
        let text = "if (x) {\n  puts(\"x\");\n}";
        let cursor = text.find('\n').expect("multiline buffer") + 1;
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor,
            ..Default::default()
        }));
        let menu_active = Arc::new(AtomicBool::new(false));
        let mut mode = CEditMode::new(Emacs::default(), state, menu_active);
        let event = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .unwrap();

        assert_eq!(
            mode.parse_event(event),
            ReedlineEvent::Edit(vec![EditCommand::InsertString("\n  ".to_string())])
        );
    }

    #[test]
    fn c_edit_mode_leaves_enter_to_an_active_completion_menu() {
        let text = "if (x) {\n  ret";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let menu_active = Arc::new(AtomicBool::new(true));
        let mut mode = CEditMode::new(Emacs::default(), state, menu_active);
        let event = ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .unwrap();

        assert_eq!(mode.parse_event(event), ReedlineEvent::Enter);
    }

    #[test]
    fn tracking_menu_reports_activation_and_deactivation() {
        let active = Arc::new(AtomicBool::new(false));
        let mut menu = TrackingMenu::new(IdeMenu::default(), Arc::clone(&active));

        menu.menu_event(MenuEvent::Activate(false));
        assert!(active.load(Ordering::Relaxed));
        menu.menu_event(MenuEvent::Deactivate);
        assert!(!active.load(Ordering::Relaxed));
        menu.set_active(true);
        assert!(active.load(Ordering::Relaxed));
        menu.set_active(false);
        assert!(!active.load(Ordering::Relaxed));
    }

    #[test]
    fn control_header_awaits_body_handles_multi_statement_and_embedded_keywords() {
        // Multi-statement line where the last control header is incomplete
        assert!(control_header_awaits_body("do_something(); if (x)"));
        // Complete control statement on the same line
        assert!(!control_header_awaits_body("if (x) puts(\"hi\");"));
        // String literal containing keyword 'if' shouldn't confuse control header detection
        assert!(!control_header_awaits_body("printf(\"if (x)\");"));
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers) -> ReedlineRawEvent {
        ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(code, modifiers))).unwrap()
    }

    fn type_text(mode: &mut CEditMode, text: &str) {
        for ch in text.chars() {
            let event = match ch {
                '\n' => key_event(KeyCode::Enter, KeyModifiers::NONE),
                '{' | '}' | ':' => key_event(KeyCode::Char(ch), KeyModifiers::SHIFT),
                _ => key_event(KeyCode::Char(ch), KeyModifiers::NONE),
            };
            let _ = mode.parse_event(event);
        }
    }

    #[test]
    fn c_edit_mode_dedents_closing_brace_with_shift_and_altgr_modifiers() {
        for modifiers in [
            KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
        ] {
            let text = "int add(int a, int b) {\n  return a + b;\n  ";
            let state = Arc::new(Mutex::new(EditState {
                buffer: text.to_string(),
                cursor: text.len(),
                ..Default::default()
            }));
            let mut mode = CEditMode::new(
                Emacs::default(),
                Arc::clone(&state),
                Arc::new(AtomicBool::new(false)),
            );
            let event = mode.parse_event(key_event(KeyCode::Char('}'), modifiers));
            assert_eq!(
                event,
                ReedlineEvent::Edit(vec![
                    EditCommand::Backspace,
                    EditCommand::Backspace,
                    EditCommand::InsertString("}".to_string()),
                ]),
                "modifiers={modifiers:?}"
            );
            assert_eq!(
                state.lock().unwrap().buffer,
                "int add(int a, int b) {\n  return a + b;\n}"
            );
        }
    }

    #[test]
    fn c_edit_mode_aligns_closing_brace_to_matching_open_brace_and_ignores_non_code() {
        // Custom 4-space indentation aligns `}` directly under the opening line.
        let text = "int f(int x) {\n    if (x) {\n        return 1;\n        ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT));
        assert_eq!(
            state.lock().unwrap().buffer,
            "int f(int x) {\n    if (x) {\n        return 1;\n    }"
        );

        // Inside a switch case body (4 spaces), `}` aligns all the way back to `switch` (0 spaces).
        let sw = "switch (x) {\n  case 1:\n    break;\n    ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: sw.to_string(),
            cursor: sw.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT));
        assert_eq!(
            state.lock().unwrap().buffer,
            "switch (x) {\n  case 1:\n    break;\n}"
        );

        // Inside a multiline block comment, `}` is plain text and must not dedent.
        let comment = "int f(void) {\n  /*\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: comment.to_string(),
            cursor: comment.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );

        // Without an unclosed `{`, `}` must not delete indentation.
        let no_brace = "if (x)\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: no_brace.to_string(),
            cursor: no_brace.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );
    }

    #[test]
    fn c_edit_mode_auto_pairs_braces_splits_enter_overtypes_and_deletes_pair() {
        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );

        // `{` auto-closes to `{|}` and Backspace deletes both braces atomically.
        type_text(&mut mode, "int x = {");
        assert_eq!(state.lock().unwrap().buffer, "int x = {}");
        assert_eq!(state.lock().unwrap().cursor, 9);
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Backspace, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::Backspace, EditCommand::Delete])
        );
        assert_eq!(state.lock().unwrap().buffer, "int x = ");
        assert_eq!(state.lock().unwrap().cursor, 8);

        // Single-line `{1, 2}` overtypes the auto-closed `}` without doubling it.
        type_text(&mut mode, "{1, 2};");
        assert_eq!(state.lock().unwrap().buffer, "int x = {1, 2};");
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );

        // `{` inside a string literal or directly before an identifier does not auto-close.
        let state = Arc::new(Mutex::new(EditState {
            buffer: "\"hi".to_string(),
            cursor: 3,
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('{'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('{')])
        );

        let state = Arc::new(Mutex::new(EditState {
            buffer: "foo();".to_string(),
            cursor: 0,
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('{'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('{')])
        );
    }

    #[test]
    fn c_edit_mode_syncs_state_across_batched_keystrokes() {
        // Simulate an entire multiline function arriving in one batch with no
        // intermediate highlighter repaint.
        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );

        type_text(
            &mut mode,
            "int add(int a, int b) {\nint c = a + b;\nreturn c;\n}",
        );
        assert_eq!(
            state.lock().unwrap().buffer,
            "int add(int a, int b) {\n  int c = a + b;\n  return c;\n}"
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );
    }

    #[test]
    fn c_edit_mode_indents_and_dedents_switch_cases_and_default() {
        assert_eq!(compute_indent_level("switch (x) {"), 1);
        assert_eq!(compute_indent_level("switch (x) {\n  case 1:"), 2);
        assert_eq!(
            compute_indent_level("switch (x) {\n  case 1:\n    break;"),
            2
        );
        assert_eq!(compute_indent_level("switch (x) {\n  case 1: {"), 2);
        assert_eq!(
            compute_indent_level("switch (x) {\n  case 1: {\n    break;\n  }"),
            1
        );

        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        type_text(
            &mut mode,
            "switch (x) {\ncase '中':\nfoo();\nbreak;\ncase cond ? 1 : 2:\nbar();\ndefault:\nbaz();\n}",
        );
        assert_eq!(
            state.lock().unwrap().buffer,
            "switch (x) {\n  case '中':\n    foo();\n    break;\n  case cond ? 1 : 2:\n    bar();\n  default:\n    baz();\n}"
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );
    }

    #[test]
    fn c_edit_mode_aligns_else_and_allman_open_brace() {
        // Allman `{` aligns under `int sign(int x)`, and over-indented `else`
        // snaps back to align with `if (x > 0)`.
        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        type_text(
            &mut mode,
            "int sign(int x)\n{\nif (x > 0)\nreturn 1;\n  else\nreturn -1;\n}",
        );
        assert_eq!(
            state.lock().unwrap().buffer,
            "int sign(int x)\n{\n  if (x > 0)\n    return 1;\n  else\n    return -1;\n}"
        );

        // Nested unbraced `if`: `else` attaches to the inner `if (y)`.
        let text = "if (x)\n  if (y)\n    foo();\nelse";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = mode.parse_event(key_event(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(
            state.lock().unwrap().buffer,
            "if (x)\n  if (y)\n    foo();\n  else "
        );

        // `else_var` is an ordinary identifier, not the `else` keyword.
        let text = "if (x)\n  foo();\n  else_var";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char(' '), KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar(' ')])
        );
    }

    #[test]
    fn c_edit_mode_clears_auto_closers_on_external_buffer_replacement() {
        let state = Arc::new(Mutex::new(EditState::default()));
        let highlighter = CHighlighter::new(false, Arc::clone(&state));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );

        // Open an auto-paired block so `auto_closers` is non-empty.
        type_text(&mut mode, "int f(void) {\n");
        assert!(!state.lock().unwrap().auto_closers.is_empty());

        // Recalling a different complete function from history clears tracked auto-closers,
        // so Enter submits immediately even if the cursor sits on line 2.
        let recalled = "int g(void) {\n  return 7;\n}";
        let cursor = recalled.find("return 7;").unwrap() + "return 7;".len();
        let _ = highlighter.highlight(recalled, cursor);
        assert!(state.lock().unwrap().auto_closers.is_empty());
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );
    }

    #[test]
    fn c_edit_mode_does_not_swallow_outer_auto_closer_when_inner_brace_is_unclosed() {
        // Case 1: next-line collapse must not swallow the outer function's `}`
        // when an inner `{` has no matching `}` yet.
        let text = "int f(void) {\n  int a[] = {1, 2\n    \n}";
        let outer_close = text.len() - 1;
        let cursor = outer_close - 1;
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor,
            auto_closers: vec![outer_close],
            desynced: false,
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT));
        assert_eq!(
            state.lock().unwrap().buffer,
            "int f(void) {\n  int a[] = {1, 2\n  }\n}"
        );

        // Case 2: inline overtype must not swallow the outer `}` either.
        let inline = "int f(void) {int a[] = {1, 2}";
        let outer_close = inline.len() - 1;
        let state = Arc::new(Mutex::new(EditState {
            buffer: inline.to_string(),
            cursor: outer_close,
            auto_closers: vec![outer_close],
            desynced: false,
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );
        assert_eq!(
            state.lock().unwrap().buffer,
            "int f(void) {int a[] = {1, 2}}"
        );

        // Case 3: unclosed `(` outside balanced `{}` still overtypes cleanly.
        let paren = "foo({1, 2}";
        let close = paren.len() - 1;
        let state = Arc::new(Mutex::new(EditState {
            buffer: paren.to_string(),
            cursor: close,
            auto_closers: vec![close],
            desynced: false,
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::MoveRight { select: false }])
        );
    }

    #[test]
    fn c_edit_mode_pauses_custom_edits_when_desynced_and_tracks_kill_line() {
        let text = "int f(void) {\n  return 1;\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: text.to_string(),
            cursor: text.len(),
            ..Default::default()
        }));
        let highlighter = CHighlighter::new(false, Arc::clone(&state));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );

        // Left arrow returns `UntilFound` (not `Edit`), marking state desynced
        // until the next highlighter repaint so a batched `}` falls back safely.
        let _ = mode.parse_event(key_event(KeyCode::Left, KeyModifiers::NONE));
        assert!(state.lock().unwrap().desynced);
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );

        // Next repaint clears `desynced` and restores normal alignment.
        let _ = highlighter.highlight(text, text.len());
        assert!(!state.lock().unwrap().desynced);
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![
                EditCommand::Backspace,
                EditCommand::Backspace,
                EditCommand::InsertString("}".to_string()),
            ])
        );

        // Ctrl-W (`CutWordLeft`) is unmodeled and marks state desynced.
        let _ = highlighter.highlight("int x = 1", 9);
        let _ = mode.parse_event(key_event(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(state.lock().unwrap().desynced);

        // Ctrl-K (`KillLine`) IS modeled and keeps state synced.
        let _ = highlighter.highlight("int x = 1;\nint y = 2;", 10);
        let _ = mode.parse_event(key_event(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(!state.lock().unwrap().desynced);
        assert_eq!(state.lock().unwrap().buffer, "int x = 1;int y = 2;");
    }

    #[test]
    fn compute_indent_handles_braced_cases_nested_allman_and_compound_literal_headers() {
        // 1. Braced `case 2: {` after an unbraced `case 1:` must not double-indent.
        assert_eq!(
            compute_indent_level(
                "switch (x) {\n  case 1:\n    foo();\n  case 2: {\n    int a = 1;"
            ),
            2
        );
        assert_eq!(
            compute_indent_level(
                "switch (x) {\n  case 1:\n    foo();\n  case 2: {\n    int a = 1;\n  }"
            ),
            1
        );
        assert_eq!(
            compute_indent_level(
                "switch (x) {\n  case 1:\n    foo();\n  case cond ? 1 : 2: {\n    int a = 1;"
            ),
            2
        );

        // 2. Nested unbraced `if` + Allman `{`: statements inside stay at 4 spaces.
        assert_eq!(compute_indent_level("if (x)\n  if (y)\n  {\n    foo();"), 2);
        assert_eq!(
            compute_indent_level("if (x)\n  if (y)\n  {\n    foo();\n  }"),
            0
        );

        // 3. Control headers containing `{0}` / compound literals still indent.
        assert_eq!(
            compute_indent_level("for (struct S s = {0}; s.i < 5; ++s.i)"),
            1
        );
        assert_eq!(compute_indent_level("if ((struct S){1}.x)"), 1);
        assert_eq!(
            compute_indent_level("if (x)\n  for (struct S s = {0}; s.i < 5; ++s.i)"),
            2
        );
    }

    #[test]
    fn c_edit_mode_handles_cross_line_else_preproc_custom_indent_and_noop_close_brace() {
        // 1. Cross-line `else\n  if (c)\n    bar();\nelse` aligns to inner `if (c)`.
        let cross = "if (a)\n  foo();\nelse\n  if (c)\n    bar();\nelse";
        let state = Arc::new(Mutex::new(EditState {
            buffer: cross.to_string(),
            cursor: cross.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let _ = mode.parse_event(key_event(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(
            state.lock().unwrap().buffer,
            "if (a)\n  foo();\nelse\n  if (c)\n    bar();\n  else "
        );

        // 2. Preprocessor `#define FOO {` does not split `{|}` across newlines.
        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        type_text(&mut mode, "#define FOO {");
        assert_eq!(state.lock().unwrap().buffer, "#define FOO {}");
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );

        // 3. Custom 4-space block indent stays consistent on subsequent Enter presses.
        let custom = "int f(int x) {\n    if (x) {\n      int a = 1;";
        let state = Arc::new(Mutex::new(EditState {
            buffer: custom.to_string(),
            cursor: custom.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::InsertString("\n      ".to_string())])
        );

        // 4. Already-aligned `    else` indents to 6 spaces on Enter.
        let custom_else = "    if (x)\n      foo();\n    else";
        let state = Arc::new(Mutex::new(EditState {
            buffer: custom_else.to_string(),
            cursor: custom_else.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::InsertString("\n      ".to_string())])
        );

        // 5. Already-aligned manual `}` emits a plain InsertChar without delete/reinsert.
        let aligned = "int f(int x) {\n  if (x) {\n    return 1;\n  ";
        let state = Arc::new(Mutex::new(EditState {
            buffer: aligned.to_string(),
            cursor: aligned.len(),
            ..Default::default()
        }));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            mode.parse_event(key_event(KeyCode::Char('}'), KeyModifiers::SHIFT)),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('}')])
        );

        // 6. Bracketed paste inserts multiline code verbatim without auto-pairing.
        let state = Arc::new(Mutex::new(EditState::default()));
        let mut mode = CEditMode::new(
            Emacs::default(),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
        );
        let pasted = "int p(int x) {\n    return x + 1; }";
        let paste_ev = ReedlineRawEvent::try_from(Event::Paste(pasted.to_string())).unwrap();
        let _ = mode.parse_event(paste_ev);
        assert_eq!(state.lock().unwrap().buffer, pasted);
    }

    #[test]
    fn highlight_c_ansi_colors_tokens_and_preserves_plain_text() {
        let source = "#include <stdio.h>\nint main(void) {\n    puts(\"hi\");\n    return 42;\n}";
        let colored = highlight_c_ansi(source);
        assert!(
            colored.contains("\x1b[38;2;"),
            "expected ANSI color escapes in highlighted C source:\n{colored:?}"
        );
        // Stripping ANSI SGR sequences must recover the exact original source.
        let mut stripped = String::new();
        let mut chars = colored.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                stripped.push(ch);
            }
        }
        assert_eq!(stripped, source);
    }
}
