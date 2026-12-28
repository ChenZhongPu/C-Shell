//! Finding a C compiler and speaking its flag dialect.

use anyhow::{Context, Result, bail};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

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

/// Same probe compiled inside an incremental `clang-repl` `#include` unit.
const CLANG_REPL_VERSION_PROBE: &str = r#"#include <stdio.h>
__attribute__((constructor)) static void cs_probe_std(void) {
    long v = 0;
#ifdef __STDC_VERSION__
    v = (long)__STDC_VERSION__;
#endif
    int gnu = 1;
#ifdef __STRICT_ANSI__
    gnu = 0;
#endif
    printf("%ld %d\n", v, gnu);
    fflush(stdout);
}
"#;

/// Exercise the C features used by the value-printer runtime inside
/// `clang-repl` (`--Xcc=-xc`) rather than `_Generic` alone.
const CLANG_REPL_VALUE_PRINTER_PROBE: &str = r#"#include <stdio.h>
static inline int cs_probe(_Bool v) { return v ? 1 : 0; }
__attribute__((constructor)) static void cs_probe_printer(void) {
    int (*p)(_Bool) = _Generic(1, int: cs_probe, default: cs_probe);
    if (p(1) == 1) {
        puts("CS_PROBE_OK");
        fflush(stdout);
    }
}
"#;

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

fn clang_repl_banner_of(path: &Path) -> Result<String> {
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
    if first.to_ascii_lowercase().contains("clang-repl") {
        Ok(first.to_string())
    } else if let Some(ver) = second.filter(|line| line.to_ascii_lowercase().contains("llvm")) {
        Ok(format!("clang-repl ({ver})"))
    } else {
        Ok(format!("clang-repl ({first})"))
    }
}

fn clang_repl_probe_run(path: &Path, args: &[String], body: &str) -> Option<String> {
    let dir = tempfile::tempdir().ok()?;
    let src = dir.path().join("probe.c");
    std::fs::write(&src, body).ok()?;
    let mut cmd = Command::new(path);
    cmd.current_dir(dir.path())
        .env("LLVM_DISABLE_SYMBOLIZATION", "1")
        .args(args);
    let script = format!("{}\n%quit\n", include_directive(&src));
    let cap = proc::run_with_input(&mut cmd, PROBE_TIMEOUT, script.as_bytes()).ok()?;
    if !cap.status.is_some_and(|st| st.success()) {
        return None;
    }
    let stderr = String::from_utf8_lossy(&cap.stderr);
    if stderr.contains("error:") {
        return None;
    }
    Some(String::from_utf8_lossy(&cap.stdout).into_owned())
}

impl Toolchain {
    /// Resolve a compiler for replay mode: explicit choice, then `$CC`, then
    /// PATH (`ftlc`, `clang`, `gcc`).
    pub fn detect(explicit: Option<&str>, std: Option<&str>) -> Result<Self> {
        Self::detect_replay(explicit, std)
    }

    /// Resolve `clang-repl` for `--resident` mode. Never falls back to `gcc`,
    /// `clang`, `ftlc`, or any other compiler.
    pub fn detect_for_resident(explicit: Option<&str>, std: Option<&str>) -> Result<Self> {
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
        } else {
            for candidate in RESIDENT_CANDIDATES {
                push_unique((*candidate).to_string());
            }
        }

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
            if let Some(tc) = load_cached(&path, std, true)
                && tc.family == Family::ClangRepl
            {
                return Ok(tc);
            }
            let version = match clang_repl_banner_of(&path) {
                Ok(v) => v,
                Err(e) => {
                    tried.push(format!("{} ({e:#})", path.display()));
                    continue;
                }
            };
            let base_args = vec!["--Xcc=-xc".to_string()];
            let Some(out) = clang_repl_probe_run(&path, &base_args, CLANG_REPL_VERSION_PROBE)
            else {
                tried.push(i18n::text_with(
                    "compiler-resident-requires-clang-repl",
                    &[("path", path.display().to_string())],
                ));
                continue;
            };
            let Some(default_std) = parse_std_probe(&out) else {
                tried.push(i18n::text_with(
                    "compiler-resident-requires-clang-repl",
                    &[("path", path.display().to_string())],
                ));
                continue;
            };
            let mut tc = Toolchain {
                path,
                family: Family::ClangRepl,
                version,
                std: String::new(),
                default_std: Some(default_std),
                auto_std: false,
            };
            if let Some(s) = std {
                let args = vec!["--Xcc=-xc".to_string(), format!("--Xcc=-std={s}")];
                if clang_repl_probe_run(&tc.path, &args, CLANG_REPL_VERSION_PROBE).is_some() {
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
            if tc.std.is_empty() && !tc.clang_repl_value_printer_ok() {
                for cand in ["c17", "c11"] {
                    let args = vec!["--Xcc=-xc".to_string(), format!("--Xcc=-std={cand}")];
                    if clang_repl_probe_run(&tc.path, &args, CLANG_REPL_VERSION_PROBE).is_some() {
                        tc.std = cand.to_string();
                        tc.auto_std = true;
                        break;
                    }
                }
            }
            if !tc.clang_repl_value_printer_ok() {
                tried.push(i18n::text_with(
                    "compiler-printer-unsupported",
                    &[("path", tc.path.display().to_string())],
                ));
                continue;
            }
            store_cached(&tc, std, true);
            return Ok(tc);
        }

        bail!(i18n::text_with(
            "compiler-resident-not-found",
            &[("tried", tried.join(", "))],
        ))
    }

