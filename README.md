<h1 align="center">c-shell</h1>

<p align="center">
  English
  ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <strong>A compiler-backed interactive shell for C.</strong>
  <br>
  Explore syntax, types, diagnostics, and implementation behavior without writing a temporary <code>main</code>.
</p>

<p align="center">
  <a href="https://crates.io/crates/c-shell"><img alt="crates.io version" src="https://img.shields.io/crates/v/c-shell?style=flat-square&logo=rust&label=crates.io"></a>
  <a href="https://github.com/ChenZhongPu/C-Shell/actions/workflows/ci.yml"><img alt="CI status" src="https://img.shields.io/github/actions/workflow/status/ChenZhongPu/C-Shell/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust 1.96 or newer" src="https://img.shields.io/badge/Rust-1.96%2B-000000?style=flat-square&logo=rust"></a>
  <a href="https://github.com/ChenZhongPu/C-Shell/releases"><img alt="Linux, macOS, and Windows" src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-4C566A?style=flat-square"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-2F80ED?style=flat-square"></a>
</p>

<p align="center">
  <a href="#try-it">Try it</a>
  ·
  <a href="#installation">Installation</a>
  ·
  <a href="#usage--commands">Usage</a>
  ·
  <a href="examples/notebook-tour.ipynb">Notebook Demo</a>
  ·
  <a href="PERFORMANCE.md">Performance</a>
  ·
  <a href="#architecture--modes">Architecture &amp; Docs</a>
</p>

<p align="center">
  <img src="demo.gif" alt="c-shell interactive session demo" width="900">
</p>

