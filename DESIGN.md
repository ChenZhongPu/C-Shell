# c-shell Design Notes

Settled architecture decisions, the one big open problem, and the traps buried
in the code that you must know about before changing it. README is for users;
this file is for whoever develops the tool next.

Status: v0.4.0 working, English/Chinese UI. Supported compilers: FTLC (default
when available), Clang, and GNU GCC across Linux, macOS, and Windows. The
default test run includes unit and end-to-end smoke tests; a real-compiler
performance benchmark is ignored by default. Native CI covers Linux
FTLC/GCC/Clang, macOS Clang and Windows WinLibs GCC; the Windows job also
checks switching compilers. See `.github/workflows/ci.yml` for the exact matrix.
Linux GCC/Clang and macOS test jobs require working ASan and UBSan runtimes;
Linux FTLC requires UBSan.

---

## 1. Current state

| Module | Responsibility |
|---|---|
| `toolchain.rs` | compiler detection (`ftlc` → `clang` → `gcc`), cached capability probing, family flags, default-std detection, `_Generic` and resident shared-library probes |
| `eval.rs` | trial-compile classification/rebinding, compile, run with timeout, crash diagnosis |
| `editor.rs` | reedline integration: syntect highlighting, completion menu, multi-line validation, prompt |
| `main.rs` | CLI, REPL, `-e`, redirected and piped-input modes |
| `web.rs` | local-only Axum/WebSocket server, PTY sessions, bundled browser terminal assets |
| `lex.rs` | byte-level scan: bracket balance, literals/comments, purity and identifier heuristics |
| `errmap.rs` | diagnostic provenance/remapping, scaffolding removal, stale-warning filtering |
| `tests/smoke.rs` | end-to-end tests driving the real binary and compiler |
| `proc.rs` | child deadlines, output capture, request-driven stdin tape transport and timeout-path process-tree cleanup |
| `runtime_checks.rs` | on-demand sanitizer probing, compiler flags and temporary checked execution configuration |
| `magic.rs` | `%` commands, numbered-input lookup and optional `clang-format` presentation |
| `std_index.rs` | curated ISO C89–C23 identifier-to-header and availability metadata for `%where` |
| `codegen.rs` | program assembly, shadowing/replacement variants, `_Generic` runtimes |
| `session.rs` | session state, in-memory stdin tape, shadowing scopes, file-item replacement and completion vocabulary |
| `ui.rs` | terminal styling, startup banner |
| `i18n.rs` | system-locale detection, `--lang` override, and Fluent catalog lookup |

Implemented: expression evaluation with value printing, statements, automatic
file-scope hoisting for functions/`#include`/`typedef`, multi-line input,
syntax highlighting, compiler detection and mid-session switching, warning
pass-through, diagnostic remapping, completion-marker validation, live
terminal output with bounded capture, crash reporting and timeout handling,
one-per-session external-side-effect replay warnings, missing-semicolon repair,
syntax-impossible expression-trial elision, generated-diagnostic sanitizing,
pointer-safe recursive struct printing, request-driven stdin replay,
actionable rejection of user-defined `main`, compiler-validated local
shadowing and file-scope replacement, blank-line
confirmation for a completed interactive `if`, `if`/`else` batch lookahead,
control/do-while/preprocessor continuation, tab completion (magics, C keywords,
retained session names), process-local Up/Down recall and numbered-input
`%edit [n]`, `-e`/redirected/piped-input batch modes,
`%help [--verbose] %quit %clear %reset %src %header %edit %type %bits %Bits
%utf8 %utf16 %utf32 %where %check %time %timeit %cc %std`, deadlines and
timeout-path tree cleanup for compiler/probe/user-program children, cached
compiler capability probes, CI for 4 platform configs, and a tag-triggered release
workflow.

The `--web` mode binds only `127.0.0.1` on an OS-selected port and registers
all HTTP/WebSocket routes below a fresh 128-bit random path. It validates the
exact Host and Origin on every upgrade, applies a restrictive CSP, and embeds
fixed xterm.js assets rather than loading a CDN. Each WebSocket owns one child
invocation of the same c-shell executable through `portable-pty`, so the normal
Reedline terminal path remains authoritative. A watch channel closes active
sessions on server Ctrl-C; socket teardown kills its PTY child.

---

## 2. Settled decisions

**Drive a real compiler; never interpret.** The tool exists to answer "what
does *my* compiler do with this invocation". Integer promotions,
implementation-defined layout, ABI choices and diagnostics must come from the
user's own toolchain. Undefined or unspecified behavior remains undefined or
unspecified: c-shell reports one observation, not a portable guarantee. An
interpreter would still describe the interpreter rather than the selected C
toolchain.

**Use a lexical file-scope heuristic, then classify by trial compilation.**
`eval::looks_file_scope` sends preprocessor directives, typedefs, tag
definitions and function-shaped inputs exclusively to file scope. They are
never demoted into `main`, because GCC nested functions would make an
identical session diverge from Clang. Other inputs never receive file
scope as a fallback, because moving a declaration out of `main` can silently
change shadowing semantics. The compiler arbitrates expression versus
statement; classics like `foo * bar;` follow its current typedef context.

