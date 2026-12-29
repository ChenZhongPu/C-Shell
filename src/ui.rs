//! Terminal styling, centralised so `--no-color` has one switch to flip.

use crate::Style;
use crate::i18n::Language;
use std::io::Write as _;

/// Destination for REPL and magic output.
///
/// CLI and PTY sessions use [`TerminalSink`] to preserve direct terminal
/// formatting, ANSI color, and stdout/stderr separation. Web Notebook sessions
/// use [`BufferSink`] to capture structured cell output without writing to the
/// server's own stdout/stderr.
pub(crate) trait OutputSink {
    fn stdout_line(&mut self, text: &str);
    fn stdout_raw(&mut self, text: &str);
    fn stderr_raw(&mut self, text: &str);
    fn warning_line(&mut self, text: &str);
    fn error_line(&mut self, text: &str);
    fn note_line(&mut self, text: &str);
    fn note_always_line(&mut self, text: &str);
    fn unprintable_line(&mut self, text: &str);
    fn value_line(&mut self, counter: usize, value: &str);
    fn probe_value_line(&mut self, value: &str);
    fn plain_diagnostic_line(&mut self, text: &str);
    fn code_source(&mut self, lang: &str, code: &str);
    fn clear_screen(&mut self);
}

pub(crate) struct TerminalSink<'a> {
    pub(crate) ui: &'a Ui,
    pub(crate) style: Style,
}

impl OutputSink for TerminalSink<'_> {
    fn stdout_line(&mut self, text: &str) {
        println!("{text}");
    }

    fn stdout_raw(&mut self, text: &str) {
        print!("{text}");
    }

    fn stderr_raw(&mut self, text: &str) {
        if self.style == Style::Bare {
            eprint!("{text}");
        } else {
            print!("{}", self.ui.err(text));
        }
    }

    fn warning_line(&mut self, text: &str) {
        self.style.diagnostic(&self.ui.warn(text));
    }

    fn error_line(&mut self, text: &str) {
        self.style.diagnostic(&self.ui.err(text));
    }

    fn note_line(&mut self, text: &str) {
        if self.style != Style::Bare {
            println!("{}", self.ui.dim(text));
        }
    }

    fn note_always_line(&mut self, text: &str) {
        self.style.diagnostic(&self.ui.dim(text));
    }

    fn unprintable_line(&mut self, text: &str) {
        if self.style == Style::Bare {
            eprintln!("{text}");
        } else {
            println!("{}", self.ui.dim(text));
        }
    }

    fn value_line(&mut self, counter: usize, value: &str) {
        if self.style == Style::Bare {
            println!("{value}");
        } else {
            println!("{}{}", self.ui.out_label(counter), value);
        }
    }

    fn probe_value_line(&mut self, value: &str) {
        println!("{value}");
    }

    fn plain_diagnostic_line(&mut self, text: &str) {
        self.style.diagnostic(text);
    }

    fn code_source(&mut self, lang: &str, code: &str) {
        if self.ui.color && lang == "c" {
            println!("{}", crate::editor::highlight_c_ansi(code));
        } else {
            println!("{code}");
        }
    }

    fn clear_screen(&mut self) {
        // ANSI erase-display + cursor-home. This is terminal control, not
        // color styling, so --no-color deliberately does not disable it.
        print!("\x1b[2J\x1b[H");
        let _ = std::io::stdout().flush();
    }
}

/// Structured output collector used by the Web Notebook kernel.
#[derive(Default, Debug, Clone)]
pub(crate) struct BufferSink {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) warnings: Vec<String>,
    pub(crate) errors: Vec<String>,
    pub(crate) notes: Vec<String>,
    pub(crate) value: Option<String>,
    pub(crate) sources: Vec<(String, String)>,
}

impl OutputSink for BufferSink {
    fn stdout_line(&mut self, text: &str) {
        self.stdout.push_str(text);
        self.stdout.push('\n');
    }

    fn stdout_raw(&mut self, text: &str) {
        self.stdout.push_str(text);
    }

    fn stderr_raw(&mut self, text: &str) {
        self.stderr.push_str(text);
    }

    fn warning_line(&mut self, text: &str) {
        self.warnings.push(text.to_string());
    }

