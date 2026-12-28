# Commands & Interactive Guide

<p>
  English
  ·
  <a href="COMMANDS.zh-CN.md">简体中文</a>
</p>

Detailed reference for `c-shell`'s `%` magic commands, multi-line input,
rebinding rules, editing/completion, and the local browser terminal (`--web`).
For installation and quick start, see [README.md](README.md).

## Magic Commands

`%`-prefixed commands, in the spirit of IPython:

```text
%help      %quit      %clear     %reset     %edit [n]
%src       %header    %where     %type      %bits/%Bits
%utf8      %utf16     %utf32     %time      %timeit
%cc        %std       %check
```

`%help` lists the commands and nothing else, so it stays a one-screen
reference. `%help --verbose` appends usage notes: which inputs are retained,
how continuation and rebinding behave, what the value printer and `%type` /
`%bits` / `%Bits` cover, and how the stdin tape replays.

`%time` executes the specified input once and measures only that input inside
the generated C process; compilation, process startup and retained-session
replay are excluded. `%timeit` follows the IPython model: it automatically
selects a loop count and reports statistics from multiple runs.

`%clear` erases the terminal display and returns the cursor to the top without
changing variables, retained C code or the input counter.

### Runtime checks (`%check`)

`%check` is available only in the default replay mode. In `--resident` mode,
the command is rejected before probing sanitizers or executing any code.

`%check <code>` temporarily compiles and runs an input with the current
toolchain's available AddressSanitizer and/or UndefinedBehaviorSanitizer.
Checks are probed only on request; ordinary evaluation and startup are unchanged.
Use `--address` or `--undefined` to require a particular checker:

```text
In [1]: int x = INT_MAX;
In [2]: %check --undefined x + 1
Runtime check: signed integer overflow.
2147483647 + 1 cannot be represented in type 'int'
In [2]: %check 1 + 2
3
```

Both successful and failed checked inputs are discarded, without consuming an
input number. Existing session code is replayed in the checked process, so a
report may refer to an earlier input rather than the checked expression.
Output is a short explanation without line numbers, temporary paths,
addresses or native stack traces.
Use `%check -- --x` when code starts with `--`.
Check status messages and native sanitizer reports are English-only apart
from the toolchain's own diagnostic language. An unavailable requested
checker produces an error rather than silently running unchecked. Support
depends on the compiler, target and installed runtime; no Clang dependency is
required (FTLC supports `--undefined` / UBSan, while Clang and GCC can provide
both ASan and UBSan). Failed checks set a nonzero exit status in batch mode.

Runtime checks cover only executed paths and supported error classes, and do
not prove that the code is correct. They execute real C code and can cause
external side effects. Leak detection is disabled because allocations in a
replayed learning session are often intentionally still live at process exit.

### UTF-8 literal previews and `%utf8` / `%utf16` / `%utf32`

Direct `u8"..."` literals and bare identifiers explicitly declared as
one-dimensional `char8_t` arrays receive a validated UTF-8 preview:

```text
In [1]: const char8_t smiley[] = u8"\U0001F642";
In [2]: smiley
Out[2]: u8"🙂"
code units: {0xf0, 0x9f, 0x99, 0x82, 0x00}
```

The trailing zero remains visible in `code units` but is omitted from the
quoted text. C23 defines `char8_t` as the same type as `unsigned char`, so the
runtime type system alone cannot distinguish their source spelling. c-shell
therefore requires the explicit `u8` prefix or retained `char8_t[]`
declaration; an ordinary `unsigned char[]`, a pointer, a multidimensional
array, or a more complex expression remains numeric. Invalid or incomplete
UTF-8 also falls back to numeric code units rather than printing replacement
characters.

`%utf8`, `%utf16` and `%utf32` explicitly interpret an integer array or
pointer as Unicode code units:

```text
In [4]: const char8_t *message = u8"A好😀";
In [5]: %utf8 message
encoding: UTF-8
address: 0x55ee74fe4032
text: u8"A好😀"
code units: {0x41, 0xe5, 0xa5, 0xbd, 0xf0, 0x9f, 0x98, 0x80, 0x00}

In [5]: %utf16 u"A\u597D\U0001F600"
encoding: UTF-16
address: 0x55ee74fe4070
text: u"A好😀"
code units: {0x0041, 0x597d, 0xd83d, 0xde00, 0x0000}
```