**Do not launch an expression compile that syntax alone disproves.**
`eval::should_try_expr` sends a final code-token `;` directly to `Slot::Stmt`;
`CS_PRINT((input))` cannot accept that token sequence. Inputs ending in `}`
also skip the doomed trial when they are clearly controls/blocks. Ambiguous
`) { ... }` tails retain the trial because a valid compound literal such as
`(int){7}` or `x = (Point){...}` is an expression. This removes one compiler
process from the normal semicolon-terminated path without replacing compiler
classification with a declaration parser. PCH is deliberately not the answer
to this measured bottleneck: process invocation dominates and common-header
parsing is a small minority, so its complexity would optimize the wrong cost.

**Generated diagnostic text is never user source.** `codegen::Program` records
line ranges occupied by retained inputs. `errmap` uses that provenance to keep
new/earlier user excerpts while dropping gutters and diagnostic blocks from
`CS_PRINT`, `_Generic`, marker calls and the generated `main`. It also removes
the statement-fallback parser error at the final input byte when the following
`CS_MARK` expansion is the only source of the named `do` token (and Clang's
equivalent synthetic end-of-expression semicolon error). Real `do` tokens and
semicolon errors before user tokens remain visible.

**The generated `main` is reserved, with an actionable error.** A complete
hello-world program is a likely first input. Compiling another `main` either
produces a redefinition or, in the old fallback path, lets GCC accept a nested
function that is never called while Clang rejects it. The lexical function
recognizer extracts the declarator name before compilation; `main` receives a
short instruction to enter its body statements directly and omit the final
`return`. It consumes an `In[n]` like any rejected input but never enters the
session.

**Accumulate and replay.** Every evaluation rebuilds and reruns the whole
program. Block-scope declarations are ordinary locals in `main`; approved
redeclarations start nested blocks that enclose all later statements. Inputs
classified as file-scope items are emitted above `main`, and approved
redefinitions replace an older item at its original index. There is no
separate symbol table or declaration/initializer state store. The cost (side
effects replay) is the subject of §3.

**Rebinding is an alternate whole-program assembly validated by the
compiler.** After the ordinary assembly fails with a redeclaration-family
diagnostic, a block-scope input is retried inside `{ ... }`; success records
the opening brace and all future statements stay inside it. File-scope input
is instead substituted for each previous non-preprocessor item, newest first,
until the complete program compiles, and the successful item is replaced in
place so declaration order does not move. No declaration-name parser chooses
the winner. Neither form is reversible: the session only moves forward, and
`%reset` is the only escape. This is C shadowing rather than assignment
(`int x = x + 1;` sees the
new `x` in its initializer), and retained earlier calls bind to a replaced
function; both consequences are shown honestly by `%src`.

**Common direct reads use a request-driven, session-local stdin tape.** RUNTIME
wraps `scanf`, `getchar`, `getc(stdin)`, `fgetc(stdin)` and
`fgets(..., stdin)`, emitting `M_STDIN` and `M_STDIN_DONE` around libc calls.
Other file streams keep their native behavior. `LiveFilter` classifies each request as historical (before `M_NEW`)
or current. `proc` gives the child a pipe rather than the real terminal:
historical requests receive `Session::stdin_tape` events, while a current
request polls and records one fresh line. Buffered calls retain empty call
boundaries without consuming another line. Unix nonblocking reads and Windows
console/pipe readiness checks let completion markers and interrupts cancel
pending input. Human wait time resets
the execution deadline. Events attach only after `M_DONE`, are discarded by
`%reset`, stay memory-only, and `%src` exposes only a redacted count.
Functions and loops work because requests are dynamic; a changed request count
marks the run divergent and never falls through to real stdin. The
adapter supplies at most one fresh line per call; it does not cover
`fscanf`, `fread`, raw fd reads, removed wrapper macros, or calls
inside precompiled libraries. Piped-REPL stdin is C source and cannot also be
program input; TTY and `-e` modes can supply current lines.

**Warn once before other known external side effects can enter replay.**
`lex::external_replay_calls` recognizes a conservative list of standard/POSIX
file, input, environment and process APIs while ignoring comments and string
literals; direct `scanf` and `getchar` are removed from that warning.
Stream-taking APIs are still conservatively included. `submit`
prints an English warning before evaluation; the Session flag is set only
after that input completes and is retained, so a failed or crashing attempt
cannot consume the warning. `%reset` starts a fresh warning epoch. This is
mitigation, not safety: wrappers, function pointers and unknown application
APIs remain invisible without interprocedural analysis.

**Forget only bare expressions judged pure.** A bare expression is normally a
question and is forgotten after its value is printed. Bare assignments,
`++`/`--` and calls are retained according to the deliberately conservative
`lex::may_have_side_effects` heuristic. Every successfully evaluated
statement/declaration and file-scope item is retained without purity analysis;
notably, adding a trailing `;` turns an expression into a stored statement.

**Keep recall/editing local and bounded; do not expose or persist history.**
reedline's `FileBackedHistory::new(1000)` is in-memory only (the file-backed
constructor is a different call), giving up to 1000 Up/Down entries for one
process; c-shell never points it at a file and has no history file or
`%history`. `Session::inputs` retains each numbered C input—including failed
attempts and forgotten pure queries—for direct `%edit n` lookup; magic commands
do not enter this archive, and `%reset` clears it. Completion remains
independent, built from static C vocabulary plus identifiers in retained file
items/statements. `Session` keeps no change log at all: it stores what the
program currently is, never how it got there, so there is nothing to reverse
and nothing resembling a transcript.