    fn detect_replay(explicit: Option<&str>, std: Option<&str>) -> Result<Self> {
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
            if let Some(tc) = load_cached(&path, std, false) {
                return Ok(tc);
            }
            let banner = match banner_of(&path) {
                Ok(b) => b,
                Err(e) => {
                    tried.push(format!("{} ({e:#})", path.display()));
                    continue;
                }
            };
            let family = family_of(&banner);
            let mut tc = Toolchain {
                path,
                family,
                version: banner,
                std: String::new(),
                default_std: None,
                auto_std: false,
            };
            // One compile + run answers two questions at once: does this
            // toolchain produce working executables, and what its default
            // mode is.
            match tc.probe_run(&[], VERSION_PROBE) {
                Some(out) => tc.default_std = parse_std_probe(&out),
                None => {
                    tried.push(i18n::text_with(
                        "compiler-cannot-build",
                        &[("path", tc.path.display().to_string())],
                    ));
                    continue;
                }
            }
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
            if tc.std.is_empty() && !tc.value_printer_ok() {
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
            if !tc.value_printer_ok() {
                tried.push(i18n::text_with(
                    "compiler-printer-unsupported",
                    &[("path", tc.path.display().to_string())],
                ));
                continue;
            }
            store_cached(&tc, std, false);
            return Ok(tc);
        }

        let windows_note = if cfg!(windows) {
            format!("\n{}", i18n::text("compiler-windows-note"))
        } else {
            String::new()
        };
        bail!(i18n::text_with(
            "compiler-not-found",
            &[("tried", tried.join(", ")), ("windows-note", windows_note),],
        ))
    }

    /// Driver arguments for spawning `clang-repl` in C mode with c-shell's
    /// warning and VLA diagnostics enabled.
    pub fn clang_repl_args(&self) -> Vec<String> {
        let mut args = vec!["--Xcc=-xc".to_string()];
        if !self.std.is_empty() {
            args.push(format!("--Xcc=-std={}", self.std));
        }
        for flag in [
            "-Wall",
            "-Wextra",
            "-Wno-unused",
            "-Wno-unused-parameter",
            "-fno-diagnostics-color",
            "-Werror=vla",
        ] {
            args.push(format!("--Xcc={flag}"));
        }
        args
    }

    fn clang_repl_value_printer_ok(&self) -> bool {
        clang_repl_probe_run(
            &self.path,
            &self.clang_repl_args(),
            CLANG_REPL_VALUE_PRINTER_PROBE,
        )
        .is_some_and(|out| out.contains("CS_PROBE_OK"))
    }

    /// Render the argv for compiling `src` to `exe`.
    pub fn compile_args(&self, src: &Path, exe: &Path) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        if !self.std.is_empty() {
            a.push(format!("-std={}", self.std));
        }
        // Beginners benefit far more from seeing warnings than from a quiet
        // prompt, so these are on by default.
        a.push("-Wall".into());
        a.push("-Wextra".into());
        // ...except the -Wunused umbrella. At a REPL everything is unused
        // the moment it is defined: a new function has no caller yet, and a
        // deliberate `expr;` is an unused value by design.
        a.push("-Wno-unused".into());
        // Enabled by -Wextra and not part of the umbrella.
        a.push("-Wno-unused-parameter".into());
        a.push("-fno-diagnostics-color".into());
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
        let flag = format!("-std={std}");
        self.probe(&[&flag], "int main(void){return 0;}")
    }

    /// Can the value-printing runtime compile under the currently chosen
    /// mode and the exact driver flags `compile_args` will pass? Probing the
    /// full argument vector rejects incompatible drivers or missing flags
    /// (such as FTLC's `--all-warnings` or Unix `-lm`) at detection time
    /// instead of on the user's first evaluation.
    fn value_printer_ok(&self) -> bool {
        let dir = match tempfile::tempdir() {
            Ok(d) => d,
            Err(_) => return false,
        };
        let src = dir.path().join("probe.c");
        if std::fs::write(&src, VALUE_PRINTER_PROBE).is_err() {
            return false;
        }
        let exe = dir
            .path()
            .join(format!("probe{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(&self.path);
        cmd.current_dir(dir.path());
        cmd.args(self.compile_args(&src, &exe));
        probe_output(&mut cmd).is_some_and(|c| c.status.is_some_and(|st| st.success()))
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