The default form stops at NUL and reads at most 100 code units. `-n N` reads
exactly `N` units—including embedded zeros—and accepts at most 4096:

```text
In [5]: %utf8 -n 3 (unsigned char[]){'A', 0, 'B'}
encoding: UTF-8
address: 0x7ffd12345678
text: u8"A\0B"
code units: {0x41, 0x00, 0x42}
```

Here `N` counts code units, so it counts bytes for UTF-8, 16-bit units for
UTF-16 and 32-bit units for UTF-32. The pointed-to integer element width must
match the selected encoding. UTF-8 is validated strictly, UTF-16 surrogate
pairs are checked, and UTF-32 accepts only Unicode scalar values; invalid data
is reported at its code-unit index and is never replaced with `U+FFFD`. Because
the command itself supplies the decoding intent, byte buffers do not need a
`char8_t` spelling. Expressions are evaluated once, are not retained and do
not consume an `In[n]` number.

Pointer inspection necessarily reads the addressed memory. The limit bounds
the scan and output but cannot make a dangling, undersized or otherwise
invalid pointer safe; use `-n` only when that many code units are readable.

### `%src` and `%edit`

`%src` defaults to the user-facing program: current file-scope definitions and
retained statements inside a clean `main`, including any rebinding braces, but
without printers or protocol markers. `%src --raw` prints the complete
compiler input with `CS_PRINT`, `_Generic` and marker machinery. Either view is
formatted with `clang-format` when available; formatting is presentation only,
has a three-second deadline, and evaluation still compiles the unformatted
generated source.

In resident mode, these views reconstruct retained inputs rather than the
incremental `clang-repl` step files or a snapshot of live memory. Variable
rebindings are shown as nested scopes. Redefined functions or types may still
appear more than once, and changes made by `%timeit` are not represented.
`--raw` shows the replay backend's generated program, not the resident step
source.

`%edit` copies the most recent C input into the terminal prompt; `%edit 12`
retrieves `In[12]`. Numbered C inputs—including failed compilations and
forgotten pure queries—remain addressable until `%reset`. The command itself
does not compile, submit or consume an input number: it returns to the same
`In[n]` prompt with the selected text pre-filled and the cursor at its end.
Modify it with the normal line-editor keys and press Enter when ready; even
unchanged text is submitted only at that point as a fresh `In[n]`, while the
original numbered input remains unchanged. Ctrl-C or clearing the buffer
cancels naturally. The eventual submitted block enters process-local Up/Down
recall and follows the normal shadowing or file-scope replacement rules.
`%edit` is available only in the interactive REPL.

### `%type`

`%type <expression>` reports the expression type without evaluating that
expression, committing code or consuming an `In[n]` number:

```text
In [1]: const char *message = "hello";
In [2]: %type message
const char *
In [2]: %type 1 + 0.5
double
```

Aggregate categories retain an available name:

```text
In [2]: struct Point { int x, y; } point;
(added at file scope)
In [3]: %type point
Struct Point
In [3]: typedef union { int i; double d; } Value;
(added at file scope)
In [4]: Value value = { 1 };
In [5]: %type value
Union Value
```

The implementation uses C11 `_Generic`, not compiler-specific `typeof`. It
names scalar types and pointers to scalar types. Generic matching sees
compatible expression types rather than source spelling: scalar typedefs and
aliases of named tags are canonicalized, top-level qualifiers are removed by
lvalue conversion, and arrays/functions decay to pointers. Complete named
aggregate definitions visible in the session, plus simple `typedef struct {
... } Name` and `typedef union { ... } Name` forms, are added to each query
dynamically. A typedef of a named tag uses the tag's canonical name; an
anonymous aggregate typedef uses its typedef name. Truly anonymous aggregates
and other types outside the table report `<unrecognized type>`.

### `%bits` and `%Bits`

`%bits <expression>` evaluates a scalar expression exactly once and exposes
the object representation produced by the selected compiler and target:

```text
In [1]: %bits -1
type: int
size: 4 bytes
value: -1
hex: 0xffffffff
binary: 11111111 11111111 11111111 11111111
memory: ff ff ff ff
byte order: little-endian

In [1]: %bits 0.1f
type: float
size: 4 bytes
value: 0.100000001
hex: 0x3dcccccd
binary: 00111101 11001100 11001100 11001101
memory: cd cc cc 3d
byte order: little-endian
sign: 0
exponent: 123 (-4)
fraction: 0x4ccccd
```