**`%src` is user-facing by default; scaffolding is opt-in.**
`codegen::build_user_view` emits current file items plus retained statements in
a clean `main`, including open rebinding epochs but excluding headers,
printers and protocol markers. `%src --raw` keeps the complete compiler input
for debugging. Both are presentation-formatted under the existing
three-second `clang-format` deadline.

**`%edit [n]` pre-fills the terminal prompt; it does not submit by itself.**
With no argument it selects the latest input; an argument indexes the current
session's one-based `In[n]` archive. `magic::Action::Prefill` returns a copy to
the interactive loop, which preloads it with `run_edit_commands(InsertString)`
before the next `read_line` — reedline clears the buffer on submit, so the
insert lands in an empty buffer — at the same `In[n]` number. Only the user's later Enter
re-enters the normal submit/evaluate/commit path and receives a fresh number;
even an unchanged buffer is not submitted by `%edit` itself, and the original
archive entry is never mutated. Ctrl-C or an emptied buffer cancels through the
ordinary line-editor path. The submitted block naturally enters process-local
Up/Down recall. Batch and `-e` modes reject a valid prefill request
because they have no interactive edit buffer.

**The language standard follows the compiler's default; `_Generic` is the
capability floor.** The original design forced `-std=c17` and was reversed:
it bought no purity (GCC accepts many GNU extensions without `-pedantic`) and
contradicted the tool's thesis of matching a plain compiler invocation. The
default mode is detected by compiling and running a probe that reports
`__STDC_VERSION__` and `__STRICT_ANSI__`; that run doubles as the
works-at-all self-test. When the default mode cannot compile `_Generic`,
detection tries c17 and then c11 and marks the selected mode as automatic.
The final gate compiles a
representative subset of the value-printer runtime (`inline`, `_Bool` and
`_Generic`) under the selected mode rather than inferring support from a
version string. An unsupported explicit standard is rejected.

**Aggregate printing never implicitly follows a pointer.** Codegen collects
session-visible named structs and simple anonymous struct typedefs, extracts
only conservative plain member declarators, and extends `_Generic` with their
exact types. Known nested structs dispatch recursively; fixed arrays recurse
by `sizeof`, while every pointer member—including `char *`—prints `NULL` or a
`(void *)` address. Thus `p` exposes structure, `p.name` explicitly requests
the existing top-level string behavior, `struct P *ptr` remains an address,
and only `*ptr` expands. Output uses designated-initializer syntax and switches
to indentation for larger/nested values. `_Generic` has no aggregate wildcard,
so its member default accepts an address and prints `<unprintable>` rather than
passing a struct value to `const void *`. Multi-declarators, function-pointer
declarators, bit-fields, flexible arrays, C11 anonymous members and unions use
a labelled object-representation byte dump; guessing a member name would be
worse. Raw-byte fallback is diagnostic, not a claim about an active union
member or initialized padding. This policy removes tool-added dereferences; it
does not make reading an indeterminate pointer/scalar well-defined C.

**Array-ness is decided by the object, not by a declarator.** An array decays
to a pointer before `_Generic` sees it, so the ordinary printer can only
report an address. A bare address is therefore the trigger: `Evaluator::
refine_array` re-runs the same expression through `CS_PRINT_ARRAY<depth>`,
whose generated code compares `&x` with `&x[0]`—equal only for an array—and
otherwise defers to `CS_PRINT`. Element counts come from `sizeof`, so nothing
parses a declaration, and the extra compile is paid only by values that
already printed as an address. Nesting depth cannot be chosen at run time the
way array-ness can, so depth 1 is tried first and a deeper pass runs only when
the elements themselves had no printer; the deeper wrapper repeats the array
test on each element so an array of pointers is never indexed twice. Side-
effecting inputs are excluded, because the refinement replays the session an
extra time. Output is bounded at `CS_ARRAY_LIMIT` elements per dimension, for
struct members too.

**UTF-8 presentation requires explicit source evidence.** C23's `char8_t`
typedef is compatible with `unsigned char`, so `_Generic` cannot distinguish
the spelling after normal conversions. `Session::is_explicit_utf8_array_expr`
therefore recognizes only a complete `u8"..."` literal sequence or a bare
identifier whose latest visible simple declaration spells a one-dimensional
`char8_t` array. Shadowing by an ordinary byte-array declaration cancels the
metadata, and pointers, multidimensional arrays and complex expressions stay
on the numeric path. The specialized C probe copies at most
`CS_ARRAY_LIMIT` raw bytes into the existing marker protocol; Rust parses the
hex payload, removes at most one terminal zero for the text view, validates
the complete UTF-8 sequence and escapes controls and bidirectional/invisible
format characters. Invalid or truncated data falls back to the ordinary
numeric array representation. This keeps all decoding away from
locale-dependent C library functions and never silently substitutes U+FFFD.