> [!WARNING]
> This project is a REPL for the C programming language. It is unrelated to
> [C shell (`csh`)](https://en.wikipedia.org/wiki/C_shell), the Unix shell.

## Try it

Start `c-shell` and type C directly at the prompt:

```text
c-shell 0.7.2  ·  gcc (GCC) 16.1.1 (default std gnu23)
In [1]: int x = 41;
In [2]: x + 1
Out[2]: 42
In [3]: 3 / 2
Out[3]: 1
In [4]: 3.0 / 2
Out[4]: 1.5
In [5]: -1 > 0u
<input>:1:4: warning: comparison of integer expressions of different signedness
    1 | -1 > 0u
      |    ^
Out[5]: 1
```

## Highlights

- **Dual-backend architecture.** Default **Replay** mode uses
  [FTLC](https://github.com/rysana-os/ftlc) (recommended), LLVM/Apple Clang, or
  GNU GCC (WinLibs on Windows); opt-in `--resident` **Persistent state** mode
  uses LLVM `clang-repl` for millisecond incremental JIT evaluation — always
  real toolchains, never an interpreter approximation.
- **Stateful C sessions.** Declarations, statements, functions, and types carry
  forward while preserving real C scope rules (shadowing on local rebinds,
  in-place file-scope replacement).
- **Rich value & type inspection.** Automatic printing for scalars, strings,
  arrays, structs, and `u8"..."` literals, plus `%type`, `%bits`/`%Bits`,
  `%utf8`/`%utf16`/`%utf32`, `%where`, `%check`, `%time`, and `%timeit`.
- **Interactive terminal, local browser UI & C Notebooks, or batch.** Syntax
  highlighting, Tab completion, smart multi-line continuation, `--web` local
  browser workbench (PTY terminal + Jupyter-compatible `.ipynb` C Notebook with
  CodeMirror 6, file tree, checkpoints, `.c` export, and Light/Dark/System
  themes — see **[examples/notebook-tour.ipynb](examples/notebook-tour.ipynb)**),
  `-e` scripting, and piped/redirected input.
- **Cross-platform capability probing.** Automatically discovers `ftlc` →
  `clang` → `gcc` on Linux, macOS, and Windows by trial compilation rather than
  guessing from executable names.

## Installation

Requires a Rust toolchain to build and, at runtime, one of the three supported
compilers: **[FTLC](https://github.com/rysana-os/ftlc) (recommended)**, Clang
(LLVM or Apple Clang), or GNU GCC. Other compilers are outside the supported
compatibility surface.

> [!TIP]
> **Which backend should you choose?**
> - **Default replay mode (full features) — FTLC recommended:** supports
>   `%check`, VLAs, `scanf`/stdin tape, and file/process I/O, while FTLC's
>   single-process build cuts replay latency roughly in half (~30 ms vs. ~60 ms
>   for GCC/Clang), defaults to C23 (`gnu23`), and bundles its own runtime/math
>   library (no MinGW setup needed on Windows). `c-shell` auto-selects `ftlc`
>   when on `PATH` and falls back to `clang` or `gcc`.
> - **Lowest latency & persistent state — `--resident` (`clang-repl`):** runs
>   incremental steps in **~3 ms** (~10× faster than FTLC replay) and avoids
>   re-executing heavy loops, at the tradeoff of requiring LLVM `clang-repl`
>   (no fallback) and disabling `%check`, VLAs, and non-output I/O.

### 1. Install a C compiler

**Recommended — FTLC** (Linux, macOS on Apple Silicon, Windows x64):

```sh
# Linux / macOS
curl -fsSL https://ftlc.sh | bash
export PATH="$HOME/.ftlc/bin:$PATH"   # add to your shell profile
```

```powershell
# Windows (PowerShell) — installs to %LOCALAPPDATA%\ftlc\bin and updates PATH
irm https://ftlc.sh/install.ps1 | iex
```

**Fallback alternatives — Clang or GCC:**
- **Linux / macOS:** install `clang` or `gcc` via your package manager or Xcode
  Command Line Tools.
- **Windows:** install WinLibs GCC (or another MinGW-w64 GCC/Clang) and put its
  `bin` directory on `PATH`. MSVC (`cl.exe`) and `clang-cl` are not supported.

**Optional — LLVM `clang-repl` (for `--resident` persistent-state mode):**
- **Linux:** install `clang` / `clang-tools` (LLVM 18+ ships `clang-repl`).
- **macOS:** `brew install llvm` (Xcode Command Line Tools omits `clang-repl`;
  put Homebrew LLVM's `bin` on `PATH` or pass `--cc /path/to/clang-repl`).
- **Windows:** install `mingw-w64-clang-x86_64-clang` via MSYS2 CLANG64
  (bundles `clang-repl.exe` with C standard headers) and add
  `C:\msys64\clang64\bin` to `PATH`; or use an official LLVM release alongside
  Visual Studio Build Tools / Windows SDK (`llvm-mingw` does not ship
  `clang-repl.exe`).

### 2. Install c-shell

```sh
cargo install c-shell          # from crates.io
# or from a local checkout:
cargo install --path .
```

### Startup & compiler selection

With `--cc`, only that compiler is tried. Otherwise `c-shell` checks `$CC`,
then `PATH` in cross-platform order: **`ftlc` → `clang` → `gcc`** (with `.exe`
also tried on Windows). `--cc` and `$CC` must name a single executable or path,
not a command with flags.

```sh
c-shell                              # auto-detect: ftlc (default) → clang → gcc
c-shell --cc clang --std c23         # request compiler and language standard
c-shell --timeout 30                 # deadline for each compile and program run
c-shell --lang zh                    # force Chinese UI (use en for English)
c-shell --resident                   # persistent state via clang-repl (no fallback)
c-shell --web                        # local browser terminal + C Notebook (auto-uses clang-repl)
c-shell --web --no-open              # print its local URL without opening it
c-shell -e 'sizeof(long)'            # evaluate and exit (bare value on stdout)
c-shell < demo.csh                   # run a multi-line transcript from stdin
```

## Usage & Commands

| Input | Behavior |
| --- | --- |
| `x + 1` | evaluated, value printed as `Out[n]` |
| `x + 1;` | trailing `;` runs silently (as in IPython) |
| `int x = 41;` | declaration, visible to later inputs |
| `int f(int a) { ... }` | function definition, hoisted to file scope |
| `int main() { ... }` | rejected with guidance (`c-shell` supplies `main`) |
| `#include <time.h>` | hoisted to file scope |

Common standard headers (`stdio`, `stdlib`, `string`, `math`, `stdbool`,
`stdint`, `inttypes`, `stddef`, `limits`, `float`, `ctype`, `stdarg`, `time`,
`wchar`, plus `<uchar.h>` when available) are pre-included automatically.

### Magic commands

| Command | Summary |
| --- | --- |
| `%help [--verbose]` | show commands (`--verbose` adds usage notes) |
| `%quit` / `%exit` / `%clear` / `%reset` | exit, clear screen, or reset session |
| `%src [--raw]` / `%header` / `%edit [n]` | inspect generated C, pre-included headers, or re-edit `In[n]` |
| `%type <expr>` | query expression type via `_Generic` without evaluating it |
| `%bits <expr>` / `%Bits <expr>` | inspect scalar object representation & IEEE-754 fields |
| `%utf8` / `%utf16` / `%utf32 [-n N] <expr>` | strictly decode Unicode code units |
| `%where <ident>` | look up ISO C89–C23 standard header & availability |
| `%check [--address \| --undefined] <code>` | run ASan/UBSan checks in replay mode (FTLC: UBSan) |
| `%time <code>` / `%timeit <code>` | measure single execution or auto-ranged loop benchmark |
| `%cc [path]` / `%std [std \| default]` | show or switch compiler / C standard |

See **[COMMANDS.md](COMMANDS.md)** for full examples of every command,
multi-line continuation, local shadowing / file-scope redefinition, Tab
completion, and `--web` browser terminal details.

## Architecture & Modes

<p align="center">
  <img src="c-shell.svg" alt="c-shell architecture: Compiler Backend (Replay) and Incremental Backend (Clang-Repl Persistent state)" width="460">
</p>

`c-shell` keeps one interactive frontend (highlighting, auto-pairing/alignment,
completion, history, `%type`/`%bits`/`%utf8`/`%where`) on top of two backends:

| Mode | Flag | Backend | Behavior |
| --- | --- | --- | --- |
| **Replay** (default) | *(none)* | `ftlc` → `clang` → `gcc` | Recompiles the full session per turn; supports `%check`, VLAs, and recorded stdin replay |
| **Persistent state** | `--resident` | LLVM `clang-repl` (no fallback) | Loads headers once (~33 ms cold first turn) and JITs incremental steps (~3 ms) in one process; errors immediately if `clang-repl` is missing (`%check`, VLAs, and non-output side effects disabled) |

### Documentation

| Document | Contents |
| --- | --- |
| **[examples/notebook-tour.ipynb](examples/notebook-tour.ipynb)** | Pre-executed C Notebook tour showcasing expressions, structs/pointers, `%type`, `%bits`, `%utf8`, `%where`, `%timeit`, and `%src` (view directly on GitHub or open in `c-shell --web`) |
| **[COMMANDS.md](COMMANDS.md)** ([中文](COMMANDS.zh-CN.md)) | Full `%` command reference, continuation, rebinding, completion, and `--web` |
| **[PERFORMANCE.md](PERFORMANCE.md)** | 0–1000 statement scaling for Replay (FTLC/GCC/Clang) vs. `--resident` (`clang-repl`), cold-start, heavy-loop & strategy-cache benchmarks |
| **[HOW_IT_WORKS.md](HOW_IT_WORKS.md)** | Replay model, `clang-repl` incremental backend, stdin tape, `_Generic` printing, caching |
| **[LIMITATIONS.md](LIMITATIONS.md)** | Security boundaries, stdin scope, value-printing & resident-mode limits |
| **[DESIGN.md](DESIGN.md)** | Architecture decisions, `clang-repl` design notes, and contributor pitfalls |

## Development

Enable the pre-commit gate (`cargo fmt`, `cargo clippy`, and `cargo test`):

```sh
git config core.hooksPath .githooks
```

`rust-toolchain.toml` pins the Rust version so local and CI Clippy match. UI
translations live in Fluent catalogs under `locales/` (compiler diagnostics and
evaluated program output always pass through unchanged).

## License

MIT