`%Bits` runs the same inspection with uppercase hexadecimal digits and
prefixes:

```text
In [1]: %Bits 0.1f
hex: 0X3DCCCCCD
memory: CD CC CC 3D
fraction: 0X4CCCCD
```

Magic command names are case-sensitive: only `%bits` and `%Bits` are
recognized; spellings such as `%BITS` remain invalid. Decimal values, binary
output and labels are identical in both modes.

It supports the standard integer, Boolean, character and floating types,
enums through their compatible integer type, and pointers to scalar types.
The `hex` and `binary` lines use significance order, while `memory` keeps
increasing-address order so endianness is visible directly. On targets with
the usual IEEE-754 binary32/binary64 formats, `float` and `double` also show
their sign, biased and unbiased exponent, and fraction fields. The query does
not retain the expression or consume an `In[n]` number.

### `%where`

`%where <identifier>` looks up the ISO C header, identifier kind, standard
availability, and selected-mode status without compiling or changing the
session:

```text
In [1]: %where gets
name: gets
kind: function
headers:
+-----------+--------------------------------------------+
| header    | documentation                              |
+-----------+--------------------------------------------+
| <stdio.h> | https://en.cppreference.com/c/header/stdio |
+-----------+--------------------------------------------+
signature: char *gets(char *s)
ISO C availability: C89–C99; removed in C11
selected mode: gnu23 (not available as an ISO C library identifier)
auto-included by c-shell: yes (<stdio.h>)
note: deprecated; removed from ISO C in C11 because it cannot perform bounded input
```

The built-in index covers commonly queried portable public names from ISO C89
through C23. It does not infer ownership from whatever headers happen to be
installed, because transitive includes and extensions differ by platform.
Each matching header includes its cppreference URL. Supporting terminals make
the URL clickable through an OSC 8 hyperlink; the complete URL remains visible
in terminals and captured output that do not support it.
POSIX names such as `getline`, compiler/platform extensions, optional
bounds-checking interfaces, and user declarations are deliberately excluded.
A local `man 3` page remains useful for implementation-specific availability,
feature-test macros and additional warnings; for example, `man 3 gets`
explicitly marks `gets` as deprecated.

## Multi-line Input, Headers, and Rebinding

### Continuation rules

A completed interactive `if` uses blank-line confirmation: press Enter on the
empty continuation line to submit it, or type `else` / `else if` there to
continue the same statement. Functions and loops submit directly when their
required closing syntax is entered. A braced `struct`, `union` or `enum`
definition remains open after `}` until its mandatory declaration semicolon is
entered. Control headers with their body on the next line, mandatory
`do ... while`, and conditional preprocessor groups through `#endif` are
accumulated automatically. In redirected or piped input, one-line lookahead
attaches `else` without requiring a blank line.

c-shell generates its own `main` to host session locals and the output
protocol. Pasting a complete program such as `int main() { puts("hi"); }`
therefore produces a direct explanation instead of a compiler redefinition or
GCC nested-function warning: enter the statements from the body directly and
omit the final `return`.

### Pre-included headers and default flags

Common headers (`stdio`, `stdlib`, `string`, `math`, `stdbool`, `stdint`,
`inttypes`, `stddef`, `limits`, `ctype`, `stdarg`, `time`, `wchar`) are
pre-included, so no `#include` is needed for the everyday library. `uchar` is
also pre-included when the compiler can confirm that the host C library
provides it; some macOS SDKs omit that header. `%header` shows the exact
guarded include block. Unix builds with GCC/Clang link `-lm`; FTLC bundles its
own math runtime on every platform, and Windows MinGW math functions come from
the C runtime. All three supported drivers use `-Wall -Wextra`.

### Rebinding declarations and definitions

When a block-scope declaration fails with a compiler redeclaration diagnostic,
c-shell retries it inside a new nested block. If the complete program then
compiles, later inputs remain inside that block and see the shadowing binding:

```text
In [1]: int x = 1;
In [2]: x = 5;
In [3]: int x = 2;
(opened a nested scope to shadow an earlier declaration)
In [4]: x
Out[4]: 2
```