**Unicode pointer decoding is explicit and shares one probe.**
`%utf8`/`%utf16`/`%utf32` pass an integer pointer or decayed array through
`CS_PRINT_UNICODE`. `_Generic` selects the helper without evaluating its
controlling expression, `sizeof(*(x))` checks the element width without
evaluation, and the selected function receives `x` once. The default scan
stops at NUL or 100 code units; `-n N` reads exactly `N`, including embedded
zeros, with a 4096-unit ceiling. C uses `memcpy` into `uint16_t`/`uint32_t` so
host endianness is handled without alignment or aliasing assumptions, then
sends normalized code-unit integers, the address and termination status over
`M_UNICODE`. Rust strictly decodes UTF-8, pairs UTF-16 surrogates and rejects
non-scalar UTF-32 values before applying the same control/invisible-character
escaping used by automatic UTF-8 arrays. No replacement character is
invented. The command does not enter the replay journal or consume an input
number. A bound limits work but cannot make an invalid pointer dereference
defined; the separate child process contains a resulting crash.

**`%type` is a portable `_Generic` query, not reflection.** C has no portable
way to stringify an arbitrary type. The generated runtime therefore maps
scalar types and pointers to scalar types to canonical names; the controlling
expression is not evaluated. Compatible-type matching cannot recover typedef
spelling, and normal lvalue/array/function conversions remove top-level
qualifiers and decay arrays/functions to pointers. `_Generic` has no "any
aggregate" wildcard, so `codegen.rs` lexically collects complete named
`struct`/`union` definitions and simple anonymous aggregate typedefs from the
session and adds those exact type spellings to each query. Labels retain the
available canonical name (`Struct Point`, `Union Value`); anonymous aggregate
typedefs use their typedef name, while aliases of named tags resolve to the
tag name because compatible typedef and tag types cannot both appear in one
`_Generic` association list. Truly anonymous aggregates and types outside the
finite table deliberately return `<unrecognized type>` rather than relying on
GCC `typeof`, compiler diagnostic wording or debug-info formats unavailable on
other toolchains.

**`%bits`/`%Bits` report the target's representation, not a language
guarantee.**
The generated `_Generic` dispatch selects a standard scalar helper without
evaluating its controlling expression; only the selected function argument
evaluates the expression, exactly once. That helper prints the value and reads
its temporary parameter through `unsigned char`, which C permits for examining
object representation. Hexadecimal and binary output use significance order,
while the memory line preserves increasing-address order. IEEE-754 field
decoding is enabled only when `<float.h>` describes binary32/binary64
`float`/`double`; `long double` remains a raw representation because its ABI
formats vary substantially.
The two commands share the same probe and differ only in hexadecimal
formatting: `%bits` uses lowercase, while the deliberately case-sensitive
`%Bits` spelling uses uppercase digits and prefixes.

**`%where` uses normative static metadata, not host-header discovery.**
Scanning installed headers would make transitive includes and libc extensions
look portable, and would make answers vary across Linux, macOS and Windows.
`std_index.rs` instead records a curated set of commonly queried public
identifiers from ISO C89 through C23, including introduction/removal revisions
and identifiers intentionally exposed by more than one standard header such as
the `<math.h>`/`<tgmath.h>` names. The selected compiler mode is reported only
as an availability interpretation; it never rewrites the standard answer.
POSIX, implementation extensions, user declarations and the optional
bounds-checking annex stay outside the index.
Host `man 3` pages are useful supporting evidence for local declarations,
feature-test macros and warnings (notably the deprecation and C11 removal of
`gets`), but are not the source of header ownership.

**Diagnostics must be remapped.** The compiler sees a generated file with a
prelude and all earlier inputs above the new text; its line numbers are
meaningless at the prompt. `errmap` rewrites locations attributable to the
newest input (including both GCC/Clang ASCII `|` gutters and FTLC Unicode `│`
gutters) and labels older/scaffolding locations as session context. Internal
`CS_*` macro expansion notes (`in expansion of macro` and `written here, in
macro`) and FTLC's trailing count/`--fix` summary footer are removed while
user-defined macro notes survive. Without that remapping, otherwise-correct
diagnostics point at generated lines the user never typed.

**Successful capability probes are cached, but never trusted indefinitely.**
Cold detection needs several compiler invocations; repeating those on every
launch adds latency without adding information. `toolchain.rs` searches
`--cc`, then `$CC`, then cross-platform PATH candidates `ftlc`, `clang`, `gcc`
(with `.exe` variants on Windows), deduplicating by resolved lookup path rather
than canonicalized target so `ccache`-style multicall symlinks stay distinct.
The `_Generic` gate (`value_printer_ok`) compiles with the full `compile_args`
vector (including FTLC's `--all-warnings`, `-fno-diagnostics-color`, and Unix
`-lm`) so flag incompatibilities fail at detection time instead of on `In [1]`.
Successful results are cached for seven days under a key covering the invoked
path, canonical target metadata, requested standard, resident shared-library
requirement, c-shell version, and relevant environment variables (including
`FTLC_REQUIRE_LEVEL`). Any mismatch, expiry or malformed cache entry falls back
to the real probes; cache I/O is best effort and can never prevent startup.

---

## 3. The open problem: the state model

### Symptom

Accumulate-and-replay replays side effects. Common direct stdin reads consume a
private recorded line tape instead of prompting again, but unsupported input APIs
and file/process writes still repeat, and `%src` is an ever-growing ledger
rather than the current state. Known external APIs trigger a one-time warning,
but that cannot make replay safe. (`rand()` is fine: without
`srand` it is deterministic in C.)

Goal: closer to Python — the session holds *current state*, not a replay
journal, and during normal healthy-runner operation each input executes once.
Crash recovery is necessarily weaker, as described below.

