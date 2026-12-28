//! Resident incremental evaluation backend powered by LLVM `clang-repl`.
//!
//! Instead of rebuilding and rerunning the whole session on every input, a
//! long-lived `clang-repl --Xcc=-xc` child process keeps compiled code,
//! types, functions, and heap state alive in memory:
//!
//! * startup loads the standard-header and value-printing prelude once;
//! * each input becomes a small temporary C file loaded via `#include` whose
//!   `__attribute__((constructor))` runs only if parsing/type-checking succeeds;
//! * session variables live in persistent heap slots (`cs_slot[k]`) reached
//!   through typed local pointers (`(*cs_pK)`), preserving dynamic
//!   initializers, `const`, inferred array bounds, pointer addresses, and
//!   shadowing redeclarations;
//! * functions compile under unique symbols (`cs_fn_f_7`) bound via `#define`,
//!   so redefining a function updates later inputs without changing earlier
//!   callers;
//! * a trailing `cs_sync(id);` sentinel on both stdout and stderr bounds every
//!   step deterministically, separating compiler diagnostics from program
//!   output and recovering cleanly from crashes, timeouts, or output overflow
//!   by restarting `clang-repl` and replaying the committed journal.

use super::{Eval, EvalContext, Outcome, describe_abnormal, split_new};
use crate::codegen::{self, ExprWrapper, M_DIM, M_NEW, M_SYNC, Slot};
use crate::decl::{self, Analysis, FileItem, FuncDef, ItemKind, Plan, VarDecl};
use crate::session::Session;
use crate::toolchain::include_directive;
use crate::{errmap, i18n, lex, proc};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

mod bindings;

/// Number of heap slots `cs_slot` holds inside `clang-repl`.
const SLOT_CAP: usize = 1 << 16;

// ---------------------------------------------------------------------------
// Long-lived `clang-repl` process transport
// ---------------------------------------------------------------------------

enum Msg {
    Out(Vec<u8>),
    Err(Vec<u8>),
}

#[derive(Debug)]
enum End {
    Done,
    Exited(Option<ExitStatus>),
    Timeout,
    Interrupted,
}

struct RunResult {
    out: Vec<u8>,
    err: Vec<u8>,
    truncated: bool,
    end: End,
}

struct SyncedRun {
    out_str: String,
    err_str: String,
    truncated: bool,
    end: End,
    duration: Duration,
}

fn describe_end(end: &End, truncated: bool, timeout: Duration) -> Option<String> {
    match end {
        End::Interrupted => Some(i18n::text("program-interrupted")),
        End::Timeout => Some(i18n::text_with(
            "program-killed",
            &[("seconds", timeout.as_secs().to_string())],
        )),
        End::Exited(status) => status
            .as_ref()
            .and_then(describe_abnormal)
            .or_else(|| Some(i18n::text("program-exited-early"))),
        End::Done if truncated => Some(i18n::text_with(
            "program-output-truncated",
            &[("mib", (proc::MAX_CAPTURE_BYTES / (1024 * 1024)).to_string())],
        )),
        End::Done => None,
    }
}

struct ReplProcess {
    child: Child,
    stdin: ChildStdin,
    #[cfg(windows)]
    job: crate::proc::windows::Job,
    rx: Receiver<Msg>,
    next_sync: usize,
}

fn pump<R: Read + Send + 'static>(mut source: R, tx: Sender<Msg>, wrap: fn(Vec<u8>) -> Msg) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match source.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if tx.send(wrap(buffer[..read].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Returns `true` when `haystack` contains `prefix` immediately terminated by
/// `\n` or `\r\n`, ensuring the full sync sentinel line has been consumed from
/// the pipe before `exec()` returns.
fn contains_sync_line(haystack: &[u8], prefix: &[u8]) -> bool {
    if prefix.is_empty() || haystack.len() <= prefix.len() {
        return false;
    }
    haystack.windows(prefix.len()).enumerate().any(|(i, w)| {
        if w != prefix {
            return false;
        }
        let after = i + prefix.len();
        matches!(haystack.get(after), Some(b'\n'))
            || (matches!(haystack.get(after), Some(b'\r'))
                && matches!(haystack.get(after + 1), Some(b'\n')))
    })
}

/// Append `chunk`, keeping at most `MAX_CAPTURE_BYTES`, and report whether a
/// complete `marker` line (`marker + \n` or `marker + \r\n`) has been observed
/// across chunk boundaries.
fn absorb(
    buffer: &mut Vec<u8>,
    chunk: &[u8],
    marker: &[u8],
    seen: &mut bool,
    truncated: &mut bool,
    tail: &mut Vec<u8>,
) {
    let left = proc::MAX_CAPTURE_BYTES.saturating_sub(buffer.len());
    buffer.extend_from_slice(&chunk[..chunk.len().min(left)]);
    *truncated |= chunk.len() > left;
    if !*seen {
        tail.extend_from_slice(chunk);
        *seen = contains_sync_line(tail, marker);
        // Retain up to `marker.len() + 1` bytes so a split across `marker`,
        // `\r`, and `\n` is still matched on the next chunk.
        let keep = tail.len().saturating_sub(marker.len() + 1);
        tail.drain(..keep);
    }
}

