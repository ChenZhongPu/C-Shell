//! Finding a C compiler and speaking its flag dialect.

use anyhow::{Context, Result, bail};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::codegen;
use crate::i18n;
use crate::proc;

/// Deadline for every probe: a compiler that needs longer than this to
/// answer `--version` or build ten lines is effectively hung, and a hung
/// probe would otherwise freeze startup before the prompt even appears.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Successful capability probes remain valid until the compiler, relevant
/// environment, requested standard, c-shell version, or this TTL changes.
const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CACHE_SCHEMA: &str = "toolchain-v6";

/// `.output()` with a deadline; `None` covers spawn failure and timeout
/// alike — for a probe those are the same answer.
fn probe_output(cmd: &mut Command) -> Option<proc::Captured> {
    let cap = proc::run_captured(cmd, PROBE_TIMEOUT, false).ok()?;
    cap.status.is_some().then_some(cap)
}

/// Supported compiler families: FTLC (default), Clang, and GNU GCC for replay
/// mode, plus LLVM `clang-repl` as the incremental backend for `--resident`.
/// Version numbers are deliberately not part of this: capabilities are probed
/// by trial execution, never derived from a version string.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    Ftlc,
    Clang,
    Gnu,
    ClangRepl,
}

#[derive(Clone, Debug)]
pub struct Toolchain {
    pub path: PathBuf,
    pub family: Family,
    /// First line of the compiler's own version banner.
    pub version: String,
    /// The `-std=` value to pass, or empty to leave the compiler on its own
    /// default. Empty is the normal state: what a plain `gcc foo.c` does on
    /// this machine is exactly what the tool exists to demonstrate.
    pub std: String,
    /// What a flag-less compile actually is (e.g. "gnu23"), reported by the
    /// compiler itself via `__STDC_VERSION__` / `__STRICT_ANSI__`.
    pub default_std: Option<String>,
    /// Set when `std` was forced by us rather than the user, because the
    /// compiler's default mode cannot host the `_Generic` value printer.
    pub auto_std: bool,
}

/// Compiled and *run* once per detection, with no `-std` flag: the compiler
/// reports what its default mode is. A successful run doubles as the
/// self-test that this toolchain can build a working executable at all.
const VERSION_PROBE: &str = r#"#include <stdio.h>
int main(void) {
    long v = 0;
#ifdef __STDC_VERSION__
    v = (long)__STDC_VERSION__;
#endif
    int gnu = 1;
#ifdef __STRICT_ANSI__
    gnu = 0;
#endif
    printf("%ld %d\n", v, gnu);
    return 0;
}
"#;

/// Exercise the C features used by the value-printer runtime rather than
/// `_Generic` alone: some compilers accept `_Generic` as an extension in a
/// mode that still rejects `inline` or `_Bool`.
const VALUE_PRINTER_PROBE: &str = r#"
static inline int cs_probe(_Bool v) { return v ? 1 : 0; }
int main(void) {
    int (*p)(_Bool) = _Generic(1, int: cs_probe, default: cs_probe);
    return p(1) - 1;
}
"#;

/// Turn the VERSION_PROBE's output into a human label like "gnu23".
fn parse_std_probe(out: &str) -> Option<String> {
    let mut it = out.split_whitespace();
    let v: i64 = it.next()?.parse().ok()?;
    let gnu: i32 = it.next()?.parse().ok()?;
    let n = match v {
        202000.. => "23", // gcc used 202000L for pre-release C2x
        201710.. => "17",
        201112.. => "11",
        199901.. => "99",
        _ => "89",
    };
    // __STRICT_ANSI__ separates `-std=c17` from `-std=gnu17`.
    let prefix = if gnu == 1 { "gnu" } else { "c" };
    Some(format!("{prefix}{n}"))
}

/// Parse the `CS_STD <__STDC_VERSION__> <gnu>` line emitted by
/// `CLANG_REPL_VERSION_PROBE`. Non-`libedit` builds of `clang-repl` (notably
/// Windows) print `"clang-repl> "` prompts to stdout even when piped, so scan
/// for the explicit marker rather than assuming the numbers start at byte 0.
fn parse_clang_repl_std_probe(out: &str) -> Option<String> {
    let mut rest = out;
    while let Some((_, after)) = rest.split_once("CS_STD") {
        if after.starts_with(char::is_whitespace)
            && let Some(std) = parse_std_probe(after)
        {
            return Some(std);
        }
        rest = after;
    }
    None
}

/// Same probe compiled inside an incremental `clang-repl` `#include` unit.
fn clang_repl_version_probe() -> String {
    format!(
        r#"#include <stdio.h>
{}
__attribute__((constructor)) static void cs_probe_std(void) {{
    long v = 0;
#ifdef __STDC_VERSION__
    v = (long)__STDC_VERSION__;
#endif
    int gnu = 1;
#ifdef __STRICT_ANSI__
    gnu = 0;
#endif
    printf("CS_STD %ld %d\n", v, gnu);
    fflush(stdout);
}}
"#,
        codegen::WINDOWS_UCRT_STDIO_SHIM
    )
}