### Why it is hard — two findings

**The chosen compiler-agnostic resident design needs declaration parsing.** A
variable declared in step 1 does not automatically exist in step 2's
translation unit, so the runner must recover its name and type (or depend on a
compiler-specific incremental frontend that already did so). Snapshotting
needs the same knowledge to dump variables. For the portable slot-runner
proposed below, `tree-sitter-c` is therefore on the critical path.

**Arbitrary C state cannot be serialized generically.** Plain scalars and
resource-free arrays/structs can be dumped, but reconstructing `malloc`'d
pointer graphs requires application-specific ownership/type knowledge, and a
`FILE*` has no portable serialized representation. A serializable variable
may also have been computed through an unserializable resource, which forces
either dependency analysis or replay fallback. Python
gets away with it because objects live in a process that never dies — the C
equivalent of Python's model is a resident process, not a snapshot. A
snapshot-only design would therefore support only a restricted subset or
need replay fallback; it is not the state model selected here.

### Survey of existing C REPLs (2026-07)

| Project | Family | Takeaway |
|---|---|---|
| igcc | replay | gcc recompile, output prefix-trimming; same model as us |
| crepl (l-m.dev) | replay | rule buckets + linear undo/redo; picked tcc because its author found the alternatives too slow, illustrating the compiler-fidelity/performance tradeoff |
| c-repl (Evan Martin) | resident | one .so per line, dlopen'd into a child; state shared via the dynamic linker |
| cling / clang-repl | resident (in-process) | incremental TU + ORC JIT, transactional rollback; welded to clang |
| evcxr (Rust) | resident | variables in a `HashMap<String, Box<dyn Any>>`, **moved in and out by parameter passing, no linker involved**; crash loses variables |
| picoc / Ch / CINT | interpreter | rejected (fidelity) |

crepl illustrates the replay tradeoff: it chose tcc to keep repeated builds
fast, which means its answers describe tcc. c-shell's differentiator is the
user-selected compiler, so its long-term performance plan cannot require
replacing that compiler.

### Chosen architecture: journaled resident runner

**Status: implemented as the opt-in `--resident` backend (Unix and Windows).** See
`src/eval/resident.rs` (runner, step assembly, recovery) and `src/decl.rs`
(tree-sitter-c declaration analysis). Deviations from the sketch below:

- tree-sitter finds declarators, classifies inputs and resolves variable references
  in the compiler's preprocessed step source, respecting local scopes and struct
  members. Preprocessing before binding also handles references inside macros.
  This requires a separate compiler invocation before compilation/linking. A variable's
  type is never rebuilt: the declarator's identifier is replaced by `(*cs_pN)`,
  which declares a pointer to exactly that type (`int a[5]` becomes
  `int (*cs_pN)[5]`, `int (*fp)(double)` becomes `int (*(*cs_pN))(double)`).
  `int a[] = {…}` reports its element count back through `M_DIM`.
- Storage is allocated before each initializer runs. References to the declared
  object and earlier declarators use their persistent addresses; the initialized
  value is then copied into that storage. Inferred array bounds use unevaluated
  `sizeof` compound literals, so initializer side effects run only once.
- Each function definition gets a unique symbol (`cs_fn_f_7`) and a macro maps
  `f` to it. Unix loads steps with `RTLD_GLOBAL`; Windows exports those symbols
  and links subsequent steps against the corresponding DLL import libraries.
  Redefinition is therefore just a new binding.
- The runner is `c-shell` itself (`C_SHELL_RUNNER=1`). Unix uses fd 3/4 for
  commands and replies; Windows uses an stdin pipe and a separate named reply
  pipe. Program output keeps the existing marker protocol.
- Replay survives only as recovery: after a crash, timeout or interrupt the
  runner restarts and the journal of successful steps is loaded again.
  Output overflow also rejects the input and restores the journaled state.
- Variable-length arrays are disabled (`-Werror=vla`); a type used by live
  variables or functions cannot be redefined until `%reset`.
- `%type`, `%bits`, `%utf*`, `%time` and `%timeit` are steps too: probes run
  read-only against the live slots and nothing is journaled; `%timeit` passes
  its loop count through the reserved last slot and mutates live state.
- Only output is allowed (`lex::blocked_resident_calls`): input reads and
  calls that change files, processes or the environment are refused before
  compiling. That is what makes journal recovery safe without a stdin tape.
- Changing `%cc` clears the resident session so one session uses one compiler
  and, on Windows, one C runtime. Each Windows step exports a flush helper that
  runs in the same C runtime as the step. Resident detection (`detect_for_resident`)
  skips FTLC (which writes static executables without shared libraries) and
  verifies shared-library linking (`probe_shared_library`) with the exact
  platform flags before accepting a compiler; explicit `--cc ftlc` or `%cc ftlc`
  in resident mode fails cleanly without clearing an active session.
- `%check` is unavailable in resident mode. It is rejected before backend
  detection, because the replay-based instrumented evaluator cannot inspect
  the resident runner's live state.

The key import is evcxr's move: share state by *parameter passing*, not
through the linker. Slots are accessed through typed pointers, with user variable
references rewritten to lvalue dereferences:

```c
CS_EXPORT void cs_step(void **cs_slot) {
    int *cs_p0 = cs_slot[0];
    int (*cs_p1)[5] = cs_slot[1];
    /* Input: x += arr[0]; */
    (*cs_p0) += (*cs_p1)[0];
}
```