fn strip_sync_tail(bytes: &[u8], marker: &[u8]) -> String {
    let end = bytes
        .windows(marker.len())
        .rposition(|w| w == marker)
        .map(|pos| {
            if pos > 0 && bytes[pos - 1] == b'\n' {
                if pos > 1 && bytes[pos - 2] == b'\r' {
                    pos - 2
                } else {
                    pos - 1
                }
            } else {
                pos
            }
        })
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

impl ReplProcess {
    fn spawn(ctx: &EvalContext) -> Result<Self> {
        let prelude_path = ctx.dir.path().join("prelude.h");
        if !prelude_path.exists() {
            std::fs::write(&prelude_path, codegen::resident_prelude(SLOT_CAP))
                .context("cannot write clang-repl prelude")?;
        }

        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Diagnostics::Debug::{
                SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            };
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        }

        let mut command = Command::new(&ctx.tc.path);
        command
            .args(ctx.tc.clang_repl_args())
            .env("LLVM_DISABLE_SYMBOLIZATION", "1")
            .current_dir(ctx.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }

        let mut child = command
            .spawn()
            .with_context(|| format!("cannot start clang-repl ({})", ctx.tc.path.display()))?;
        #[cfg(windows)]
        let job = match proc::windows::Job::attach(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("cannot contain clang-repl process");
            }
        };
        let stdin = child.stdin.take().expect("piped stdin");
        let (tx, rx) = mpsc::channel();
        pump(
            child.stdout.take().expect("piped stdout"),
            tx.clone(),
            Msg::Out,
        );
        pump(child.stderr.take().expect("piped stderr"), tx, Msg::Err);

        let mut repl = Self {
            child,
            stdin,
            #[cfg(windows)]
            job,
            rx,
            next_sync: 1,
        };

        // Load headers, runtime helpers, slot table, `cs_sync`, and signal reset once.
        let init_cmd = include_directive(&prelude_path);
        let init_timeout = ctx.timeout.max(Duration::from_secs(15));
        let init = repl.exec(&init_cmd, init_timeout);
        if !matches!(init.end, End::Done) {
            let err = String::from_utf8_lossy(&init.err);
            let out = String::from_utf8_lossy(&init.out);
            let detail = if !err.trim().is_empty() {
                format!("\n{}", err.trim())
            } else if !out.trim().is_empty() {
                format!("\n{}", out.trim())
            } else {
                String::new()
            };
            bail!(
                "clang-repl failed while loading prelude: {:?}{detail}",
                init.end
            );
        }
        let err = String::from_utf8_lossy(&init.err);
        if err.contains("error:") || err.contains("LLVM ERROR:") {
            bail!("clang-repl failed while loading prelude:\n{}", err.trim());
        }
        Ok(repl)
    }

    fn kill(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGKILL);
        }
        #[cfg(windows)]
        self.job.terminate();
        let _ = self.child.wait();
    }

    fn exec(&mut self, commands: &str, timeout: Duration) -> RunResult {
        proc::install_interrupt_handler();
        let sync_id = self.next_sync;
        self.next_sync += 1;
        let marker = format!("{M_SYNC}{sync_id}");
        let marker_bytes = marker.as_bytes();
        let mut result = RunResult {
            out: Vec::new(),
            err: Vec::new(),
            truncated: false,
            end: End::Done,
        };

        let payload = format!("{commands}\ncs_sync({sync_id});\n");
        if self.stdin.write_all(payload.as_bytes()).is_err() || self.stdin.flush().is_err() {
            result.end = End::Exited(self.child.wait().ok());
            return result;
        }

        let (mut out_done, mut err_done) = (false, false);
        let (mut out_tail, mut err_tail) = (Vec::new(), Vec::new());
        let start = Instant::now();
        loop {
            if proc::interrupted() {
                self.kill();
                result.end = End::Interrupted;
                return result;
            }
            if start.elapsed() >= timeout {
                self.kill();
                result.end = End::Timeout;
                return result;
            }
            match self.rx.recv_timeout(Duration::from_millis(10)) {
                Ok(Msg::Out(chunk)) => absorb(
                    &mut result.out,
                    &chunk,
                    marker_bytes,
                    &mut out_done,
                    &mut result.truncated,
                    &mut out_tail,
                ),
                Ok(Msg::Err(chunk)) => absorb(
                    &mut result.err,
                    &chunk,
                    marker_bytes,
                    &mut err_done,
                    &mut result.truncated,
                    &mut err_tail,
                ),
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        self.drain(&mut result, marker_bytes);
                        result.end = End::Exited(Some(status));
                        return result;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    result.end = End::Exited(self.child.wait().ok());
                    return result;
                }
            }
            if out_done && err_done {
                return result;
            }
        }
    }

    fn drain(&mut self, result: &mut RunResult, marker: &[u8]) {
        let mut done = false;
        let mut tail = Vec::new();
        while let Ok(message) = self.rx.recv_timeout(Duration::from_millis(50)) {
            match message {
                Msg::Out(chunk) => absorb(
                    &mut result.out,
                    &chunk,
                    marker,
                    &mut done,
                    &mut result.truncated,
                    &mut tail,
                ),
                Msg::Err(chunk) => absorb(
                    &mut result.err,
                    &chunk,
                    marker,
                    &mut done,
                    &mut result.truncated,
                    &mut tail,
                ),
            }
        }
    }
}

impl Drop for ReplProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

// ---------------------------------------------------------------------------
// Session state and incremental step generation
// ---------------------------------------------------------------------------

struct Var {
    decl: VarDecl,
    slot: usize,
    /// Element count of an inferred outermost array dimension.
    dim: Option<usize>,
}

struct Func {
    name: String,
    symbol: String,
    proto: String,
    session_file_index: Option<usize>,
}

#[derive(Clone)]
struct JournalEntry {
    path: PathBuf,
    /// Item indices that produced this entry (only populated for pure
    /// file-scope entries that allocate no variable slots or functions).
    item_ids: Vec<usize>,
    /// True when this entry is an aggregate-printer refresh file.
    aggregate_printer: bool,
}

struct TrackedItem {
    id: usize,
    item: FileItem,
    session_file_index: Option<usize>,
}