/// Exercise the C features used by the value-printer runtime inside
/// `clang-repl` (`--Xcc=-xc`) rather than `_Generic` alone.
fn clang_repl_value_printer_probe() -> String {
    format!(
        r#"#include <stdio.h>
{}
static inline int cs_probe(_Bool v) {{ return v ? 1 : 0; }}
__attribute__((constructor)) static void cs_probe_printer(void) {{
    int (*p)(_Bool) = _Generic(1, int: cs_probe, default: cs_probe);
    if (p(1) == 1) {{
        puts("CS_PROBE_OK");
        fflush(stdout);
    }}
}}
"#,
        codegen::WINDOWS_UCRT_STDIO_SHIM
    )
}

/// Format a `#include "..."` directive with forward slashes so Clang on
/// Windows does not interpret path separators as escape sequences.
pub(crate) fn include_directive(path: &Path) -> String {
    let normalized = path.display().to_string().replace('\\', "/");
    let escaped = normalized.replace('"', "\\\"");
    format!("#include \"{escaped}\"")
}

/// Candidate compiler names for replay mode, most preferred first: FTLC is the
/// default on every platform, falling back to Clang and then GCC when
/// unavailable.
#[cfg(windows)]
const CANDIDATES: &[&str] = &["ftlc.exe", "ftlc", "clang.exe", "clang", "gcc.exe", "gcc"];
#[cfg(not(windows))]
const CANDIDATES: &[&str] = &["ftlc", "clang", "gcc"];

/// Candidate names for `--resident` mode: strictly `clang-repl`, never falling
/// back to another compiler.
#[cfg(windows)]
const RESIDENT_CANDIDATES: &[&str] = &["clang-repl.exe", "clang-repl"];
#[cfg(not(windows))]
const RESIDENT_CANDIDATES: &[&str] = &["clang-repl"];

/// Warning flags shared by both replay compilation and `clang-repl` C mode.
/// Beginners benefit from `-Wall -Wextra`, while `-Wno-unused` and
/// `-Wno-unused-parameter` suppress noise from newly defined REPL items.
const COMMON_WARNING_FLAGS: &[&str] = &[
    "-Wall",
    "-Wextra",
    "-Wno-unused",
    "-Wno-unused-parameter",
    "-fno-diagnostics-color",
];

fn family_of(banner: &str) -> Family {
    // Never trust the executable's name for compiler identity. Apple's Command
    // Line Tools may expose /usr/bin/gcc as an Apple Clang driver, while a
    // separately installed GNU GCC is genuine GCC; the banner distinguishes
    // FTLC, Clang, and GCC without making assumptions from the filename.
    let lower = banner.to_ascii_lowercase();
    if lower.starts_with("ftlc")
        && lower
            .as_bytes()
            .get(4)
            .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'-' | b'.'))
    {
        return Family::Ftlc;
    }
    if lower.contains("clang") {
        return Family::Clang;
    }
    Family::Gnu
}

fn cache_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
    }?;
    Some(base.join("c-shell"))
}

/// Fingerprint everything that can reasonably change a probe's answer.
/// Both the invoked path and canonical target metadata are hashed: multicall
/// wrappers (such as ccache masquerade symlinks) share one target binary while
/// selecting different compilers by argv[0], and metadata catches upgrades in
/// place. The selected environment variables cover driver lookup, headers,
/// libraries and platform SDKs.
fn cache_key(path: &Path, requested_std: Option<&str>, require_resident: bool) -> Option<u64> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canonical).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    CACHE_SCHEMA.hash(&mut h);
    env!("CARGO_PKG_VERSION").hash(&mut h);
    path.hash(&mut h);
    canonical.hash(&mut h);
    meta.len().hash(&mut h);
    modified.as_nanos().hash(&mut h);
    requested_std.hash(&mut h);
    require_resident.hash(&mut h);
    for name in [
        "PATH",
        "INCLUDE",
        "LIB",
        "LIBPATH",
        "CPATH",
        "C_INCLUDE_PATH",
        "LIBRARY_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
        "GCC_EXEC_PREFIX",
        "COMPILER_PATH",
        "FTLC_REQUIRE_LEVEL",
    ] {
        name.hash(&mut h);
        std::env::var_os(name).hash(&mut h);
    }
    Some(h.finish())
}

fn hex_encode(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<String> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok()
}