```
c-shell (Rust) ──pipe──> runner child (slot table + the user's heap/files)
     │            per input: compile one small TU → dlopen/LoadLibrary → cs_step()
     └── journal (today's session.rs) = crash recovery + %save/%load
```

- Each step exports a c-shell entry symbol and imports no symbols from the
  Rust runner. Windows also exports a CRT flush helper and defined functions;
  later steps link those functions through import libraries.
- `&x` is stable across inputs, and heap allocations can survive in
  the runner process. Per-input
  compilation no longer includes the accumulated statement journal. On
  Windows, every step DLL must share one C runtime; separate runtime
  instances would make allocation and `FILE*` ownership unsafe across DLL
  boundaries. Compilation is still not strictly constant while
  shared declarations and recompiled session function definitions continue
  to grow.
- **Replay is demoted, not deleted: it becomes a best-effort recovery layer.**
  After a runner crash, the journal can reconstruct in-process state, and
  recorded stdin can make prior reads repeatable. It cannot roll back or
  safely reproduce arbitrary external effects such as file writes, network
  operations, time or interactions with other processes; recovery must warn
  about that limitation rather than promise exactly-once execution.
- Redeclaration can become a Python-style rebind (`int x` then `double x` =
  new slot).
- Cost: tree-sitter-c lands on the critical path; the hard 20% is
  constructing the one-more-indirection type spelling for gnarly declarators
  (function pointers, arrays).

Three traps already identified for that design:

1. **Never unload a step library.** String literals live in its `.rodata`,
   and function pointers taken earlier point into old step code; unloading
   dangles them.
2. **`static` locals in session functions split state**: function definitions
   are recompiled into every step TU, so each step gets its own copy. Rare;
   warn when detected.
3. **VLAs cannot persist** (size unknown at compile time — no slot for them);
   block-scope ones that die within a step are unaffected.

Possible staging after the common-read stdin tape: broader stream support
and journal polish → declaration parsing (first used for better
classification, exact aliases and declarator-aware rewrites) → a slot-runner
hot path, feature-gated alongside replay. These remain design proposals.

