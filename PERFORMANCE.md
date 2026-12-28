# Evaluation Performance

`c-shell` offers two evaluation backends with distinct latency profiles:

- **Default replay mode (`ftlc` → `clang` → `gcc`)** compiles and runs the
  complete retained C program on every turn. Choosing a single-process compiler
  ([FTLC](https://github.com/rysana-os/ftlc) by default) and caching the
  compiler-confirmed printing strategy keep replay responsive (~30 ms/turn).
- **Persistent-state resident mode (`--resident`, LLVM `clang-repl`)** loads
  the standard-header prelude once at startup (~33 ms cold first turn) and
  JIT-compiles each incremental step inside one live process (~2.4–3.1 ms/turn)
  without re-running earlier statements.

## Replay vs. Resident scaling with retained statements (0–1000)

A common concern with full-program replay is whether compile time degrades as
a session accumulates hundreds of statements (for example, 200 retained
statements), and how much faster `--resident` (`clang-repl`) is on the same
workload. Measured on Linux (`x86_64`) with the release test profile using
`benchmark_replay_scaling` and `benchmark_resident_scaling` (median of 9 runs
after warmup; mixed declarations and arithmetic updates — 75% variable
declarations, 25% updates — followed by evaluating `base + 1`):

| Retained statements (live vars) | Replay FTLC `0.4.28` compile / total (ms) | Replay GCC `16.2.1` compile / total (ms) | Replay Clang `23.1.7` compile / total (ms) | `--resident` `clang-repl 23.1.7` expr / stmt (ms) |
|---:|---:|---:|---:|---:|
| 0 (1) | 30.6 / 26.1 | 46.7 / 57.1 | 61.0 / 57.9 | **3.1 / 2.5** |
| 50 (39) | 25.7 / 31.3 | 46.3 / 56.9 | 66.2 / 67.3 | **3.0 / 2.4** |
| 100 (76) | 30.9 / 31.8 | 55.9 / 51.6 | 61.0 / 57.4 | **2.9 / 2.3** |
| 200 (151) | 26.1 / 31.6 | 51.0 / 56.2 | 66.4 / 66.6 | **3.1 / 2.4** |
| 500 (376) | 30.8 / 36.7 | 56.0 / 56.4 | 56.1 / 61.9 | **3.0 / 2.4** |
| 1000 (751) | 30.8 / 36.9 | 61.1 / 61.8 | 61.6 / 62.4 | **3.0 / 2.4** |

*(Note: In replay mode, `c-shell`'s deadline-aware child-process polling rounds
wait checks to ~5 ms steps, so small differences between adjacent rows and
between isolated `compile_ms` and `total_ms` fall within one poll interval.
Direct compiler invocations without polling measure ~17–23 ms for FTLC,
~43–48 ms for GCC, and ~53–54 ms for Clang from 0 to 200 statements.)*

### Resident (`--resident` / `clang-repl`) startup & heavy-loop follow-up

| Scenario (`benchmark_resident_scaling`, release, Linux `x86_64`) | `--resident` (`clang-repl 23.1.7`) | Replay FTLC `0.4.28` | Replay GCC `16.2.1` | Replay Clang `23.1.7` |
|---|---:|---:|---:|---:|
| Cold first turn (spawn `clang-repl` + load 14-header prelude + `1 + 1`, median of 5) | **33.0 ms** | — | — | — |
| Query `(long long)acc` after a retained 50M-iteration `volatile` sum loop (median of 5) | **3.1 ms** | 51.5 ms | 66.7 ms | 91.9 ms |

Key takeaways:

- **In replay mode, 200 statements add almost no noticeable compile-time
  overhead.** Fixed per-invocation costs (process launch, parsing the
  pre-included standard headers and runtime prelude, and linking) dominate over
  compiling a few hundred lines of ordinary C. Even at 1,000 statements, total
  latency grows only slightly.
- **FTLC cuts replay latency roughly in half** (~30 ms end-to-end vs ~56–67 ms
  for GCC/Clang) because it compiles in a single process without spawning
  separate assemblers or external linkers.
- **`--resident` (`clang-repl`) delivers ~3 ms incremental turns** (~10× faster
  than FTLC replay and ~19–22× faster than GCC/Clang replay) after a single
  ~33 ms startup turn. Because each incremental step binds only the persistent
  variable slots actually referenced by that step (unless an opaque `#`/`##`/
  variadic user macro is defined), turn latency stays flat at **~3.0 ms** even
  with 1,000 retained statements and 751 live variables.
- **Avoids re-executing heavy runtime work:** after a retained 50M-iteration
  loop, `--resident` answers follow-up queries in **3.1 ms** because `acc` is
  already computed in memory, whereas replay mode must re-run the loop on every
  input (51–92 ms). Note that crash/timeout recovery in `--resident` restarts
  `clang-repl` and replays the committed journal (~33 ms + ~2–3 ms per
  committed step).

Run these scaling benchmarks on your machine with:

```sh
# Replay scaling with ftlc on PATH (default)
env -u CC cargo test --release --bin c-shell benchmark_replay_scaling -- --ignored --nocapture
# Replay scaling explicitly against GCC / Clang
CC=gcc cargo test --release --bin c-shell benchmark_replay_scaling -- --ignored --nocapture
CC=clang cargo test --release --bin c-shell benchmark_replay_scaling -- --ignored --nocapture
# Resident (clang-repl) startup, 0–1000 scaling, and heavy-loop follow-up
cargo test --release --bin c-shell benchmark_resident_scaling -- --ignored --nocapture
```

## Strategy-cache measurement (before / after)

Measured on Linux with `cc (GCC) 16.2.1 20260810`, using the Rust debug test
profile. The baseline is v0.3.2 (`487c88d`) with the same measurement harness,
before the strategy cache. Session setup is outside the measured interval.
Each session contains an integer, a pointer and a 2×2 integer array, plus
0/10/100/1000 retained declarations. Each expression is evaluated three
times in one evaluator; the table gives the median wall time, including
source generation, all compilation attempts, process startup and replay.
The first sample is cold; the next two can reuse the strategy. Compiler
startup capability probes are outside the interval.

| Retained extra declarations | Expression | Before (ms) | After (ms) |
|---:|---|---:|---:|
| 0 | `value` | 68.65 | 62.24 |
| 0 | `pointer` | 120.37 | 58.58 |
| 0 | `matrix` | 167.57 | 62.03 |
| 10 | `value` | 68.65 | 67.90 |
| 10 | `pointer` | 136.03 | 52.47 |
| 10 | `matrix` | 182.85 | 68.92 |
| 100 | `value` | 65.95 | 63.38 |
| 100 | `pointer` | 129.49 | 64.89 |
| 100 | `matrix` | 169.77 | 62.97 |
| 1000 | `value` | 70.19 | 68.13 |
| 1000 | `pointer` | 142.81 | 78.81 |
| 1000 | `matrix` | 219.05 | 64.25 |

Wall times vary with the host, toolchain and load; three samples are a small
measurement, not a latency guarantee. Compile counts provide the stable
comparison at every history size:

| Expression | Before, every query | After, first query | After, repeated query |
|---|---:|---:|---:|
| Integer | 1 | 1 | 1 |
| Pointer | 2 | 2 | 1 |
| 2D array | 3 | 3 | 1 |

Run the opt-in benchmark with:

```sh
cargo test --bin c-shell benchmark_evaluation_strategies -- --ignored --nocapture
```

`CC` selects the compiler (unset it with `ftlc` on `PATH` to measure FTLC).
The benchmark prints its version, cold/warm
compile counts and median times. Because FTLC compiles in a single process
without external assembler/linker invocations, installing FTLC as the default
compiler provides an additional per-evaluation speedup on top of strategy
caching. To repeat the historical comparison, apply
only the ignored measurement test and `compile_count` instrumentation to the
baseline; adapt its session setup to that revision's public fields.

## Cache boundaries

- Any retained mutation, local shadowing, file-item replacement, reset or
  attached stdin event changes the session revision. Divergent session clones
  have distinct revisions. Compiler/standard changes clear strategies too.
- The strategy cache holds at most 256 expressions for a revision; timed
  and untimed wrappers have separate keys. A compile failure evicts the
  strategy and retries ordinary classification. Runtime failures are returned
  immediately without retrying execution.
- Explicit includes bypass strategy reuse because external headers can
  change independently. Explicit UTF-8 previews bypass reuse because their
  validity depends on current bytes.
- Identifier and macro reference counts update from changed inputs rather
  than rescanning all history. Completion refreshes after session mutation;
  retained-function purity analysis is reused until file-scope code changes.
- Highlighting retains lexical state across physical lines. Cursor movement
  reparses no lines; an edit reparses only the suffix starting at the first
  changed line.

## Regression coverage

`tests/smoke.rs` counts real compiler invocations and checks invalidation
after shadowing and a standard change. Editor tests verify block-comment
context, zero reparsing on cursor movement and suffix-only reparsing after
an edit. Session tests compare incremental indexes with a fresh scan after
replacement/shadowing and check clone/reset invalidation.

Other end-to-end tests preserve ordinary stderr during runtime checks,
reject `%check` in resident mode, escape value previews without rewriting explicit
output and mix `scanf`/character/line reads with buffering, pushback and EOF.
File-stream reads remain native. A Web PTY test exercises Ctrl-C during editing,
compilation, execution and pending input, followed by continued evaluation,
CRLF terminal input and compiler-descendant cleanup.

CI runs real compilers on Linux (FTLC, GCC, and Clang), macOS (Clang) and Windows
(WinLibs GCC, with a Clang compiler-switch check). Windows execution is verified
by that native CI job, without local Windows cross-compilation.
Linux GCC/Clang and macOS jobs require working ASan and UBSan; Linux FTLC
requires UBSan (FTLC does not implement ASan); Windows runtime-check execution
tests skip if the selected MinGW installation lacks sanitizer runtimes.