fn load_cached(
    path: &Path,
    requested_std: Option<&str>,
    require_resident: bool,
) -> Option<Toolchain> {
    let key = cache_key(path, requested_std, require_resident)?;
    let file = cache_dir()?.join(format!("{key:016x}.cache"));
    let age = std::fs::metadata(&file)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    if age > CACHE_TTL {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    if lines.next()? != CACHE_SCHEMA || lines.next()? != format!("{key:016x}") {
        return None;
    }
    let family = match lines.next()? {
        "ftlc" => Family::Ftlc,
        "clang" => Family::Clang,
        "gnu" => Family::Gnu,
        "clang-repl" => Family::ClangRepl,
        _ => return None,
    };
    let version = hex_decode(lines.next()?)?;
    let std = hex_decode(lines.next()?)?;
    let default_std = match lines.next()? {
        "-" => None,
        encoded => Some(hex_decode(encoded)?),
    };
    let auto_std = match lines.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    Some(Toolchain {
        path: path.to_path_buf(),
        family,
        version,
        std,
        default_std,
        auto_std,
    })
}

fn store_cached(tc: &Toolchain, requested_std: Option<&str>, require_resident: bool) {
    let Some(key) = cache_key(&tc.path, requested_std, require_resident) else {
        return;
    };
    let Some(dir) = cache_dir() else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let family = match tc.family {
        Family::Ftlc => "ftlc",
        Family::Clang => "clang",
        Family::Gnu => "gnu",
        Family::ClangRepl => "clang-repl",
    };
    let default_std = tc
        .default_std
        .as_deref()
        .map(hex_encode)
        .unwrap_or_else(|| "-".to_string());
    let text = format!(
        "{CACHE_SCHEMA}\n{key:016x}\n{family}\n{}\n{}\n{default_std}\n{}\n",
        hex_encode(&tc.version),
        hex_encode(&tc.std),
        u8::from(tc.auto_std)
    );
    // Cache corruption is harmless (the next launch probes again), so cache
    // I/O remains best effort and never prevents the prompt from opening.
    let _ = std::fs::write(dir.join(format!("{key:016x}.cache")), text);
}

fn banner_of(path: &Path) -> Result<String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        cmd.current_dir(parent);
    }
    let out =
        probe_output(&mut cmd).with_context(|| format!("failed to run {}", path.display()))?;
    let pick = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let s = pick(&out.stdout);
    if !s.is_empty() && out.status.is_some_and(|st| st.success()) {
        return Ok(s);
    }
    let e = pick(&out.stderr);
    if e.is_empty() {
        bail!("{} produced no version output", path.display());
    }
    Ok(e)
}

struct ClangReplBanner {
    version: String,
    looks_like_repl: bool,
}

struct ClangReplProbe {
    stdout: String,
    stderr: String,
}

fn looks_like_clang_repl(path: &Path, first: &str, second: Option<&str>) -> bool {
    let stem_is_repl = path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.to_ascii_lowercase().contains("clang-repl"));
    if stem_is_repl {
        return true;
    }
    let first_lower = first.to_ascii_lowercase();
    if first_lower.contains("clang-repl") {
        return true;
    }
    // Official LLVM `clang-repl --version` prints `LLVM (http://llvm.org/):`
    // followed by `LLVM version ...`, and Debian/Ubuntu builds print
    // `Ubuntu LLVM version ...`. Regular `clang` drivers include `clang` on
    // the first line (`clang version ...`, `Apple clang version ...`).
    if first_lower.contains("llvm") && !first_lower.contains("clang") {
        return true;
    }
    second.is_some_and(|line| line.to_ascii_lowercase().contains("llvm version"))
}

fn summarize_clang_repl_stderr(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    for needle in ["fatal error:", "JIT session error:", "LLVM ERROR:"] {
        if let Some(found) = lines
            .iter()
            .find_map(|line| line.find(needle).map(|idx| line[idx..].trim().to_string()))
        {
            return Some(found);
        }
    }
    if let Some(found) = lines.iter().find_map(|line| {
        if *line == "error: Parsing failed." {
            return None;
        }
        line.find("error:")
            .map(|idx| line[idx..].trim().to_string())
    }) {
        return Some(found);
    }
    lines
        .iter()
        .copied()
        .find(|line| !line.starts_with("In file included from "))
        .or_else(|| lines.first().copied())
        .map(str::to_string)
}

fn clang_repl_banner_of(path: &Path) -> Result<ClangReplBanner> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        cmd.current_dir(parent);
    }
    let out =
        probe_output(&mut cmd).with_context(|| format!("failed to run {}", path.display()))?;
    if !out.status.is_some_and(|st| st.success()) {
        bail!("{} failed --version", path.display());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or("");
    let second = lines.next();
    if first.is_empty() {
        bail!("{} produced no version output", path.display());
    }
    let version = if first.to_ascii_lowercase().contains("clang-repl") {
        first.to_string()
    } else if let Some(ver) = second.filter(|line| line.to_ascii_lowercase().contains("llvm")) {
        format!("clang-repl ({ver})")
    } else {
        format!("clang-repl ({first})")
    };
    Ok(ClangReplBanner {
        version,
        looks_like_repl: looks_like_clang_repl(path, first, second),
    })
}