    fn error_line(&mut self, text: &str) {
        self.errors.push(text.to_string());
    }

    fn note_line(&mut self, text: &str) {
        self.notes.push(text.to_string());
    }

    fn note_always_line(&mut self, text: &str) {
        self.notes.push(text.to_string());
    }

    fn unprintable_line(&mut self, text: &str) {
        self.notes.push(text.to_string());
    }

    fn value_line(&mut self, _counter: usize, value: &str) {
        self.value = Some(value.to_string());
    }

    fn probe_value_line(&mut self, value: &str) {
        self.stdout.push_str(value);
        self.stdout.push('\n');
    }

    fn plain_diagnostic_line(&mut self, text: &str) {
        if let Some(last) = self.warnings.last_mut() {
            last.push('\n');
            last.push_str(text);
        } else {
            self.warnings.push(text.to_string());
        }
    }

    fn code_source(&mut self, lang: &str, code: &str) {
        self.sources.push((lang.to_string(), code.to_string()));
    }

    fn clear_screen(&mut self) {}
}

pub struct Ui {
    pub color: bool,
    /// Whether stdout is an interactive terminal that can consume terminal
    /// control sequences. OSC 8 is ignored by terminals that do not implement
    /// hyperlinks, while the linked URL remains visible as ordinary text.
    pub hyperlinks: bool,
    pub language: Language,
}

/// Startup banner, slant style. Kept under 60 columns so it survives
/// narrow terminals without wrapping.
const BANNER: &str = r#"   ______          _____    __  __    ______    __     __
  / ____/         / ___/   / / / /   / ____/   / /    / /
 / /      _____   \__ \   / /_/ /   / __/     / /    / /
/ /___   /_____/ ___/ /  / __  /   / /___    / /___ / /___
\____/          /____/  /_/ /_/   /_____/   /_____//_____/
"#;

impl Ui {
    pub fn text(&self, key: &str) -> String {
        crate::i18n::text_for(self.language, key)
    }

    pub fn text_with(&self, key: &str, values: &[(&'static str, String)]) -> String {
        crate::i18n::text_with_for(self.language, key, values)
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    /// The startup ASCII art, colored when the terminal is.
    pub fn banner(&self) -> String {
        self.paint("1;36", BANNER)
    }

    /// The plain `In [n]:` prompt label, without the trailing space or color;
    /// reedline draws it and supplies both. Single source of truth for the
    /// prompt text, shared with [`Ui::prompt_width`].
    pub fn prompt_label(n: usize) -> String {
        format!("In [{n}]:")
    }

    /// Printable width of the full prompt (`In [n]: `, label plus its trailing
    /// space) — the column where the user's code starts, and the width the
    /// continuation-line indicator is padded to.
    pub fn prompt_width(n: usize) -> usize {
        Self::prompt_label(n).len() + 1
    }

    pub fn out_label(&self, n: usize) -> String {
        self.paint("1;31", &format!("Out[{n}]: "))
    }

    /// Marker shown only when c-shell, rather than the C program, has to end
    /// a partial terminal line before printing diagnostics, a value or prompt.
    pub fn inserted_newline_marker(&self) -> String {
        self.dim("↵")
    }

    pub fn err(&self, s: &str) -> String {
        self.paint("31", s)
    }

    pub fn warn(&self, s: &str) -> String {
        self.paint("33", s)
    }

    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    /// Make a visible URL clickable in terminals that implement OSC 8.
    ///
    /// Keeping the URL itself as the label means transcripts and terminals
    /// without hyperlink support still expose a useful address.
    pub fn hyperlink(&self, url: &str) -> String {
        if self.hyperlinks {
            format!("\x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\")
        } else {
            url.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::i18n::Language;

    use super::Ui;

    #[test]
    fn hyperlinks_keep_the_url_visible_in_both_rendering_modes() {
        let url = "https://en.cppreference.com/c/header/stdio";
        let plain = Ui {
            color: false,
            hyperlinks: false,
            language: Language::English,
        };
        assert_eq!(plain.hyperlink(url), url);

        let interactive = Ui {
            color: false,
            hyperlinks: true,
            language: Language::English,
        };
        assert_eq!(
            interactive.hyperlink(url),
            format!("\x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\")
        );
    }
}