References: [crepl](https://l-m.dev/cs/crepl/)
([source](https://github.com/l1mey112/crepl)),
[igcc](https://codeberg.org/andybalaam/igcc),
[evcxr HOW_IT_WORKS](https://github.com/evcxr/evcxr/blob/main/evcxr/HOW_IT_WORKS.md),
[c-repl](https://github.com/martine/c-repl), clang-repl (LLVM docs).

---

## 4. Known gaps

- **Limited introspection commands**: `%type` covers scalar expressions and
  session-visible named aggregate categories, and `%bits`/`%Bits` cover scalar
  object representations. The Unicode magics explicitly decode code-unit
  pointers/arrays, and `%where` covers portable ISO C header ownership and
  availability from a static index, but `%layout` (struct
  offsets/padding), `%expand` (preprocessor-only view of a macro), `%asm`,
  exact anonymous-aggregate/type-alias reflection and multi-compiler
  comparison remain open. These, not the REPL loop, are what would set the
  tool apart. A GCC/Clang disagreement can reveal implementation-defined or
  unspecified behavior, undefined behavior, differing extensions/ABIs, or a
  compiler bug; the comparison should report the environment rather than
  claim a single cause.
- No session save/load. `Session` is not serializable yet; adding serde is
  straightforward.
- **No way to remove a retained input short of `%reset`.** Compiler-validated
  rebinding covers the common correction (redeclare, redefine), but removing a
  *specific* retained statement is still uncovered and can block a signature
  change while an older call site survives. A targeted `%drop n` keyed on the
  input number would fit the visible model, at the cost of adding per-input
  change tracking in `session.rs`.
- UI strings are English but scattered across `main.rs` / `magic.rs` /
  `eval.rs` / `toolchain.rs`; centralize before attempting i18n.
- Highlight theme is hardcoded (`base16-ocean.dark`); poor on light terminals.
- Arbitrary token-level line splitting is not inferred. Inputs such as
  `value +` followed by the right operand, or a declaration split after its
  type name, need an explicit trailing `\\`; recognizing every continuation
  point without a C parser would also make intentionally incomplete snippets
  impossible to submit.
- Array printing recovers one and two dimensions. Deeper nesting, and elements
  whose own type has no printer (an array of pointers is the common case),
  render as `<unprintable>` — the run-time array test settles array versus
  pointer, but nesting depth is static and only the build can choose it.
- The value printer handles the standard boolean/integer/real-floating types,
  top-level `char` strings, common object pointers and session-visible named or
  simply-typedef'd structs. Aggregate definitions hidden in headers or lacking
  a reusable spelling, plus complex and `void` expressions, still use the
  silent expression probe and have no `Out[n]`. Rich enum/complex formatting
  and parser-complete declarator support remain absent.
- **Rebinding is scope/replacement, not mutable symbol state.** A local's
  declarator is visible in its own initializer, so `int x = x + 1;` inside a
  shadowing epoch does not read the outer `x`. Replacing a file-scope function
  also makes retained earlier calls resolve to the new body during replay.
- The purity heuristic keeps any expression containing a call, even calls to
  pure functions. (Hardened 2026-07 after a P0: calls disguised as `f/**/()`,
  `(f)()`, `(*fp)()` were misjudged pure and their side effects silently
  dropped from the session. Call detection now runs on code bytes with
  comments invisible; `(` after an identifier, `)` or `]` is a call. Casts
  like `(int)(x)` are indistinguishable without a symbol table and are kept —
  an extra replay is cheap, lost state is not. AST-level judgment arrives
  with tree-sitter in §3's staging.)
- **Type-ahead at a real terminal is dropped between prompts** (pre-existing,
  verified identical before/after the process-isolation work): the line editor
  flushes the tty queue when re-entering raw mode, so a line typed while a
  program is still running is lost. Piped input is unaffected, which is why
  the smoke tests never see it. Fix would mean patching or replacing the
  raw-mode toggle; noted, not urgent.
- **Process containment is not a sandbox.** On Unix each launched process
  group is killed when its run ends; a child that explicitly calls `setsid`
  can still escape. Windows assigns every run to a Job Object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so normal parent exit does not orphan
  ordinary descendants. User code remains unsandboxed and runs with the
  shell's permissions.

---

## 5. Traps in the code (read before changing)

**The `M_VAL` marker must be emitted inside the print helpers**
(`codegen.rs`, `RUNTIME`). An argument is fully evaluated before the call, so
the marker lands after all of the expression's own side effects. Emitting it
at the call site instead files `puts("hi")`'s own output under its return
value (`Out[1]: hi\n3`). This bug was introduced once, while removing the
`_n` bindings.

**A struct member must never call top-level `CS_PRINT`.** Top-level `char *`
means “show this string” and invokes `%s`; inheriting that behavior while
printing `p` silently dereferences every character-pointer member, including
indeterminate ones. Generated formatters use `CS_MEMBER_PTR` for lexically
confirmed pointer declarators and address-based `CS_MEMBER_REF` for values.
The latter's default consumes `&(member)` as `const volatile void *`, so an
unknown nested aggregate is explicit and compile-safe rather than reproducing
the classic `_Generic` default-function type error. Keep aggregate association
macros late-bound: type definitions precede generated printer prototypes and
all exact visible aggregate types must be in the member table.

**Function-shaped input must never fall back into `main`.** gcc accepts nested
functions as an extension even under `-std=c17`; Clang rejects them.
A failed file-scope function that is retried as a statement therefore creates
a tool-induced compiler disagreement. `eval::attempt` now keeps all
file-scope-shaped input exclusively at file scope: a redeclaration may replace
an older item after whole-program validation, but an input that refers to a
`main` local receives the honest file-scope diagnostic on every compiler.

**A user-defined `main` is guidance, not a replacement candidate.** The
runtime's generated `main` owns replay ordering and protocol markers; replacing
it or auto-executing an extracted body would let `return`, `exit` and parameter
semantics bypass those guarantees. `Evaluator::eval` recognizes the declarator
name before `attempt` and returns the stable guidance message without invoking
the compiler.

**Local redeclaration must not fall back to file scope** (`eval.rs`,
`attempt`). It is wider than `main`: moving `int dup = 2;` above `main` would
silently create a global shadowed by the earlier local. A recognized
redeclaration is instead retried in a nested block. The brace is a real
`stmts` entry, all later statements remain inside it, and codegen closes every
open epoch before `return`.

**File-scope replacement stays at the old item's index.** Removing an old
function/type and appending the replacement can break later file items that
relied on its earlier declaration. Candidate programs substitute one item in
place, and `Session::replace_file` overwrites that index rather than removing
and appending. `#include`/`#define` items are deliberately not replacement
candidates.

**Interactive completeness and batch completeness are different policies**
(`editor.rs`). Structural checks cover open brackets/literals, function and
control headers awaiting a body, the mandatory semicolon after a braced
`struct`/`union`/`enum` definition, mandatory `do ... while`, backslash
continuations and conditional preprocessor groups. Only a completed leading
interactive `if` adds blank-line confirmation so it can still receive `else`;
functions and ordinary closed blocks submit immediately. Batch mode instead
holds a complete leading `if` for one physical line of lookahead and submits it
before an unrelated next line. Reusing the
interactive blank-line policy in batch input would accidentally merge the next C
statement into the same input.

**The line editor is reedline, for the IPython-style completion menu.**
rustyline's completion is a flat readline list with no floating, selectable
dropdown; that ceiling is why the editor was swapped. Completion becomes
reedline's `IdeMenu` (Tab opens it, Tab/arrows move, Enter accepts);
highlighting, completion and completeness map onto reedline's `Highlighter`,
`Completer` and `Validator` traits; `%edit` preloads via
`run_edit_commands(InsertString)`. Reedline does not expose the live buffer to
`EditMode`, so `CHighlighter` snapshots the buffer and byte cursor before each
key event. `CEditMode` uses that snapshot to insert two-space structural
indentation and dedent a closing `}` on a whitespace-only prefix.
`TrackingMenu` separately exposes completion-menu activation so Enter still
accepts a selected candidate before the indentation handler runs. The
indentation scan preserves comment/literal state across physical lines and
tracks unbraced control headers that enclose braced statements. This remains
cosmetic only: stored statements are re-indented by `Session::indent` and
`%src` reflows through clang-format, so evaluation is unaffected. Reedline
also needs a genuine interactive terminal (it queries cursor position), so the
interactive path cannot be exercised by the piped smoke tests; the
batch/`-e`/pipe paths never touch it.

**The validator must recognize syntax that is balanced but not complete.**
`lex::awaits_body` catches `int fact(int n)`: without it, missing-semicolon
repair turns an Allman-style signature into a forward declaration. Likewise,
`editor::tag_definition_awaits_semicolon` keeps `struct P { int x; }` open after
the balanced closing brace; submitting it immediately would put the required
`;` at a new `In[n]`. The tag check is limited to declaration-shaped prefixes
so `(struct P){1}` remains a complete compound-literal expression and
`struct P f(void) { ... }` remains a complete function definition.

**Diagnostic gutters need source provenance, not just renumbering**
(`Program::session_line_ranges`, `errmap::remap_gutter`). Remapping only the
header leaves gcc excerpts showing generated `CS_PRINT((` / `));` lines under
`<input>:1`. New-input gutters are renumbered, earlier retained-user excerpts
keep their text with generated line numbers blanked, and scaffolding excerpts
plus their caret rows are dropped entirely. Every codegen flavor must maintain
the ranges when its assembly order changes.

**syntect must use `default-fancy`, not the default `default-onig`.** The
latter pulls in oniguruma, a C library — awkward for a tool whose whole
point is driving C compilers, and a needless native build dependency.

**Load `SyntaxSet`/`ThemeSet` exactly once** (`editor.rs` constructor).
Highlighting runs on every keystroke; loading in the callback is visible
input lag.

**Stale warnings must be filtered** (`errmap::only_new`). Every evaluation
recompiles the whole session, so input 2's warning would otherwise reappear
under every later input. gcc's `file: In function 'f':` group banner carries
no line number: hold it back until something under it survives, or it is
left stranded above nothing.

**Macro-argument diagnostics may anchor to the invocation's first line**
(`errmap::remap`, the `wrapped` flag). A preprocessor can attribute a
diagnostic arising inside a multi-line macro invocation to the line of the
macro *name* — for the Expr slot that is the `CS_PRINT((` wrapper line just
above the input, which strict attribution would label `<generated>` and the
warning filter would then silently drop. Wrapper-line anchors are clamped
into the input; nothing but the wrapper lives on those lines, so the clamp
cannot mislabel foreign diagnostics.

**Every compiler, capability probe, generated user program and optional
`clang-format` process goes through the deadline-aware helpers in `proc`.**
The module owns three subtleties that must not be unbundled: (1) the child
gets its own Unix process group, and when the run ends the *group* is killed —
killing only the child leaves forked descendants running and, worse, holding
the output pipe so the reader threads block forever; Windows uses a Job Object
with the same lifetime; (2) when stdin is a
real terminal the child's group must be handed the foreground
(`tcsetpgrp`, both from `pre_exec` and the parent — the double set closes a
race) or any tty read gets the program stopped by SIGTTIN, and SIGTTOU must
be ignored before the parent can take the terminal back; (3) readers drain
into shared buffers and are *abandoned* after a grace period, never joined
unconditionally — a `setsid` escapee can hold both pipes open forever, and
that must cost at most two reader threads, not the REPL. Unix observes normal
exit with `waitid(..., WNOWAIT)`, kills the group while the leader remains
unreaped, then collects its exit status; this avoids targeting a recycled
process-group ID.

**The timeit clock must compile in strict ISO modes without changing feature
macros.** When `CLOCK_MONOTONIC` is visible the runtime uses
`clock_gettime`; strict glibc modes hide that POSIX API, so the generated code
falls back to C11 `timespec_get(TIME_UTC)`. Defining `_POSIX_C_SOURCE` in the
generated preamble would make the timer available but also change the libc
surface observed by user code. Windows retains its `clock()` path.

**Live output filtering must work across arbitrary pipe chunks** (`eval.rs`,
`LiveFilter`). Replay output before `M_NEW`, value bytes after `M_VAL`, and
protocol markers are suppressed; only the newest input's own stdout/stderr is
forwarded. `M_STDIN` is different: stderr occurrences before/after `M_NEW`
become replay/current requests on an mpsc channel and are never rendered.
Every marker parser must retain only a trailing byte sequence that is an actual
marker prefix. Retaining `marker.len() - 1` bytes unconditionally delays short
prompts such as `"name: "` and defeats live interaction before `scanf`.
Because streamed bytes are no longer present in `Outcome::output`, both stream
observers serialize terminal writes through `TerminalVisibility`, which records
the actual last visible byte across interleaved stdout/stderr. If it is not
`\n`, the renderer appends a dim `↵` and a protective newline before warnings,
`Out[n]` or the next prompt. A real program newline has no marker; adding an
extra blank line there would falsely depict two newlines. Batch transcripts
retain the old marker-free deterministic rendering. Capture remains bounded at
`proc::MAX_CAPTURE_BYTES`, but readers must keep draining and discard excess
bytes or the child will deadlock on a full pipe.

**An input must reach `M_DONE` before it is committed** (`codegen.rs`,
`eval.rs`, `main.rs`). Exit status zero is insufficient: `exit(0)`, `_Exit`
or a top-level `return` can terminate before the generated epilogue, and
committing that input would silently prevent every later input from running.
Crashes, timeouts and capture overflow likewise remain uncommitted.