fn clang_repl_probe_run(
    path: &Path,
    args: &[String],
    body: &str,
) -> std::result::Result<ClangReplProbe, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("cannot create temp dir: {e}"))?;
    let src = dir.path().join("probe.c");
    std::fs::write(&src, body).map_err(|e| format!("cannot write probe source: {e}"))?;
    let mut cmd = Command::new(path);
    cmd.current_dir(dir.path())
        .env("LLVM_DISABLE_SYMBOLIZATION", "1")
        .args(args);
    let script = format!("{}\n%quit\n", include_directive(&src));
    let cap = proc::run_with_input(&mut cmd, PROBE_TIMEOUT, script.as_bytes())
        .map_err(|e| format!("failed to run: {e}"))?;
    let Some(status) = cap.status else {
        return Err(format!("timed out after {}s", PROBE_TIMEOUT.as_secs()));
    };
    let stderr = String::from_utf8_lossy(&cap.stderr).into_owned();
    if !status.success() {
        return Err(
            summarize_clang_repl_stderr(&stderr).unwrap_or_else(|| format!("exited with {status}"))
        );
    }
    if stderr.contains("error:") || stderr.contains("LLVM ERROR:") {
        return Err(summarize_clang_repl_stderr(&stderr)
            .unwrap_or_else(|| "clang-repl reported an error".to_string()));
    }
    Ok(ClangReplProbe {
        stdout: String::from_utf8_lossy(&cap.stdout).into_owned(),
        stderr,
    })
}

impl Toolchain {
    /// Resolve a compiler for replay mode: explicit choice, then `$CC`, then
    /// PATH (`ftlc`, `clang`, `gcc`).
    #[cfg(test)]
    pub fn detect(explicit: Option<&str>, std: Option<&str>) -> Result<Self> {
        Self::detect_for(explicit, std, false)
    }

    /// Resolve `clang-repl` for `--resident` mode. Never falls back to `gcc`,
    /// `clang`, `ftlc`, or any other compiler.
    #[cfg(test)]
    pub fn detect_for_resident(explicit: Option<&str>, std: Option<&str>) -> Result<Self> {
        Self::detect_for(explicit, std, true)
    }

    /// Resolve a toolchain for either replay (`resident = false`) or resident
    /// (`resident = true`) mode through one shared candidate/cache/standard
    /// verification pipeline.
    pub fn detect_for(explicit: Option<&str>, std: Option<&str>, resident: bool) -> Result<Self> {
        let mut tried: Vec<String> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut push_unique = |name: String| {
            if !names.iter().any(|existing| existing == &name) {
                names.push(name);
            }
        };
        if let Some(e) = explicit {
            push_unique(e.to_string());
            #[cfg(windows)]
            if !e.to_ascii_lowercase().ends_with(".exe") {
                push_unique(format!("{e}.exe"));
            }
        } else if resident {
            for candidate in RESIDENT_CANDIDATES {
                push_unique((*candidate).to_string());
            }
        } else {
            if let Some(cc) = std::env::var("CC").ok().filter(|c| !c.trim().is_empty()) {
                push_unique(cc.clone());
                #[cfg(windows)]
                if !cc.to_ascii_lowercase().ends_with(".exe") {
                    push_unique(format!("{cc}.exe"));
                }
            }
            for candidate in CANDIDATES {
                push_unique((*candidate).to_string());
            }
        }

        // Deduplicate by resolved lookup path rather than canonicalized target:
        // on Windows `ftlc.exe` and `ftlc` resolve to the same path, whereas
        // ccache-style symlink directories point distinct compiler names at one
        // wrapper binary and must each be tried independently.
        #[cfg(windows)]
        let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
        #[cfg(not(windows))]
        let mut seen_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for name in names {
            let path = match which::which(&name) {
                Ok(p) => p,
                Err(e) => {
                    if explicit.is_some() {
                        tried.push(format!("{name} ({e})"));
                    } else {
                        tried.push(name);
                    }
                    continue;
                }
            };
            #[cfg(windows)]
            let seen_key = path.to_string_lossy().to_ascii_lowercase();
            #[cfg(not(windows))]
            let seen_key = path.clone();
            if !seen_paths.insert(seen_key) {
                continue;
            }
            if let Some(tc) = load_cached(&path, std, resident)
                && (!resident || tc.family == Family::ClangRepl)
            {
                return Ok(tc);
            }

            let mut tc = match Self::probe_candidate(path, resident) {
                Ok(tc) => tc,
                Err(reason) => {
                    tried.push(reason);
                    continue;
                }
            };
            if let Some(s) = std {
                if tc.supports_std(s) {
                    tc.std = s.to_string();
                } else {
                    tried.push(i18n::text_with(
                        "compiler-standard-unsupported",
                        &[
                            ("path", tc.path.display().to_string()),
                            ("standard", s.to_string()),
                        ],
                    ));
                    continue;
                }
            }
            if tc.std.is_empty() && tc.check_value_printer().is_err() {
                // The default mode cannot host the value printer. Force the
                // oldest std that can, and own up to it via `auto_std`.
                for cand in ["c17", "c11"] {
                    if tc.supports_std(cand) {
                        tc.std = cand.to_string();
                        tc.auto_std = true;
                        break;
                    }
                }
            }
            // C11 `_Generic` is this tool's hard floor: without it no
            // expression ever prints a value, which reads as "the tool is
            // broken" with no hint why. A compiler that cannot reach it in
            // any mode is disqualified outright, not limped along with.
            if let Err(detail) = tc.check_value_printer() {
                let mut reason = i18n::text_with(
                    "compiler-printer-unsupported",
                    &[("path", tc.path.display().to_string())],
                );
                if let Some(detail) = detail {
                    reason.push_str(&format!(" — {detail}"));
                }
                tried.push(reason);
                continue;
            }
            store_cached(&tc, std, resident);
            return Ok(tc);
        }

        if resident {
            let windows_note = if cfg!(windows) {
                format!("\n{}", i18n::text("compiler-resident-windows-note"))
            } else {
                String::new()
            };
            bail!(i18n::text_with(
                "compiler-resident-not-found",
                &[("tried", tried.join(", ")), ("windows-note", windows_note)],
            ))
        }
        let windows_note = if cfg!(windows) {
            format!("\n{}", i18n::text("compiler-windows-note"))
        } else {
            String::new()
        };
        bail!(i18n::text_with(
            "compiler-not-found",
            &[("tried", tried.join(", ")), ("windows-note", windows_note)],
        ))
    }