`%src` shows the actual braces; no C declaration is rewritten into an
assignment. Consequently C's own scope rules still apply—for example, in
`int x = x + 1;` the initializer refers to the newly declared `x`, not the
outer one.

A rejected file-scope redefinition is handled differently: c-shell tries the
new function or type in place of each previous non-preprocessor file-scope
input, and commits only the substitution for which the real compiler accepts
the entire session:

```text
In [1]: int f(int n) { return n * 2; }
(added at file scope)
In [2]: f(3)
Out[2]: 6
In [3]: int f(int n) { return n * 3; }
(replaced previous file-scope definition)
In [4]: f(3)
Out[4]: 9
```

The old item is replaced at its original position to preserve declaration
order. A function-shaped input is never retried inside `main`; this prevents
GCC nested-function extensions from creating a session that Clang interprets
differently. `%reset` clears the complete session.

## Editing, Completion, and Language Standard

In interactive terminals, the editor provides C-aware indentation and brace
handling:

- **Auto-paired `{}` and block expansion:** typing `{` in code position (outside
  comments and string/character literals) inserts a matching `}` and places the
  cursor between them; pressing `Enter` between `{` and `}` opens an indented
  block with `}` aligned under the opening line, `Backspace` between `{}`
  removes both braces together, and typing `}` overtypes the auto-inserted
  closing brace (or collapses a trailing blank indented line above it).
- **Automatic alignment:** typing `}` on a blank indented line aligns directly
  under its matching `{` (across plain, `Shift`, and `AltGr` terminal key
  encodings); `case ...:` and `default:` labels automatically dedent to the
  enclosing `switch` level when `:` is typed; `else` aligns to its matching
  `if`; and an Allman-style `{` on the line after an unbraced header aligns
  under that header.

Tab completes `%` commands, C keywords, stdlib staples and retained session
identifiers of at least two characters. When a prefix is ambiguous, Tab opens a
dropdown menu under the cursor listing every candidate, IPython-style; Tab and
the arrow keys move through it and Enter accepts. Up/Down recalls up to 1000
inputs from the current process so multi-line blocks can be recovered, but
nothing is loaded or saved across launches. There is no `%history` or history
file. The separate current-session input archive exists only for direct
`%edit n` lookup and is cleared by `%reset`.

The language standard defaults to **whatever your compiler defaults to**
(`gnu23` for FTLC and GCC 16, `gnu17` for Clang and `clang-repl`; the banner
shows what was detected). Select a supported mode with `--std c17`, or switch
mid-session with `%std c17` / `%std default`. One exception: when the
compiler's default mode cannot compile `_Generic`, c-shell tries `c17` and then
`c11`, and the banner reports an automatic raise. In `--resident` mode, `%cc`
accepts only another working `clang-repl` binary (resetting the session on
switch) and rejects other compilers without clearing state; `%std` restarts
`clang-repl` under the new standard and replays the session journal when
compatible.

Terminal handling is automatic: when stdout is not a terminal (or `TERM=dumb`,
or `NO_COLOR` is set) colors are off; when stdin is not a terminal the banner,
prompts and farewell are suppressed and input is read in batch mode. Interface
language defaults to English and switches to Chinese automatically when the
system UI locale is Chinese (`--lang en` / `--lang zh` overrides detection).

## Local Browser Terminal (`--web`)

`c-shell --web` starts the regular interactive REPL in a pseudo-terminal and
opens an xterm.js terminal in the default browser. Completion, colors,
multi-line editing, Ctrl-C, and program input such as `scanf` therefore follow
the terminal behavior rather than a separate web implementation.

The server always binds a random port on `127.0.0.1`; there is deliberately no
option to listen on a LAN or public address. It also generates a new random
128-bit URL path, accepts WebSocket upgrades only from the exact local page
origin, and serves bundled assets without a CDN. Each browser tab creates an
independent c-shell process. Closing the tab terminates that process; pressing
Ctrl-C in the launching terminal stops the server and its active sessions.

Use `--web --no-open` when you want only the URL. Compiler, standard, timeout,
language and color options are forwarded to every browser session. `--web`
cannot be combined with `--eval`. The random URL is an additional local
safeguard, not a reason to share it with untrusted local processes or users.