enum Body<'a> {
    Empty,
    /// A probe: `before`, the user's expression on its own line, `after`.
    Wrapped {
        before: &'a str,
        input: &'a str,
        after: &'a str,
    },
    Vars(&'a [VarDecl]),
    Stmt(&'a str),
    Expr(&'a str, ExprWrapper),
}

struct Assembled {
    step: usize,
    src: String,
    new_start_line: usize,
    new_line_count: usize,
    wrapped: bool,
    bindings: Vec<(String, String)>,
    /// Preprocessor cleanup sent to `clang-repl` if this step fails Sema, since
    /// `#define` directives take effect before Sema rolls back declarations.
    macro_rollback: String,
}

#[derive(Default)]
pub struct Resident {
    repl: Option<ReplProcess>,
    items: Vec<TrackedItem>,
    vars: Vec<Var>,
    /// `(declspec, declarator)` of every variable ever allocated in a slot,
    /// including shadowed bindings whose storage may still be referenced via
    /// live pointers. Keeps their types pinned against unsafe redefinition.
    historical_var_decls: Vec<(String, String)>,
    funcs: Vec<Func>,
    next_slot: usize,
    next_step: usize,
    next_item_id: usize,
    agg_generation: usize,
    journal: Vec<JournalEntry>,
    /// `%time` is running: wrap the input in the single-input timer.
    timed: bool,
}

fn line_of(src: &str) -> usize {
    src.bytes().filter(|byte| *byte == b'\n').count() + 1
}

/// Replacements and additions a successful step makes to the session.
struct Delta {
    remove_item_ids: Vec<usize>,
    replaces_type: bool,
    items: Vec<FileItem>,
    funcs: Vec<(FuncDef, String)>,
    vars: Vec<VarDecl>,
    first_slot: usize,
}

struct StepRun {
    outcome: Outcome,
    path: PathBuf,
    dims: Vec<(usize, usize)>,
}

type Attempt = std::result::Result<StepRun, String>;

impl Resident {
    pub fn new() -> Result<Self> {
        // The `clang-repl` child process starts lazily on the first step.
        Ok(Self::default())
    }

    pub fn reset(&mut self) {
        self.repl = None;
        self.items.clear();
        self.vars.clear();
        self.historical_var_decls.clear();
        self.funcs.clear();
        self.journal.clear();
        self.next_slot = 0;
        self.agg_generation = 0;
    }

    /// Restart `clang-repl` after a `%std` change and replay the committed
    /// journal under the new standard. Returns `true` when existing state
    /// survived; returns `false` (after resetting) if the new standard rejected
    /// a retained step.
    pub fn restart_for_std(&mut self, ctx: &EvalContext) -> bool {
        self.repl = None;
        if self.journal.is_empty() {
            return true;
        }
        let Ok(mut repl) = ReplProcess::spawn(ctx) else {
            self.reset();
            return false;
        };
        if !self.replay_into(&mut repl, &self.journal, ctx.timeout) {
            self.reset();
            return false;
        }
        self.repl = Some(repl);
        true
    }

    fn user_macro_directives(&self) -> Vec<&str> {
        self.items
            .iter()
            .filter(|entry| entry.item.kind == ItemKind::Preproc)
            .map(|entry| entry.item.text.as_str())
            .collect()
    }

    fn type_in_use(&self, tag: &str, skip_id: usize) -> bool {
        let name = tag.rsplit(' ').next().unwrap_or(tag);
        let mentions = |text: &str| lex::identifiers(text).iter().any(|id| id == name);
        self.vars
            .iter()
            .any(|v| mentions(&v.decl.declspec) || mentions(&v.decl.declarator))
            || self
                .historical_var_decls
                .iter()
                .any(|(declspec, declarator)| mentions(declspec) || mentions(declarator))
            || self.funcs.iter().any(|f| mentions(&f.proto))
            || self
                .items
                .iter()
                .any(|entry| entry.id != skip_id && mentions(&entry.item.text))
    }

    /// Old items a new item replaces, or the type name that is still in use.
    /// Returns `(removed_item_ids, replaces_type)`.
    fn replaced_items(
        &self,
        new_items: &[FileItem],
    ) -> std::result::Result<(Vec<usize>, bool), String> {
        let mut remove = Vec::new();
        let mut replaces_type = false;
        for item in new_items {
            for tracked in &self.items {
                let types: Vec<&String> = item
                    .types
                    .iter()
                    .filter(|t| tracked.item.types.contains(t))
                    .collect();
                let macros = item
                    .defines
                    .iter()
                    .any(|d| tracked.item.defines.contains(d));
                if types.is_empty() && !macros {
                    continue;
                }
                if let Some(tag) = types.first()
                    && self.type_in_use(tag, tracked.id)
                {
                    return Err((*tag).clone());
                }
                if !types.is_empty() {
                    replaces_type = true;
                }
                remove.push(tracked.id);
            }
        }
        remove.sort_unstable();
        remove.dedup();
        Ok((remove, replaces_type))
    }

    fn timer_end(&self) -> &'static str {
        if self.timed {
            codegen::TIME_ONCE_END
        } else {
            ""
        }
    }

    fn bind_referenced_vars(
        &self,
        src: &mut String,
        bindings: &mut Vec<(String, String)>,
        expanded_body: &str,
        bind_all_vars: bool,
    ) {
        let referenced: std::collections::HashSet<String> = if bind_all_vars {
            std::collections::HashSet::new()
        } else {
            lex::identifiers(expanded_body).into_iter().collect()
        };
        for var in &self.vars {
            if !bind_all_vars && !referenced.contains(&var.decl.name) {
                continue;
            }
            let pointer = format!("cs_p{}", var.slot);
            src.push_str(&format!(
                "    {} = cs_slot[{}];\n",
                var.decl.pointer_decl(&pointer, var.dim),
                var.slot,
            ));
            bindings.push((pointer, var.decl.name.clone()));
        }
    }

    fn assemble(&self, step: usize, delta: &Delta, body: &Body) -> Assembled {
        let mut src = String::new();
        let mut new_start_line = 1usize;
        let mut new_line_count = 1usize;
        let mut bindings = Vec::new();
        let mut macro_rollback = String::new();
        let macro_directives = self.user_macro_directives();
        let bind_all_vars = bindings::has_opaque_user_macros(&macro_directives);

        // Pre-expand user macros in the step body so we only emit local slot
        // pointers for live variables this step can actually reference.
        let expanded_body_text: Option<String> = match body {
            Body::Empty => None,
            Body::Wrapped { input, .. } | Body::Stmt(input) | Body::Expr(input, _) => {
                Some(bindings::expand_user_macros(input, &macro_directives))
            }
            Body::Vars(vars) => {
                let mut combined = String::new();
                for var in *vars {
                    combined.push_str(&bindings::expand_user_macros(
                        &var.storage_pointer_decl("_"),
                        &macro_directives,
                    ));
                    combined.push('\n');
                    if var.initializer().is_some() {
                        combined.push_str(&bindings::expand_user_macros(
                            &var.init_decl("_"),
                            &macro_directives,
                        ));
                        combined.push('\n');
                    }
                }
                Some(combined)
            }
        };

        for item in &delta.items {
            // Undefine replaced macros cleanly to avoid -Wmacro-redefined warnings.
            for name in &item.defines {
                if let Some(prev) = self
                    .items
                    .iter()
                    .rev()
                    .find(|t| t.item.defines.contains(name))
                {
                    src.push_str(&format!("#undef {name}\n"));
                    macro_rollback.push_str(&format!("#undef {name}\n{}\n", prev.item.text));
                } else {
                    macro_rollback.push_str(&format!("#undef {name}\n"));
                }
            }
            new_start_line = line_of(&src);
            new_line_count = item.text.lines().count().max(1);
            src.push_str(&item.text);
            src.push('\n');
        }

        for (func, symbol) in &delta.funcs {
            if let Some(prev) = self.funcs.iter().find(|f| f.name == func.name) {
                src.push_str(&format!(
                    "#undef {}\n#define {} {symbol}\n",
                    func.name, func.name
                ));
                macro_rollback.push_str(&format!(
                    "#undef {}\n#define {} {}\n",
                    func.name, func.name, prev.symbol
                ));
            } else {
                src.push_str(&format!("#define {} {symbol}\n", func.name));
                macro_rollback.push_str(&format!("#undef {}\n", func.name));
            }
            new_start_line = line_of(&src);
            new_line_count = func.text.lines().count().max(1);
            src.push_str(&func.text);
            src.push('\n');
        }

        let fn_name = format!("cs_step_{step}");
        src.push_str(&format!(
            "\n__attribute__((constructor)) static void {fn_name}(void)\n{{\n"
        ));
        src.push_str("    CS_MARK(CS_M_NEW);\n");

        if let Some(expanded) = expanded_body_text.as_deref() {
            self.bind_referenced_vars(&mut src, &mut bindings, expanded, bind_all_vars);
        }

        let mut wrapped = false;
        match body {
            Body::Empty => {}
            Body::Wrapped { before, after, .. } => {
                let expanded = expanded_body_text.as_deref().unwrap_or("");
                src.push_str(before);
                new_start_line = line_of(&src);
                new_line_count = expanded.lines().count().max(1);
                src.push_str(expanded);
                src.push_str(after);
                wrapped = true;
            }
            Body::Stmt(_) => {
                let expanded = expanded_body_text.as_deref().unwrap_or("");
                if self.timed {
                    src.push_str("    cs_time_once_begin();\n");
                }
                new_start_line = line_of(&src);
                new_line_count = expanded.lines().count().max(1);
                src.push_str(expanded);
                src.push('\n');
                src.push_str(self.timer_end());
            }
            Body::Expr(_, wrapper) => {
                let expanded = expanded_body_text.as_deref().unwrap_or("");
                let (open, close) = codegen::expr_wrapper_parts(*wrapper);
                if self.timed {
                    src.push_str("    cs_time_once_begin();\n");
                }
                src.push_str(open);
                new_start_line = line_of(&src);
                new_line_count = expanded.lines().count().max(1);
                src.push_str(expanded);
                src.push_str(close);
                src.push_str(self.timer_end());
                wrapped = !matches!(wrapper, ExprWrapper::Silent);
            }
            Body::Vars(vars) => {
                new_start_line = line_of(&src);
                if self.timed {
                    src.push_str("    cs_time_once_begin();\n");
                }
                for (offset, var) in vars.iter().enumerate() {
                    let slot = delta.first_slot + offset;
                    let pointer = format!("cs_p{slot}");
                    let storage_decl = bindings::expand_user_macros(
                        &var.storage_pointer_decl(&pointer),
                        &macro_directives,
                    );
                    // Allocate before evaluating the initializer: references
                    // to this object (including &self) must use its final address.
                    // The unreferenced `extern` declaration turns any VLA or
                    // variably-modified session variable into a hard ISO C
                    // constraint error regardless of LLVM version or `-Werror`
                    // flag handling (C99/C11/C17/C23 6.7.6.2p2).
                    src.push_str(&format!(
                        "    {storage_decl};\n    extern __typeof__(*{pointer}) cs_vla_{step}_{slot};\n    cs_slot[{slot}] = malloc(sizeof(*{pointer}));\n    if (!cs_slot[{slot}]) abort();\n    {pointer} = cs_slot[{slot}];\n",
                    ));
                    bindings.push((pointer.clone(), var.name.clone()));
                    if var.initializer().is_some() {
                        let init = format!("cs_init{slot}");
                        let init_decl =
                            bindings::expand_user_macros(&var.init_decl(&init), &macro_directives);
                        src.push_str(&format!(
                            "    {init_decl};\n    memcpy((void *){pointer}, &{init}, sizeof({init}));\n",
                        ));
                    } else {
                        src.push_str(&format!(
                            "    memset((void *){pointer}, 0, sizeof(*{pointer}));\n"
                        ));
                    }
                    if var.dim_insert.is_some() {
                        src.push_str(&format!(
                            "    fputs(CS_M_DIM, stdout); printf(\"{slot}:%zu\\n\", sizeof(*{pointer}) / sizeof((*{pointer})[0]));\n"
                        ));
                    }
                }
                new_line_count = (line_of(&src) - new_start_line).max(1);
                src.push_str(self.timer_end());
            }
        }
        src.push_str("    CS_MARK(CS_M_DONE);\n");
        src.push_str("}\n");

        let src = bindings::rewrite(&src, &fn_name, &bindings);
        Assembled {
            step,
            src,
            new_start_line,
            new_line_count,
            wrapped,
            bindings,
            macro_rollback,
        }
    }

    fn ensure_repl(&mut self, ctx: &EvalContext) -> Result<&mut ReplProcess> {
        if self.repl.is_none() {
            self.repl = Some(ReplProcess::spawn(ctx)?);
        }
        Ok(self.repl.as_mut().expect("repl was just created"))
    }

    fn exec_synced(&mut self, ctx: &EvalContext, cmd: &str) -> Result<SyncedRun> {
        let timeout = ctx.timeout;
        let repl = self.ensure_repl(ctx)?;
        let sync_id_used = repl.next_sync;
        let started = Instant::now();
        let result = repl.exec(cmd, timeout);
        let duration = started.elapsed();
        let sync_marker = format!("{M_SYNC}{sync_id_used}");
        Ok(SyncedRun {
            out_str: strip_sync_tail(&result.out, sync_marker.as_bytes()),
            err_str: strip_sync_tail(&result.err, sync_marker.as_bytes()),
            truncated: result.truncated,
            end: result.end,
            duration,
        })
    }

    fn replay_into(
        &self,
        repl: &mut ReplProcess,
        entries: &[JournalEntry],
        timeout: Duration,
    ) -> bool {
        for entry in entries {
            let cmd = include_directive(&entry.path);
            let res = repl.exec(&cmd, timeout);
            if !matches!(res.end, End::Done) {
                return false;
            }
            if !entry.aggregate_printer {
                let out = String::from_utf8_lossy(&res.out);
                if !out.contains(M_NEW) {
                    return false;
                }
            } else {
                let err = String::from_utf8_lossy(&res.err);
                if err.contains("error:") || err.contains("LLVM ERROR:") {
                    return false;
                }
            }
        }
        true
    }

    /// Restart `clang-repl` and silently replay every journaled step.
    fn recover(&mut self, ctx: &EvalContext) {
        self.repl = None;
        let Ok(mut repl) = ReplProcess::spawn(ctx) else {
            self.reset();
            return;
        };
        if !self.replay_into(&mut repl, &self.journal, ctx.timeout) {
            self.reset();
            return;
        }
        self.repl = Some(repl);
    }

    /// Refresh incremental aggregate printers after new `struct`/`union`/`typedef`
    /// items are committed.
    fn refresh_aggregate_printers(&mut self, ctx: &EvalContext) -> Result<()> {
        let mut type_source = String::new();
        for tracked in &self.items {
            if tracked.item.kind == ItemKind::Type {
                type_source.push_str(&tracked.item.text);
                type_source.push('\n');
            }
        }
        self.agg_generation += 1;
        let gen_id = self.agg_generation;
        let printers = codegen::build_resident_aggregate_printers(&type_source, gen_id);
        if printers.is_empty() {
            return Ok(());
        }
        let path = ctx.dir.path().join(format!("agg_{gen_id}.h"));
        std::fs::write(&path, printers).context("cannot write aggregate printers")?;
        let cmd = include_directive(&path);
        let timeout = ctx.timeout;
        let res = self.ensure_repl(ctx)?.exec(&cmd, timeout);
        let err = String::from_utf8_lossy(&res.err);
        if matches!(res.end, End::Done) && !err.contains("error:") && !err.contains("LLVM ERROR:") {
            self.journal.retain(|entry| !entry.aggregate_printer);
            self.journal.push(JournalEntry {
                path,
                item_ids: Vec::new(),
                aggregate_printer: true,
            });
        }
        Ok(())
    }

    fn remap_diagnostics(
        raw_err: &str,
        ctx: &EvalContext,
        source_path: &Path,
        assembled: &Assembled,
    ) -> String {
        let cleaned = clean_clang_repl_diagnostics(raw_err, ctx.dir.path(), source_path);
        let path_str = source_path.display().to_string();
        let remapped = errmap::remap(
            &cleaned,
            &path_str,
            &assembled.src,
            assembled.new_start_line,
            assembled.new_line_count,
            &[],
            assembled.wrapped,
        );
        let aliases: std::collections::HashMap<_, _> = assembled
            .bindings
            .iter()
            .flat_map(|(pointer, name)| {
                let slot_suffix = pointer.strip_prefix("cs_p").unwrap_or("");
                [
                    (pointer.clone(), name.as_str()),
                    (format!("cs_init{slot_suffix}"), name.as_str()),
                    (
                        format!("cs_vla_{}_{slot_suffix}", assembled.step),
                        name.as_str(),
                    ),
                ]
            })
            .collect();
        let renamed = remapped
            .split_inclusive(|c: char| !c.is_alphanumeric() && c != '_')
            .map(|part| {
                let end = part
                    .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_')
                    .len();
                let (word, punctuation) = part.split_at(end);
                format!(
                    "{}{punctuation}",
                    aliases.get(word).copied().unwrap_or(word)
                )
            })
            .collect::<String>();
        demangle(&renamed)
    }

    /// Execute one assembled step inside `clang-repl`.
    fn step(
        &mut self,
        ctx: &EvalContext,
        delta: &Delta,
        body: &Body,
        slot: Slot,
    ) -> Result<Attempt> {
        if proc::interrupted() {
            return Ok(Err(i18n::text("program-interrupted")));
        }

        // Replacing an unused type requires restarting `clang-repl` without the
        // old type definition because C forbids redefining a tag in the same TU.
        let saved_journal = if delta.replaces_type && !delta.remove_item_ids.is_empty() {
            let backup = self.journal.clone();
            let filtered: Vec<JournalEntry> = self
                .journal
                .iter()
                .filter(|entry| {
                    let replaced_entry = !entry.item_ids.is_empty()
                        && entry
                            .item_ids
                            .iter()
                            .all(|id| delta.remove_item_ids.contains(id));
                    !entry.aggregate_printer && !replaced_entry
                })
                .cloned()
                .collect();
            self.repl = None;
            let mut fresh = ReplProcess::spawn(ctx)?;
            if !self.replay_into(&mut fresh, &filtered, ctx.timeout) {
                self.journal = backup;
                self.recover(ctx);
                return Ok(Err(i18n::text_with(
                    "resident-runner-error",
                    &[(
                        "error",
                        "failed to restart clang-repl for type replacement".to_string(),
                    )],
                )));
            }
            self.repl = Some(fresh);
            Some((backup, filtered))
        } else {
            None
        };

        let number = self.next_step;
        self.next_step += 1;
        let assembled = self.assemble(number, delta, body);
        let source_path = ctx.dir.path().join(format!("step_{number}.c"));
        if let Err(error) = std::fs::write(&source_path, &assembled.src) {
            if let Some((backup, _)) = saved_journal {
                self.journal = backup;
                self.recover(ctx);
            }
            return Ok(Err(i18n::text_with(
                "temp-source-write-error",
                &[("error", error.to_string())],
            )));
        }

        let cmd = include_directive(&source_path);
        let run = self.exec_synced(ctx, &cmd)?;

        // Distinguish compile failure (constructor never emitted M_NEW) from
        // runtime execution (M_NEW seen before exit/completion/truncation).
        let executed = run.out_str.contains(M_NEW) || run.err_str.contains(M_NEW);
        if matches!(run.end, End::Done) && !executed {
            if let Some((backup, _)) = saved_journal {
                self.journal = backup;
                self.recover(ctx);
            } else if !assembled.macro_rollback.is_empty() {
                let rollback_path = ctx.dir.path().join(format!("rollback_{number}.h"));
                if std::fs::write(&rollback_path, &assembled.macro_rollback).is_ok() {
                    let rollback_cmd = include_directive(&rollback_path);
                    let _ = self.ensure_repl(ctx)?.exec(&rollback_cmd, ctx.timeout);
                } else {
                    self.recover(ctx);
                }
            }
            let diag = Self::remap_diagnostics(&run.err_str, ctx, &source_path, &assembled);
            return Ok(Err(errmap::drop_stale_warnings(&diag)));
        }

        let (raw_warnings, runtime_err_slice) = match run.err_str.find(M_NEW) {
            Some(pos) => (&run.err_str[..pos], &run.err_str[pos..]),
            None => (run.err_str.as_str(), ""),
        };
        let warnings = if raw_warnings.trim().is_empty() {
            String::new()
        } else {
            errmap::only_new(&Self::remap_diagnostics(
                raw_warnings,
                ctx,
                &source_path,
                &assembled,
            ))
        };

        let out_parts = split_new(&run.out_str, true);
        let err_parts = split_new(runtime_err_slice, false);
        let (output, dims) = take_dims(&out_parts.output);
        let timed_duration = out_parts.time_ns.map(Duration::from_nanos);

        let abnormal = describe_end(&run.end, run.truncated, ctx.timeout);
        if abnormal.is_some() {
            if let Some((backup, _)) = saved_journal {
                self.journal = backup;
            }
            self.recover(ctx);
        } else if let Some((_, filtered)) = saved_journal {
            self.journal = filtered;
        }

        let mut outcome = Outcome::new(slot, timed_duration.unwrap_or(run.duration));
        outcome.output = output;
        outcome.value = out_parts
            .value
            .filter(|_| abnormal.is_none() && slot == Slot::Expr);
        outcome.errors = err_parts.output;
        outcome.warnings = warnings;
        outcome.abnormal = abnormal;
        outcome.timed_duration = timed_duration;
        Ok(Ok(StepRun {
            outcome,
            path: source_path,
            dims,
        }))
    }

    fn commit(
        &mut self,
        ctx: &EvalContext,
        delta: Delta,
        run: &StepRun,
        session_file_index: Option<usize>,
        journal: bool,
    ) -> Result<()> {
        self.items
            .retain(|entry| !delta.remove_item_ids.contains(&entry.id));
        let mut added_type = delta.replaces_type;
        let pure_items = delta.vars.is_empty() && delta.funcs.is_empty();
        let mut entry_item_ids = Vec::new();
        for item in delta.items {
            if item.kind == ItemKind::Type {
                added_type = true;
            }
            let id = self.next_item_id;
            self.next_item_id += 1;
            if pure_items {
                entry_item_ids.push(id);
            }
            self.items.push(TrackedItem {
                id,
                item,
                session_file_index,
            });
        }
        for (func, symbol) in delta.funcs {
            self.funcs.retain(|f| f.name != func.name);
            self.funcs.push(Func {
                name: func.name,
                symbol,
                proto: func.proto,
                session_file_index,
            });
        }
        for (offset, decl) in delta.vars.into_iter().enumerate() {
            let slot = delta.first_slot + offset;
            self.historical_var_decls
                .push((decl.declspec.clone(), decl.declarator.clone()));
            self.vars.retain(|v| v.decl.name != decl.name);
            let dim = run
                .dims
                .iter()
                .find(|(s, _)| *s == slot)
                .map(|(_, count)| *count);
            self.vars.push(Var { decl, slot, dim });
        }
        if journal {
            self.journal.push(JournalEntry {
                path: run.path.clone(),
                item_ids: entry_item_ids,
                aggregate_printer: false,
            });
        }
        if added_type {
            self.refresh_aggregate_printers(ctx)?;
        }
        Ok(())
    }

    /// Resident mode only allows output: calls that read input or change
    /// files, processes or the environment are refused before compiling, so
    /// replaying the journal after a crash can only repeat (hidden) output.
    fn forbidden(input: &str) -> Option<String> {
        let calls = lex::blocked_resident_calls(input);
        (!calls.is_empty()).then(|| {
            let calls = calls
                .iter()
                .map(|name| format!("{name}()"))
                .collect::<Vec<_>>()
                .join(", ");
            i18n::text_with("resident-side-effects", &[("calls", calls)])
        })
    }

    fn empty_delta(&self) -> Delta {
        Delta {
            remove_item_ids: Vec::new(),
            replaces_type: false,
            items: Vec::new(),
            funcs: Vec::new(),
            vars: Vec::new(),
            first_slot: self.next_slot,
        }
    }

    /// `%type`, `%bits`, `%utf*`: evaluate a read-only probe against the live
    /// state. Nothing is committed and nothing is replayed.
    pub fn probe(
        &mut self,
        ctx: &EvalContext,
        session: &Session,
        input: &str,
        probe: &codegen::Probe,
    ) -> Result<Eval> {
        let input = input.trim();
        if let Some(message) = Self::forbidden(input) {
            return Ok(Eval::CompileError(message));
        }
        let (before, after) = codegen::probe_parts(session, input, probe);
        let body = Body::Wrapped {
            before: &before,
            input,
            after: &after,
        };
        match self.attempt(ctx, &body, Slot::Expr)? {
            Ok(run) => Ok(Eval::Done(Box::new(run.outcome))),
            Err(diagnostics) => Ok(Eval::CompileError(diagnostics)),
        }
    }

    /// `%time`: an ordinary evaluation whose newest input is timed in-process.
    pub fn time(&mut self, ctx: &EvalContext, session: &Session, input: &str) -> Result<Eval> {
        self.timed = true;
        let result = self.eval(ctx, session, input);
        self.timed = false;
        result
    }

    /// `%timeit`: define the benchmark function once in `clang-repl`, then
    /// invoke it repeatedly with growing loop counts without recompiling.
    pub fn timeit(&mut self, ctx: &EvalContext, _session: &Session, input: &str) -> Result<Eval> {
        if let Some(message) = Self::forbidden(input) {
            return Ok(Eval::CompileError(message));
        }
        let macro_directives: Vec<String> = self
            .user_macro_directives()
            .into_iter()
            .map(str::to_string)
            .collect();
        let macro_refs: Vec<&str> = macro_directives.iter().map(String::as_str).collect();
        let bind_all_vars = bindings::has_opaque_user_macros(&macro_refs);
        let mut text = input.trim().to_string();
        let mut repaired = false;
        let (fn_name, warnings) = loop {
            let number = self.next_step;
            self.next_step += 1;
            let fn_name = format!("cs_timeit_{number}");
            let check_fn = format!("cs_timeit_check_{number}");
            let expanded = bindings::expand_user_macros(&text, &macro_refs);
            let (before, after) = codegen::timeit_parts(&expanded, "_cs_arg_loops");
            let mut src = format!("void {fn_name}(uint64_t _cs_arg_loops)\n{{\n");
            src.push_str("    CS_MARK(CS_M_NEW);\n");
            let mut bindings = Vec::new();
            self.bind_referenced_vars(&mut src, &mut bindings, &expanded, bind_all_vars);
            src.push_str(&before);
            let new_start_line = line_of(&src);
            let new_line_count = expanded.lines().count().max(1);
            src.push_str(&expanded);
            src.push_str(&after);
            src.push_str("    CS_MARK(CS_M_DONE);\n}\n");
            src.push_str(&format!(
                "__attribute__((constructor)) static void {check_fn}(void) {{ CS_MARK(CS_M_NEW); CS_MARK(CS_M_DONE); }}\n"
            ));
            let src = bindings::rewrite(&src, &fn_name, &bindings);
            let assembled = Assembled {
                step: number,
                src,
                new_start_line,
                new_line_count,
                wrapped: false,
                bindings,
                macro_rollback: String::new(),
            };
            let source_path = ctx.dir.path().join(format!("timeit_{number}.c"));
            if let Err(error) = std::fs::write(&source_path, &assembled.src) {
                return Ok(Eval::CompileError(i18n::text_with(
                    "temp-source-write-error",
                    &[("error", error.to_string())],
                )));
            }
            let cmd = include_directive(&source_path);
            let run = self.exec_synced(ctx, &cmd)?;
            if !matches!(run.end, End::Done) {
                self.recover(ctx);
                let message = match &run.end {
                    End::Interrupted => i18n::text("program-interrupted"),
                    End::Timeout => i18n::text_with(
                        "compiler-timeout",
                        &[("seconds", ctx.timeout.as_secs().to_string())],
                    ),
                    End::Exited(status) => status
                        .as_ref()
                        .and_then(describe_abnormal)
                        .unwrap_or_else(|| i18n::text("program-exited-early")),
                    End::Done => unreachable!(),
                };
                return Ok(Eval::CompileError(message));
            }
            if run.out_str.contains(M_NEW) || run.err_str.contains(M_NEW) {
                let raw_warnings = run.err_str.split(M_NEW).next().unwrap_or("");
                let warnings = if raw_warnings.trim().is_empty() {
                    String::new()
                } else {
                    errmap::only_new(&Self::remap_diagnostics(
                        raw_warnings,
                        ctx,
                        &source_path,
                        &assembled,
                    ))
                };
                break (fn_name, warnings);
            }
            if !repaired && !text.ends_with(';') {
                text.push(';');
                repaired = true;
                continue;
            }
            let diag = Self::remap_diagnostics(&run.err_str, ctx, &source_path, &assembled);
            return Ok(Eval::CompileError(errmap::drop_stale_warnings(&diag)));
        };

        super::timeit_report(ctx.timeout, |count| {
            let cmd = format!("{fn_name}({count}ULL);");
            let run = self.exec_synced(ctx, &cmd)?;
            let out_parts = split_new(&run.out_str, true);
            let err_parts = split_new(&run.err_str, false);
            let abnormal = describe_end(&run.end, run.truncated, ctx.timeout);
            if abnormal.is_some() {
                self.recover(ctx);
            }
            let mut outcome = Outcome::new(Slot::Expr, run.duration);
            outcome.output = out_parts.output;
            outcome.value = out_parts.value.filter(|_| abnormal.is_none());
            outcome.errors = err_parts.output;
            outcome.warnings = warnings.clone();
            outcome.abnormal = abnormal;
            Ok(outcome)
        })
    }

    pub fn eval(&mut self, ctx: &EvalContext, session: &Session, input: &str) -> Result<Eval> {
        let trimmed = input.trim();
        if let Some(message) = Self::forbidden(trimmed) {
            return Ok(Eval::CompileError(message));
        }
        match decl::analyze(trimmed) {
            Analysis::Unsupported(reason) => {
                return Ok(Eval::CompileError(i18n::text_with(
                    "resident-unsupported",
                    &[("reason", reason)],
                )));
            }
            Analysis::Plan(plan) => {
                // The syntax parser has no typedef table: `x * y;` can look
                // like a declaration when x is actually a live variable.
                let expression = !plan.vars.is_empty()
                    && plan
                        .vars
                        .iter()
                        .all(|v| self.vars.iter().any(|old| old.decl.name == v.declspec));
                if !expression {
                    return match self.eval_plan(ctx, session, trimmed, plan)? {
                        Ok(outcome) => Ok(Eval::Done(Box::new(outcome))),
                        Err(diagnostics) => Ok(Eval::CompileError(diagnostics)),
                    };
                }
            }
            Analysis::Statement => {}
        }
        match self.eval_text(ctx, session, trimmed)? {
            Ok(outcome) => Ok(Eval::Done(Box::new(outcome))),
            Err(diagnostics) => Ok(Eval::CompileError(diagnostics)),
        }
    }

    fn eval_plan(
        &mut self,
        ctx: &EvalContext,
        session: &Session,
        input: &str,
        plan: Plan,
    ) -> Result<std::result::Result<Outcome, String>> {
        // Resident rebindings allocate a fresh slot. In the source view,
        // a nested C scope represents that new binding and preserves pointers
        // to earlier objects.
        let source_scoped_rebind = plan
            .vars
            .iter()
            .any(|new| self.vars.iter().any(|old| old.decl.name == new.name));
        let (remove_item_ids, replaces_type) = match self.replaced_items(&plan.items) {
            Ok(res) => res,
            Err(tag) => {
                let name = tag.rsplit(' ').next().unwrap_or(&tag).to_string();
                return Ok(Err(i18n::text_with(
                    "resident-type-in-use",
                    &[("name", name)],
                )));
            }
        };
        if self.next_slot + plan.vars.len() >= SLOT_CAP {
            return Ok(Err(i18n::text("resident-slots-exhausted")));
        }
        let number = self.next_step;
        let funcs: Vec<(FuncDef, String)> = plan
            .funcs
            .iter()
            .map(|f| (f.clone(), format!("cs_fn_{}_{number}", f.name)))
            .collect();
        let slot = if plan.vars.is_empty() {
            Slot::FileScope
        } else {
            Slot::Stmt
        };

        // Keep `Session.file_items` synchronized when a file-scope definition
        // replaces an earlier type, macro, or function so `%src` never emits
        // duplicate definitions.
        let (file_replacement, session_file_index) = if slot == Slot::FileScope {
            let mut replaced_indices: Vec<usize> = self
                .items
                .iter()
                .filter(|t| remove_item_ids.contains(&t.id))
                .filter_map(|t| t.session_file_index)
                .chain(funcs.iter().filter_map(|(f, _)| {
                    self.funcs
                        .iter()
                        .find(|old| old.name == f.name)
                        .and_then(|old| old.session_file_index)
                }))
                .filter(|&idx| idx < session.file_items().len())
                .collect();
            replaced_indices.sort_unstable();
            replaced_indices.dedup();
            match replaced_indices.as_slice() {
                [idx] => (Some(*idx), Some(*idx)),
                [] => (None, Some(session.file_items().len())),
                _ => (None, None),
            }
        } else {
            (None, None)
        };

        let delta = Delta {
            remove_item_ids,
            replaces_type,
            items: plan.items.clone(),
            funcs,
            vars: plan.vars.clone(),
            first_slot: self.next_slot,
        };
        let body = if plan.vars.is_empty() {
            Body::Empty
        } else {
            Body::Vars(&plan.vars)
        };
        let mut run = match self.step(ctx, &delta, &body, slot)? {
            Ok(run) => run,
            Err(diagnostics) => return Ok(Err(diagnostics)),
        };
        if run.outcome.abnormal.is_none() {
            self.next_slot += plan.vars.len();
            self.commit(ctx, delta, &run, session_file_index, true)?;
            run.outcome.source_scoped_rebind = source_scoped_rebind;
            run.outcome.file_replacement = file_replacement;
            if plan.rewritten {
                run.outcome.rewritten = Some(format!("{input};"));
            }
        }
        Ok(Ok(run.outcome))
    }

    /// Run `body` against the current state, committing nothing.
    fn attempt(&mut self, ctx: &EvalContext, body: &Body, slot: Slot) -> Result<Attempt> {
        let delta = self.empty_delta();
        self.step(ctx, &delta, body, slot)
    }

    fn eval_expression(
        &mut self,
        ctx: &EvalContext,
        session: &Session,
        input: &str,
    ) -> Result<Attempt> {
        let impure = session.must_replay(input);
        let mut wrappers = Vec::new();
        if impure && lex::may_be_array_lvalue(input) {
            wrappers.push(ExprWrapper::Lvalue);
        }
        wrappers.push(ExprWrapper::Print);
        let mut failure = String::new();
        for wrapper in wrappers {
            match self.attempt(ctx, &Body::Expr(input, wrapper), Slot::Expr)? {
                Ok(mut run) => {
                    if !impure && run.outcome.abnormal.is_none() {
                        if session.is_explicit_utf8_array_expr(input)
                            && let Ok(mut candidate) = self.attempt(
                                ctx,
                                &Body::Expr(input, ExprWrapper::Utf8Array),
                                Slot::Expr,
                            )?
                            && let Some(rendered) = candidate
                                .outcome
                                .value
                                .as_deref()
                                .and_then(super::render_utf8_payload)
                        {
                            candidate.outcome.value = Some(rendered);
                            return Ok(Ok(candidate));
                        }
                        // A bare address may be a decayed array. Only a pure
                        // expression can safely run again to find out.
                        let addressed = run
                            .outcome
                            .value
                            .as_deref()
                            .is_some_and(|value| value.starts_with("0x"));
                        if addressed {
                            for depth in 1..=codegen::MAX_ARRAY_DEPTH {
                                let Ok(candidate) = self.attempt(
                                    ctx,
                                    &Body::Expr(input, ExprWrapper::Array(depth)),
                                    Slot::Expr,
                                )?
                                else {
                                    break;
                                };
                                let Some(value) = candidate
                                    .outcome
                                    .value
                                    .clone()
                                    .filter(|value| value.starts_with('{'))
                                else {
                                    break;
                                };
                                let unprintable = value.contains(codegen::UNPRINTABLE);
                                run = candidate;
                                if !unprintable {
                                    break;
                                }
                            }
                        }
                    }
                    return Ok(Ok(run));
                }
                Err(diagnostics) => failure = diagnostics,
            }
        }
        // GNU `typeof` rejects bit-fields; a numeric-only wrapper still works.
        if let Ok(run) = self.attempt(ctx, &Body::Expr(input, ExprWrapper::Scalar), Slot::Expr)? {
            return Ok(Ok(run));
        }
        Ok(Err(failure))
    }

    fn eval_once(
        &mut self,
        ctx: &EvalContext,
        session: &Session,
        input: &str,
    ) -> Result<std::result::Result<Outcome, String>> {
        let mut reported = String::new();
        let try_expr = super::should_try_expr(input);
        if try_expr {
            match self.eval_expression(ctx, session, input)? {
                Ok(run) => return Ok(Ok(self.finish(session, input, run))),
                Err(diagnostics) => reported = diagnostics,
            }
        }
        let stmt_diag = match self.attempt(ctx, &Body::Stmt(input), Slot::Stmt)? {
            Ok(run) => return Ok(Ok(self.finish(session, input, run))),
            Err(diagnostics) => diagnostics,
        };
        if try_expr
            && let Ok(mut run) =
                self.attempt(ctx, &Body::Expr(input, ExprWrapper::Silent), Slot::Expr)?
        {
            run.outcome.value = None;
            run.outcome.unprintable = true;
            return Ok(Ok(self.finish(session, input, run)));
        }
        Ok(Err(if stmt_diag.is_empty() {
            reported
        } else {
            stmt_diag
        }))
    }

    /// Statements always change state; an expression only when it might.
    fn finish(&mut self, session: &Session, input: &str, run: StepRun) -> Outcome {
        let journal = run.outcome.abnormal.is_none()
            && (run.outcome.slot == Slot::Stmt || session.must_replay(input));
        if journal {
            self.journal.push(JournalEntry {
                path: run.path,
                item_ids: Vec::new(),
                aggregate_printer: false,
            });
        }
        run.outcome
    }

    fn eval_text(
        &mut self,
        ctx: &EvalContext,
        session: &Session,
        input: &str,
    ) -> Result<std::result::Result<Outcome, String>> {
        let first = match self.eval_once(ctx, session, input)? {
            Ok(outcome) => return Ok(Ok(outcome)),
            Err(diagnostics) => diagnostics,
        };
        if super::is_repairable_missing_semicolon(input) {
            let patched = format!("{input};");
            if let Ok(mut outcome) = self.eval_once(ctx, session, &patched)? {
                outcome.rewritten = Some(patched);
                return Ok(Ok(outcome));
            }
        }
        Ok(Err(first))
    }
}

/// Remove `clang-repl` wrapper chatter (`In file included from <<< inputs >>>`,
/// `input_line_N`, `error: Parsing failed.`) and rewrite references to other
/// temp files in `session_dir` so internal paths never leak to the user.
fn clean_clang_repl_diagnostics(raw: &str, session_dir: &Path, current_source: &Path) -> String {
    let dir_native = session_dir.display().to_string();
    let dir_fwd = dir_native.replace('\\', "/");
    let current_native = current_source.display().to_string();
    let current_fwd = current_native.replace('\\', "/");
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "error: Parsing failed."
            || trimmed.starts_with("In file included from <<< inputs >>>")
            || trimmed.starts_with("In file included from input_line_")
            || trimmed.starts_with("<<< inputs >>>:")
            || trimmed.starts_with("input_line_")
        {
            continue;
        }
        if !line.starts_with(&current_native)
            && !line.starts_with(&current_fwd)
            && let Some(rest) = line
                .strip_prefix(&dir_native)
                .or_else(|| line.strip_prefix(&dir_fwd))
            && let Some(after_sep) = rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\'))
            && let Some((file, loc_and_msg)) = after_sep.split_once(':')
        {
            let tag = if file == "prelude.h" || file.starts_with("agg_") {
                "<generated>"
            } else {
                "<session>"
            };
            out.push_str(tag);
            out.push(':');
            out.push_str(loc_and_msg);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Show the names the user typed instead of generated entry points
/// (`cs_step_7` / `cs_timeit_7` read as `main`, matching replay mode) and
/// function symbols (`cs_fn_add_3` reads as `add`).
fn demangle(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("cs_") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(tail.len());
        let token = &tail[..end];
        let is_step = token
            .strip_prefix("cs_step_")
            .or_else(|| token.strip_prefix("cs_timeit_"))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
        let replacement = if is_step {
            Some("main".to_string())
        } else {
            token
                .strip_prefix("cs_fn_")
                .and_then(|name| name.rsplit_once('_'))
                .filter(|(_, version)| version.bytes().all(|b| b.is_ascii_digit()))
                .map(|(name, _)| name.to_string())
        };
        out.push_str(replacement.as_deref().unwrap_or(token));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Split `slot:count` lines (introduced by [`M_DIM`]) out of program output.
fn take_dims(output: &str) -> (String, Vec<(usize, usize)>) {
    let mut dims = Vec::new();
    let mut clean = String::new();
    let mut rest = output;
    while let Some(at) = rest.find(M_DIM) {
        clean.push_str(&rest[..at]);
        let tail = &rest[at + M_DIM.len()..];
        let end = tail.find('\n').map_or(tail.len(), |i| i + 1);
        if let Some((slot, count)) = tail[..end].trim_end().split_once(':')
            && let (Ok(slot), Ok(count)) = (slot.parse(), count.parse())
        {
            dims.push((slot, count));
        }
        rest = &tail[end..];
    }
    clean.push_str(rest);
    (clean, dims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_are_replaced_by_what_the_user_typed() {
        assert_eq!(
            demangle("<input>: In function ‘cs_step_12’:\n"),
            "<input>: In function ‘main’:\n"
        );
        assert_eq!(
            demangle("<input>: In function ‘cs_timeit_4’:\n"),
            "<input>: In function ‘main’:\n"
        );
        assert_eq!(
            demangle("conflicting types for ‘cs_fn_my_func_3’"),
            "conflicting types for ‘my_func’"
        );
        assert_eq!(demangle("cs_other and cs_step_x"), "cs_other and cs_step_x");
    }

    #[test]
    fn inferred_array_dimensions_are_split_out_of_program_output() {
        let text = format!("before\n{M_DIM}3:12\nafter {M_DIM}7:2\n");
        let (clean, dims) = take_dims(&text);
        assert_eq!(clean, "before\nafter ");
        assert_eq!(dims, vec![(3, 12), (7, 2)]);
    }

    #[test]
    fn output_limit_still_detects_a_split_sync_marker() {
        let mut bytes = vec![b'x'; proc::MAX_CAPTURE_BYTES - 2];
        let marker = format!("{M_SYNC}42");
        let marker_bytes = marker.as_bytes();
        let (mut done, mut truncated) = (false, false);
        let mut tail = Vec::new();
        let mut chunk = vec![b'x'; 16];
        chunk.extend_from_slice(&marker_bytes[..5]);
        absorb(
            &mut bytes,
            &chunk,
            marker_bytes,
            &mut done,
            &mut truncated,
            &mut tail,
        );
        assert!(truncated);
        assert!(!done);
        // Marker bytes without trailing line ending must not finish early.
        absorb(
            &mut bytes,
            &marker_bytes[5..],
            marker_bytes,
            &mut done,
            &mut truncated,
            &mut tail,
        );
        assert!(!done);
        // Split CRLF (`\r` then `\n`) completes the sentinel cleanly.
        absorb(
            &mut bytes,
            b"\r",
            marker_bytes,
            &mut done,
            &mut truncated,
            &mut tail,
        );
        assert!(!done);
        absorb(
            &mut bytes,
            b"\n",
            marker_bytes,
            &mut done,
            &mut truncated,
            &mut tail,
        );
        assert!(done);
        assert_eq!(bytes.len(), proc::MAX_CAPTURE_BYTES);
    }

    #[test]
    fn cleans_clang_repl_wrapper_lines_and_scrubs_other_temp_files() {
        let dir = Path::new("/tmp/cs_test");
        let current = dir.join("step_2.c");
        let raw = "\
In file included from <<< inputs >>>:1:
In file included from input_line_5:1:
/tmp/cs_test/step_2.c:3:5: error: redefinition of 'Q'
/tmp/cs_test/step_0.c:1:8: note: previous definition is here
/tmp/cs_test/prelude.h:10:1: note: expanded from macro
error: Parsing failed.
";
        let cleaned = clean_clang_repl_diagnostics(raw, dir, &current);
        assert!(!cleaned.contains("<<< inputs >>>"), "{cleaned}");
        assert!(!cleaned.contains("input_line_5"), "{cleaned}");
        assert!(!cleaned.contains("Parsing failed"), "{cleaned}");
        assert!(cleaned.contains("/tmp/cs_test/step_2.c:3:5:"), "{cleaned}");
        assert!(cleaned.contains("<session>:1:8: note:"), "{cleaned}");
        assert!(cleaned.contains("<generated>:10:1: note:"), "{cleaned}");
    }
}