    fn probe_candidate(path: PathBuf, resident: bool) -> std::result::Result<Self, String> {
        if resident {
            let banner =
                clang_repl_banner_of(&path).map_err(|e| format!("{} ({e:#})", path.display()))?;
            let base_args = vec!["--Xcc=-xc".to_string()];
            let version_probe = clang_repl_version_probe();
            let default_std = match clang_repl_probe_run(&path, &base_args, &version_probe) {
                Ok(probe) => match parse_clang_repl_std_probe(&probe.stdout) {
                    Some(std) => std,
                    None if banner.looks_like_repl => {
                        let reason = summarize_clang_repl_stderr(&probe.stderr)
                            .unwrap_or_else(|| "probe did not report C standard".to_string());
                        return Err(format!("{} ({reason})", path.display()));
                    }
                    None => {
                        return Err(i18n::text_with(
                            "compiler-resident-requires-clang-repl",
                            &[("path", path.display().to_string())],
                        ));
                    }
                },
                Err(reason) if banner.looks_like_repl => {
                    return Err(format!("{} ({reason})", path.display()));
                }
                Err(_) => {
                    return Err(i18n::text_with(
                        "compiler-resident-requires-clang-repl",
                        &[("path", path.display().to_string())],
                    ));
                }
            };
            return Ok(Toolchain {
                path,
                family: Family::ClangRepl,
                version: banner.version,
                std: String::new(),
                default_std: Some(default_std),
                auto_std: false,
            });
        }

        let banner = banner_of(&path).map_err(|e| format!("{} ({e:#})", path.display()))?;
        let family = family_of(&banner);
        let mut tc = Toolchain {
            path,
            family,
            version: banner,
            std: String::new(),
            default_std: None,
            auto_std: false,
        };
        // One compile + run answers two questions at once: does this toolchain
        // produce working executables, and what its default mode is.
        match tc.probe_run(&[], VERSION_PROBE) {
            Some(out) => tc.default_std = parse_std_probe(&out),
            None => {
                return Err(i18n::text_with(
                    "compiler-cannot-build",
                    &[("path", tc.path.display().to_string())],
                ));
            }
        }
        Ok(tc)
    }

    /// Driver arguments for spawning `clang-repl` in C mode with c-shell's
    /// warning diagnostics enabled.
    pub fn clang_repl_args(&self) -> Vec<String> {
        let mut args = vec!["--Xcc=-xc".to_string()];
        if !self.std.is_empty() {
            args.push(format!("--Xcc=-std={}", self.std));
        }
        for flag in COMMON_WARNING_FLAGS {
            args.push(format!("--Xcc={flag}"));
        }
        args
    }

    /// Render the argv for compiling `src` to `exe`.
    pub fn compile_args(&self, src: &Path, exe: &Path) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        if !self.std.is_empty() {
            a.push(format!("-std={}", self.std));
        }
        a.extend(COMMON_WARNING_FLAGS.iter().map(|flag| (*flag).to_string()));
        if self.family == Family::Ftlc {
            // FTLC caps diagnostics to 3 per warning kind by default. Without
            // this, earlier retained session warnings can hide a warning from
            // the newest input before stale-warning filtering runs.
            a.push("--all-warnings".into());
        } else {
            a.push("-pipe".into());
        }
        a.push("-x".into());
        a.push("c".into());
        a.push(src.display().to_string());
        a.push("-o".into());
        a.push(exe.display().to_string());
        // Math lives in libm only on Unix with GCC/Clang. FTLC ships a built-in
        // math runtime on every platform, and MinGW keeps math in the C
        // runtime.
        if !cfg!(windows) && self.family != Family::Ftlc {
            a.push("-lm".into());
        }
        a
    }

    fn probe(&self, args: &[&str], body: &str) -> bool {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(_) => return false,
        };
        let src = dir.path().join("probe.c");
        if std::fs::write(&src, body).is_err() {
            return false;
        }
        let exe = dir
            .path()
            .join(format!("probe{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(&self.path);
        cmd.current_dir(dir.path());
        cmd.args(args);
        cmd.arg("-x").arg("c").arg(&src).arg("-o").arg(&exe);
        probe_output(&mut cmd).is_some_and(|c| c.status.is_some_and(|st| st.success()))
    }

    /// Like `probe`, but also runs the produced executable and returns its
    /// stdout. `None` means compile, link or run failed.
    fn probe_run(&self, args: &[&str], body: &str) -> Option<String> {
        let dir = tempfile::tempdir().ok()?;
        let src = dir.path().join("probe.c");
        std::fs::write(&src, body).ok()?;
        let exe = dir
            .path()
            .join(format!("probe{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(&self.path);
        cmd.current_dir(dir.path());
        cmd.args(args);
        cmd.arg("-x").arg("c").arg(&src).arg("-o").arg(&exe);
        let ok = probe_output(&mut cmd).is_some_and(|c| c.status.is_some_and(|st| st.success()));
        if !ok {
            return None;
        }
        let mut run = Command::new(&exe);
        run.current_dir(dir.path());
        let run_cap = probe_output(&mut run)?;
        if !run_cap.status.is_some_and(|st| st.success()) {
            return None;
        }
        Some(String::from_utf8_lossy(&run_cap.stdout).into_owned())
    }

    fn supports_std(&self, std: &str) -> bool {
        if self.family == Family::ClangRepl {
            let args = vec!["--Xcc=-xc".to_string(), format!("--Xcc=-std={std}")];
            let version_probe = clang_repl_version_probe();
            return clang_repl_probe_run(&self.path, &args, &version_probe)
                .ok()
                .and_then(|probe| parse_clang_repl_std_probe(&probe.stdout))
                .is_some();
        }
        let flag = format!("-std={std}");
        self.probe(&[&flag], "int main(void){return 0;}")
    }

    /// Can the value-printing runtime compile under the currently chosen
    /// mode and the exact driver flags `compile_args`/`clang_repl_args` will
    /// pass? Probing the full argument vector rejects incompatible drivers or
    /// missing flags (such as FTLC's `--all-warnings` or Unix `-lm`) at
    /// detection time instead of on the user's first evaluation.
    fn check_value_printer(&self) -> std::result::Result<(), Option<String>> {
        if self.family == Family::ClangRepl {
            let printer_probe = clang_repl_value_printer_probe();
            return match clang_repl_probe_run(&self.path, &self.clang_repl_args(), &printer_probe) {
                Ok(probe) if probe.stdout.contains("CS_PROBE_OK") => Ok(()),
                Ok(probe) => Err(summarize_clang_repl_stderr(&probe.stderr)),
                Err(reason) => Err(Some(reason)),
            };
        }
        let dir = tempfile::tempdir().map_err(|_| None)?;
        let src = dir.path().join("probe.c");
        std::fs::write(&src, VALUE_PRINTER_PROBE).map_err(|_| None)?;
        let exe = dir
            .path()
            .join(format!("probe{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(&self.path);
        cmd.current_dir(dir.path());
        cmd.args(self.compile_args(&src, &exe));
        if probe_output(&mut cmd).is_some_and(|c| c.status.is_some_and(|st| st.success())) {
            Ok(())
        } else {
            Err(None)
        }
    }

    pub fn describe(&self) -> String {
        let std = match (&self.std, &self.default_std) {
            (s, _) if s.is_empty() => match &self.default_std {
                Some(d) => {
                    i18n::text_with("compiler-default-std-value", &[("standard", d.clone())])
                }
                None => i18n::text("compiler-default-std"),
            },
            (s, Some(d)) if self.auto_std => i18n::text_with(
                "compiler-auto-std",
                &[("selected", s.clone()), ("default", d.clone())],
            ),
            (s, _) => format!("-std={s}"),
        };
        format!("{} ({})", self.version, std)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_text_round_trips_utf8_and_empty_strings() {
        for value in ["", "gcc (GCC) 16.1.1", "编译器"] {
            assert_eq!(hex_decode(&hex_encode(value)).as_deref(), Some(value));
        }
        assert!(hex_decode("0").is_none());
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn requested_standard_and_resident_mode_are_part_of_cache_identity() {
        let exe = std::env::current_exe().expect("current test executable");
        assert_ne!(
            cache_key(&exe, None, false),
            cache_key(&exe, Some("c17"), false)
        );
        assert_ne!(
            cache_key(&exe, Some("c17"), false),
            cache_key(&exe, Some("c23"), false)
        );
        assert_ne!(cache_key(&exe, None, false), cache_key(&exe, None, true));

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let first = dir.path().join("clang");
            let second = dir.path().join("gcc");
            std::os::unix::fs::symlink(&exe, &first).expect("first symlink");
            std::os::unix::fs::symlink(&exe, &second).expect("second symlink");
            assert_ne!(
                cache_key(&first, None, false),
                cache_key(&second, None, false),
                "distinct multicall symlinks must not share a cache key"
            );
        }
    }

    #[test]
    fn parses_modern_gcc_default() {
        assert_eq!(parse_std_probe("202311 1\n").as_deref(), Some("gnu23"));
        // gcc's pre-release C2x value maps to the same label.
        assert_eq!(parse_std_probe("202000 1\n").as_deref(), Some("gnu23"));
    }

    #[test]
    fn distinguishes_strict_from_gnu_dialect() {
        assert_eq!(parse_std_probe("201710 0\n").as_deref(), Some("c17"));
        assert_eq!(parse_std_probe("201710 1\n").as_deref(), Some("gnu17"));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_std_probe(""), None);
        assert_eq!(parse_std_probe("not numbers\n"), None);
    }

    #[test]
    fn parses_clang_repl_std_probe_with_windows_line_editor_prompts() {
        assert_eq!(
            parse_clang_repl_std_probe("clang-repl> CS_STD 201710 1\r\nclang-repl> \r\n")
                .as_deref(),
            Some("gnu17")
        );
        assert_eq!(
            parse_clang_repl_std_probe("CS_STD 202311 0\n").as_deref(),
            Some("c23")
        );
        assert_eq!(
            parse_clang_repl_std_probe("clang-repl> \r\nclang-repl> \r\n"),
            None
        );
    }

    #[test]
    fn recognizes_clang_repl_separately_from_other_compilers() {
        assert!(looks_like_clang_repl(
            Path::new(r"C:\Program Files\LLVM\bin\clang-repl.exe"),
            "LLVM (http://llvm.org/):",
            Some("LLVM version 21.1.0"),
        ));
        assert!(looks_like_clang_repl(
            Path::new("/usr/bin/clang-repl-18"),
            "Ubuntu LLVM version 18.1.3",
            Some("Optimized build."),
        ));
        assert!(looks_like_clang_repl(
            Path::new("/tmp/custom-wrapper"),
            "LLVM (http://llvm.org/):",
            Some("LLVM version 23.1.7"),
        ));
        assert!(!looks_like_clang_repl(
            Path::new("/usr/bin/clang"),
            "clang version 23.1.7",
            Some("Target: x86_64-pc-linux-gnu"),
        ));
        assert!(!looks_like_clang_repl(
            Path::new("/usr/bin/gcc"),
            "gcc (GCC) 16.2.1 20260810",
            Some("Copyright (C) 2026 Free Software Foundation, Inc."),
        ));
        assert!(!looks_like_clang_repl(
            Path::new("/tmp/ftlc"),
            "ftlc 0.4.28 (x64-linux)",
            None,
        ));
    }

    #[test]
    fn summarizes_clang_repl_probe_errors() {
        let missing_stdio = "\
In file included from <<< inputs >>>:1:
In file included from input_line_1:1:
C:/Temp/probe.c:1:10: fatal error: 'stdio.h' file not found
    1 | #include <stdio.h>
      |          ^~~~~~~~~
error: Parsing failed.
";
        assert_eq!(
            summarize_clang_repl_stderr(missing_stdio).as_deref(),
            Some("fatal error: 'stdio.h' file not found")
        );
        let jit_err = "\
JIT session error: Symbols not found: [ __acrt_iob_func ]
error: Failed to materialize symbols: { (main, { cs_probe_std }) }
";
        assert_eq!(
            summarize_clang_repl_stderr(jit_err).as_deref(),
            Some("JIT session error: Symbols not found: [ __acrt_iob_func ]")
        );
    }

    #[cfg(unix)]
    #[test]
    fn resident_probe_accepts_prompted_stdout_and_surfaces_real_clang_repl_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let write_script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            path
        };

        // Simulates Windows `clang-repl.exe` where LLVM's non-libedit
        // LineEditor prints `clang-repl> ` before each piped line.
        let win_repl = write_script(
            "clang-repl-win-sim",
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               printf 'LLVM (http://llvm.org/):\\n  LLVM version 21.1.0\\n'\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             printf 'clang-repl> CS_STD 201710 1\\r\\nclang-repl> \\r\\n'\n",
        );
        let tc = Toolchain::probe_candidate(win_repl, true).expect("prompted clang-repl");
        assert_eq!(tc.family, Family::ClangRepl);
        assert_eq!(tc.default_std.as_deref(), Some("gnu17"));
        assert_eq!(tc.version, "clang-repl (LLVM version 21.1.0)");

        // Simulates a real `clang-repl` failing to find `<stdio.h>` (e.g.
        // Windows without MSVC/Windows SDK headers): must surface the actual
        // diagnostic instead of claiming the binary is not clang-repl.
        let broken_repl = write_script(
            "clang-repl-broken",
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               printf 'LLVM (http://llvm.org/):\\n  LLVM version 21.1.0\\n'\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             printf \"In file included from <<< inputs >>>:1:\\nprobe.c:1:10: fatal error: 'stdio.h' file not found\\nerror: Parsing failed.\\n\" >&2\n\
             exit 0\n",
        );
        let err = Toolchain::probe_candidate(broken_repl, true)
            .expect_err("broken clang-repl should fail");
        assert!(
            err.contains("fatal error: 'stdio.h' file not found"),
            "{err}"
        );
        assert!(!err.contains("--resident"), "{err}");

        // A non-clang-repl compiler still gets the explicit no-fallback error.
        let fake_gcc = write_script(
            "gcc",
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               printf 'gcc (GCC) 14.2.0\\n'\n\
               exit 0\n\
             fi\n\
             printf 'gcc: error: unrecognized command-line option --Xcc=-xc\\n' >&2\n\
             exit 1\n",
        );
        let err = Toolchain::probe_candidate(fake_gcc, true)
            .expect_err("non-clang-repl should be rejected");
        assert!(err.contains("--resident"), "{err}");
        assert!(err.contains("clang-repl"), "{err}");
    }

    #[test]
    fn family_detection_distinguishes_ftlc_clang_and_gcc() {
        assert_eq!(family_of("ftlc 0.4.28 (x64-linux)"), Family::Ftlc);
        assert_eq!(family_of("ftlc 0.4.28 (a64-macos)"), Family::Ftlc);
        assert_eq!(family_of("ftlc 0.4.28 (x64-windows)"), Family::Ftlc);
        assert_eq!(family_of("clang version 22.1.6"), Family::Clang);
        assert_eq!(family_of("gcc (GCC) 14.2"), Family::Gnu);
        // Apple Command Line Tools may expose a gcc-named Clang driver.
        assert_eq!(family_of("Apple clang version 21.0.0"), Family::Clang);
    }

    #[test]
    fn candidate_order_prefers_ftlc_then_clang_then_gcc() {
        let stems: Vec<&str> = CANDIDATES
            .iter()
            .map(|name| name.strip_suffix(".exe").unwrap_or(name))
            .collect();
        let mut unique = Vec::new();
        for stem in stems {
            if !unique.contains(&stem) {
                unique.push(stem);
            }
        }
        assert_eq!(unique, vec!["ftlc", "clang", "gcc"]);
    }

    #[test]
    fn compile_args_match_compiler_family_and_platform() {
        // MinGW keeps math in the C runtime; FTLC bundles its own runtime on
        // every platform and needs --all-warnings rather than -pipe/-lm.
        let gcc = Toolchain {
            path: "gcc".into(),
            family: Family::Gnu,
            version: String::new(),
            std: "c17".into(),
            default_std: None,
            auto_std: false,
        };
        let gcc_args = gcc.compile_args(Path::new("in.c"), Path::new("out"));
        assert_eq!(gcc_args.contains(&"-lm".to_string()), cfg!(unix));
        assert!(gcc_args.contains(&"-pipe".to_string()));
        assert!(!gcc_args.contains(&"--all-warnings".to_string()));

        let ftlc = Toolchain {
            path: "ftlc".into(),
            family: Family::Ftlc,
            version: "ftlc 0.4.28 (x64-linux)".into(),
            std: String::new(),
            default_std: Some("gnu23".into()),
            auto_std: false,
        };
        let ftlc_args = ftlc.compile_args(Path::new("in.c"), Path::new("out"));
        assert!(ftlc_args.contains(&"--all-warnings".to_string()));
        assert!(ftlc_args.contains(&"-fno-diagnostics-color".to_string()));
        assert!(!ftlc_args.contains(&"-pipe".to_string()));
        assert!(!ftlc_args.contains(&"-lm".to_string()));
    }
}
