//! Workspace-jailed file tree and Jupyter-compatible `.ipynb` persistence
//! (atomic saves, external-modification conflict checks, and
//! `.ipynb_checkpoints` checkpointing/revert).

use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use crate::notebook::format::{Notebook, export_c_from_notebook, import_c_as_notebook};

static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);

const IGNORED_DIRS: &[&str] = &[".git", ".ipynb_checkpoints", "target", "node_modules"];

#[derive(Debug)]
pub(crate) enum FsError {
    BadPath(String),
    NotFound(String),
    AlreadyExists(String),
    Conflict { current_mtime_ms: u64 },
    InvalidContent(String),
    Io(String),
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    /// `"dir"`, `"notebook"`, `"c"`, or `"file"`.
    pub(crate) kind: &'static str,
    pub(crate) size: u64,
    pub(crate) mtime_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeListing {
    pub(crate) root_name: String,
    pub(crate) path: String,
    pub(crate) entries: Vec<TreeEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LoadedNotebook {
    pub(crate) path: String,
    pub(crate) mtime_ms: u64,
    pub(crate) checkpoint_mtime_ms: Option<u64>,
    pub(crate) notebook: Notebook,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SaveReceipt {
    pub(crate) path: String,
    pub(crate) mtime_ms: u64,
    pub(crate) checkpoint_mtime_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceFs {
    root: PathBuf,
}

impl WorkspaceFs {
    pub(crate) fn new(root: PathBuf) -> std::io::Result<Self> {
        let canonical = std::fs::canonicalize(root)?;
        Ok(Self { root: canonical })
    }

    pub(crate) fn root_name(&self) -> String {
        self.root
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// Normalize a client-supplied workspace-relative path (`"a/b/demo.ipynb"`),
    /// rejecting absolute paths, `..`, drive letters, and NUL bytes.
    fn parse_relative(&self, raw: &str) -> Result<PathBuf, FsError> {
        if raw.contains('\0') {
            return Err(FsError::BadPath("path contains NUL byte".into()));
        }
        let normalized = raw.replace('\\', "/");
        let trimmed = normalized.trim().trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(PathBuf::new());
        }
        let mut out = PathBuf::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(part) => {
                    let s = part.to_string_lossy();
                    if s.contains(':') {
                        return Err(FsError::BadPath("invalid path segment".into()));
                    }
                    out.push(part);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(FsError::BadPath(
                        "path escapes the workspace directory".into(),
                    ));
                }
            }
        }
        Ok(out)
    }

    fn rel_to_api(rel: &Path) -> String {
        rel.components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    fn resolve_existing(&self, raw: &str) -> Result<(PathBuf, PathBuf), FsError> {
        let rel = self.parse_relative(raw)?;
        let candidate = self.root.join(&rel);
        if !candidate.exists() {
            return Err(FsError::NotFound(format!(
                "not found: {}",
                Self::rel_to_api(&rel)
            )));
        }
        let canonical =
            std::fs::canonicalize(&candidate).map_err(|e| FsError::Io(e.to_string()))?;
        if !canonical.starts_with(&self.root) {
            return Err(FsError::BadPath(
                "symlink escapes the workspace directory".into(),
            ));
        }
        Ok((rel, canonical))
    }

    fn resolve_for_write(&self, raw: &str) -> Result<(PathBuf, PathBuf), FsError> {
        let rel = self.parse_relative(raw)?;
        if rel.as_os_str().is_empty() {
            return Err(FsError::BadPath("file path cannot be empty".into()));
        }
        // Disallow editing internal checkpoint files directly.
        if rel
            .components()
            .any(|c| matches!(c, Component::Normal(p) if p == ".ipynb_checkpoints"))
        {
            return Err(FsError::BadPath(
                "cannot directly modify .ipynb_checkpoints".into(),
            ));
        }
        let target = self.root.join(&rel);
        let parent = target
            .parent()
            .ok_or_else(|| FsError::BadPath("missing parent directory".into()))?;
        if !parent.exists() {
            return Err(FsError::NotFound("parent directory does not exist".into()));
        }
        let canonical_parent =
            std::fs::canonicalize(parent).map_err(|e| FsError::Io(e.to_string()))?;
        if !canonical_parent.starts_with(&self.root) {
            return Err(FsError::BadPath(
                "target directory escapes the workspace".into(),
            ));
        }
        if target.exists() {
            let canonical_target =
                std::fs::canonicalize(&target).map_err(|e| FsError::Io(e.to_string()))?;
            if !canonical_target.starts_with(&self.root) {
                return Err(FsError::BadPath(
                    "target symlink escapes the workspace".into(),
                ));
            }
            return Ok((rel, canonical_target));
        }
        let file_name = target
            .file_name()
            .ok_or_else(|| FsError::BadPath("missing file name".into()))?;
        Ok((rel, canonical_parent.join(file_name)))
    }

    pub(crate) fn list_dir(&self, raw_path: &str) -> Result<TreeListing, FsError> {
        let (rel, abs) = self.resolve_existing(raw_path)?;
        if !abs.is_dir() {
            return Err(FsError::BadPath("path is not a directory".into()));
        }
        let mut entries = Vec::new();
        let read_dir = std::fs::read_dir(&abs).map_err(|e| FsError::Io(e.to_string()))?;
        for entry in read_dir.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(canonical) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !canonical.starts_with(&self.root) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&canonical) else {
                continue;
            };
            let is_dir = meta.is_dir();
            if is_dir && IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            let kind = if is_dir {
                "dir"
            } else if name.to_ascii_lowercase().ends_with(".ipynb") {
                "notebook"
            } else if name.to_ascii_lowercase().ends_with(".c")
                || name.to_ascii_lowercase().ends_with(".h")
            {
                "c"
            } else {
                "file"
            };
            let child_rel = rel.join(&name);
            entries.push(TreeEntry {
                name,
                path: Self::rel_to_api(&child_rel),
                kind,
                size: if is_dir { 0 } else { meta.len() },
                mtime_ms: mtime_ms(&meta),
            });
        }
        entries.sort_by(|a, b| {
            let a_dir = a.kind == "dir";
            let b_dir = b.kind == "dir";
            b_dir.cmp(&a_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(TreeListing {
            root_name: self.root_name(),
            path: Self::rel_to_api(&rel),
            entries,
        })
    }

    pub(crate) fn load_notebook(&self, raw_path: &str) -> Result<LoadedNotebook, FsError> {
        let (rel, abs) = self.resolve_existing(raw_path)?;
        if !abs.is_file() {
            return Err(FsError::BadPath("path is not a file".into()));
        }
        let text = std::fs::read_to_string(&abs).map_err(|e| FsError::Io(e.to_string()))?;
        let meta = std::fs::metadata(&abs).map_err(|e| FsError::Io(e.to_string()))?;
        let notebook = if abs
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
        {
            Notebook::from_json_str(&text).map_err(|e| FsError::InvalidContent(format!("{e:#}")))?
        } else {
            let name = abs
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("imported.c");
            import_c_as_notebook(name, &text)
        };
        let checkpoint_mtime_ms = checkpoint_path(&abs)
            .and_then(|cp| std::fs::metadata(cp).ok())
            .map(|m| mtime_ms(&m));
        Ok(LoadedNotebook {
            path: Self::rel_to_api(&rel),
            mtime_ms: mtime_ms(&meta),
            checkpoint_mtime_ms,
            notebook,
        })
    }

    pub(crate) fn create_notebook(
        &self,
        dir_raw: &str,
        requested_name: Option<&str>,
        initial: Option<Notebook>,
        auto_rename: bool,
    ) -> Result<LoadedNotebook, FsError> {
        let (dir_rel, dir_abs) = self.resolve_existing(dir_raw)?;
        if !dir_abs.is_dir() {
            return Err(FsError::BadPath("target path is not a directory".into()));
        }
        let name = match requested_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => {
                let stem = name
                    .strip_suffix(".ipynb")
                    .or_else(|| name.strip_suffix(".IPYNB"))
                    .unwrap_or(name);
                let with_ext = format!("{stem}.ipynb");
                validate_single_segment(&with_ext)?;
                if auto_rename {
                    unique_notebook_name(&dir_abs, stem)
                } else {
                    if dir_abs.join(&with_ext).exists() {
                        return Err(FsError::AlreadyExists(format!("{with_ext} already exists")));
                    }
                    with_ext
                }
            }
            None => next_untitled_name(&dir_abs),
        };
        let rel = dir_rel.join(&name);
        let rel_str = Self::rel_to_api(&rel);
        let mut nb = initial.unwrap_or_else(Notebook::empty);
        nb.normalize();
        let receipt = self.save_notebook(&rel_str, &nb, None, true, true)?;
        Ok(LoadedNotebook {
            path: receipt.path,
            mtime_ms: receipt.mtime_ms,
            checkpoint_mtime_ms: receipt.checkpoint_mtime_ms,
            notebook: nb,
        })
    }

    pub(crate) fn create_dir(&self, parent_raw: &str, name: &str) -> Result<TreeEntry, FsError> {
        let name = name.trim();
        validate_single_segment(name)?;
        let (dir_rel, dir_abs) = self.resolve_existing(parent_raw)?;
        if !dir_abs.is_dir() {
            return Err(FsError::BadPath("target path is not a directory".into()));
        }
        let target = dir_abs.join(name);
        if target.exists() {
            return Err(FsError::AlreadyExists(format!("{name} already exists")));
        }
        std::fs::create_dir(&target).map_err(|e| FsError::Io(e.to_string()))?;
        let meta = std::fs::metadata(&target).map_err(|e| FsError::Io(e.to_string()))?;
        Ok(TreeEntry {
            name: name.to_string(),
            path: Self::rel_to_api(&dir_rel.join(name)),
            kind: "dir",
            size: 0,
            mtime_ms: mtime_ms(&meta),
        })
    }

    /// Jupyter-style atomic save:
    /// - checks `expected_mtime_ms` unless `force` is set (returning `Conflict`
    ///   when the file changed externally on disk);
    /// - writes via same-directory temp file + rename;
    /// - updates `.ipynb_checkpoints/<stem>-checkpoint.ipynb` only when
    ///   `create_checkpoint` is true (explicit Ctrl+S), leaving checkpoints
    ///   untouched on periodic autosaves.
    pub(crate) fn save_notebook(
        &self,
        raw_path: &str,
        notebook: &Notebook,
        expected_mtime_ms: Option<u64>,
        force: bool,
        create_checkpoint: bool,
    ) -> Result<SaveReceipt, FsError> {
        let (rel, abs) = self.resolve_for_write(raw_path)?;
        if let Some(expected) = expected_mtime_ms
            && !force
            && abs.exists()
        {
            let current = std::fs::metadata(&abs)
                .map(|m| mtime_ms(&m))
                .map_err(|e| FsError::Io(e.to_string()))?;
            if current != expected {
                return Err(FsError::Conflict {
                    current_mtime_ms: current,
                });
            }
        }
        let json = notebook
            .to_pretty_json()
            .map_err(|e| FsError::InvalidContent(format!("{e:#}")))?;
        atomic_write(&abs, json.as_bytes())?;
        let meta = std::fs::metadata(&abs).map_err(|e| FsError::Io(e.to_string()))?;

        let checkpoint_mtime_ms = if create_checkpoint {
            if let Some(cp) = checkpoint_path(&abs) {
                if let Some(cp_dir) = cp.parent() {
                    std::fs::create_dir_all(cp_dir).map_err(|e| FsError::Io(e.to_string()))?;
                }
                atomic_write(&cp, json.as_bytes())?;
                std::fs::metadata(&cp).ok().map(|m| mtime_ms(&m))
            } else {
                None
            }
        } else {
            checkpoint_path(&abs)
                .and_then(|cp| std::fs::metadata(cp).ok())
                .map(|m| mtime_ms(&m))
        };

        Ok(SaveReceipt {
            path: Self::rel_to_api(&rel),
            mtime_ms: mtime_ms(&meta),
            checkpoint_mtime_ms,
        })
    }

    pub(crate) fn revert_checkpoint(&self, raw_path: &str) -> Result<LoadedNotebook, FsError> {
        let (rel, abs) = self.resolve_existing(raw_path)?;
        let cp = checkpoint_path(&abs)
            .filter(|p| p.is_file())
            .ok_or_else(|| FsError::NotFound("no checkpoint found for this notebook".into()))?;
        let text = std::fs::read_to_string(&cp).map_err(|e| FsError::Io(e.to_string()))?;
        let nb = Notebook::from_json_str(&text)
            .map_err(|e| FsError::InvalidContent(format!("{e:#}")))?;
        atomic_write(&abs, text.as_bytes())?;
        let meta = std::fs::metadata(&abs).map_err(|e| FsError::Io(e.to_string()))?;
        let cp_meta = std::fs::metadata(&cp).ok().map(|m| mtime_ms(&m));
        Ok(LoadedNotebook {
            path: Self::rel_to_api(&rel),
            mtime_ms: mtime_ms(&meta),
            checkpoint_mtime_ms: cp_meta,
            notebook: nb,
        })
    }

    pub(crate) fn rename(&self, from_raw: &str, to_raw: &str) -> Result<String, FsError> {
        let (_, from_abs) = self.resolve_existing(from_raw)?;
        let (to_rel, to_abs) = self.resolve_for_write(to_raw)?;
        if to_abs.exists() {
            return Err(FsError::AlreadyExists(format!(
                "{} already exists",
                Self::rel_to_api(&to_rel)
            )));
        }
        let old_cp = checkpoint_path(&from_abs).filter(|p| p.is_file());
        std::fs::rename(&from_abs, &to_abs).map_err(|e| FsError::Io(e.to_string()))?;
        if let (Some(src_cp), Some(dst_cp)) = (old_cp, checkpoint_path(&to_abs)) {
            if let Some(cp_dir) = dst_cp.parent() {
                let _ = std::fs::create_dir_all(cp_dir);
            }
            let _ = std::fs::rename(src_cp, dst_cp);
        }
        Ok(Self::rel_to_api(&to_rel))
    }

    pub(crate) fn delete(&self, raw_path: &str) -> Result<(), FsError> {
        let (rel, abs) = self.resolve_existing(raw_path)?;
        if rel.as_os_str().is_empty() {
            return Err(FsError::BadPath("cannot delete workspace root".into()));
        }
        if abs.is_dir() {
            std::fs::remove_dir(&abs)
                .map_err(|e| FsError::Io(format!("cannot remove folder: {e}")))?;
        } else {
            if let Some(cp) = checkpoint_path(&abs).filter(|p| p.is_file()) {
                let _ = std::fs::remove_file(cp);
            }
            std::fs::remove_file(&abs).map_err(|e| FsError::Io(e.to_string()))?;
        }
        Ok(())
    }

    pub(crate) fn import_file(
        &self,
        dir_raw: &str,
        filename: &str,
        content: &str,
    ) -> Result<LoadedNotebook, FsError> {
        let filename = filename.trim();
        validate_single_segment(filename)?;
        let (dir_rel, dir_abs) = self.resolve_existing(dir_raw)?;
        if !dir_abs.is_dir() {
            return Err(FsError::BadPath("target path is not a directory".into()));
        }
        let lower = filename.to_ascii_lowercase();
        let (stem, nb) = if lower.ends_with(".ipynb") {
            let nb = Notebook::from_json_str(content)
                .map_err(|e| FsError::InvalidContent(format!("{e:#}")))?;
            let stem = &filename[..filename.len() - ".ipynb".len()];
            (stem.to_string(), nb)
        } else if lower.ends_with(".c") || lower.ends_with(".h") || lower.ends_with(".csh") {
            let stem = Path::new(filename)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("imported");
            (stem.to_string(), import_c_as_notebook(filename, content))
        } else {
            return Err(FsError::InvalidContent(
                "only .ipynb, .c, .h, or .csh files can be imported".into(),
            ));
        };
        let target_name = unique_notebook_name(&dir_abs, &stem);
        let rel_str = Self::rel_to_api(&dir_rel.join(&target_name));
        let receipt = self.save_notebook(&rel_str, &nb, None, true, true)?;
        Ok(LoadedNotebook {
            path: receipt.path,
            mtime_ms: receipt.mtime_ms,
            checkpoint_mtime_ms: receipt.checkpoint_mtime_ms,
            notebook: nb,
        })
    }

    pub(crate) fn export_file(
        &self,
        raw_path: &str,
        format: &str,
    ) -> Result<(String, &'static str, String), FsError> {
        let loaded = self.load_notebook(raw_path)?;
        let stem = Path::new(&loaded.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("notebook");
        match format {
            "c" => Ok((
                format!("{stem}.c"),
                "text/x-csrc; charset=utf-8",
                export_c_from_notebook(&loaded.notebook),
            )),
            "ipynb" => {
                let body = loaded
                    .notebook
                    .to_pretty_json()
                    .map_err(|e| FsError::InvalidContent(format!("{e:#}")))?;
                Ok((
                    format!("{stem}.ipynb"),
                    "application/x-ipynb+json; charset=utf-8",
                    body,
                ))
            }
            _ => Err(FsError::BadPath("unsupported export format".into())),
        }
    }
}

fn validate_single_segment(name: &str) -> Result<(), FsError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
    {
        return Err(FsError::BadPath("invalid file or folder name".into()));
    }
    Ok(())
}

fn next_untitled_name(dir: &Path) -> String {
    unique_notebook_name(dir, "Untitled")
}

fn unique_notebook_name(dir: &Path, stem: &str) -> String {
    let first = format!("{stem}.ipynb");
    if !dir.join(&first).exists() {
        return first;
    }
    for n in 1..10_000 {
        let cand = format!("{stem}{n}.ipynb");
        if !dir.join(&cand).exists() {
            return cand;
        }
    }
    format!("{stem}-{}.ipynb", SAVE_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn checkpoint_path(notebook_abs: &Path) -> Option<PathBuf> {
    let parent = notebook_abs.parent()?;
    let stem = notebook_abs.file_stem()?.to_str()?;
    Some(
        parent
            .join(".ipynb_checkpoints")
            .join(format!("{stem}-checkpoint.ipynb")),
    )
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), FsError> {
    let parent = target
        .parent()
        .ok_or_else(|| FsError::BadPath("missing parent directory".into()))?;
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".c-shell-save-{}-{seq}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(FsError::Io(e.to_string()));
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(FsError::Io(e.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook::format::Cell;

    #[test]
    fn rejects_path_traversal_and_symlink_escapes() {
        let workspace = tempfile::tempdir().unwrap();
        let fs = WorkspaceFs::new(workspace.path().to_path_buf()).unwrap();

        assert!(matches!(fs.list_dir(".."), Err(FsError::BadPath(_))));
        assert!(matches!(
            fs.load_notebook("../secret.ipynb"),
            Err(FsError::BadPath(_))
        ));
        assert!(matches!(
            fs.save_notebook("/etc/evil.ipynb", &Notebook::empty(), None, true, false),
            Err(FsError::NotFound(_) | FsError::BadPath(_))
        ));
        assert!(matches!(
            fs.save_notebook("a/../b.ipynb", &Notebook::empty(), None, true, false),
            Err(FsError::BadPath(_))
        ));

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("outside.ipynb");
            std::fs::write(&secret, Notebook::empty().to_pretty_json().unwrap()).unwrap();
            let link = workspace.path().join("escape.ipynb");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert!(matches!(
                fs.load_notebook("escape.ipynb"),
                Err(FsError::BadPath(_))
            ));
            assert!(matches!(
                fs.save_notebook("escape.ipynb", &Notebook::empty(), None, true, false),
                Err(FsError::BadPath(_))
            ));
        }
    }

    #[test]
    fn jupyter_save_conflict_autosave_and_checkpoint_revert_flow() {
        let workspace = tempfile::tempdir().unwrap();
        let fs = WorkspaceFs::new(workspace.path().to_path_buf()).unwrap();

        let created = fs.create_notebook("", None, None, false).unwrap();
        assert_eq!(created.path, "Untitled.ipynb");
        assert!(created.checkpoint_mtime_ms.is_some());

        // Second untitled increments to Untitled1.ipynb.
        let second = fs.create_notebook("", None, None, false).unwrap();
        assert_eq!(second.path, "Untitled1.ipynb");

        // Explicit save updates checkpoint.
        let mut v1 = created.notebook.clone();
        v1.cells = vec![Cell::code("int x = 1;")];
        let saved = fs
            .save_notebook(&created.path, &v1, Some(created.mtime_ms), false, true)
            .unwrap();
        assert!(saved.checkpoint_mtime_ms.is_some());

        // Autosave writes main file WITHOUT overwriting checkpoint.
        let mut v2 = v1.clone();
        v2.cells = vec![Cell::code("int x = 2;")];
        let auto = fs
            .save_notebook(&created.path, &v2, Some(saved.mtime_ms), false, false)
            .unwrap();
        let on_disk = fs.load_notebook(&created.path).unwrap();
        assert_eq!(on_disk.notebook.cells[0].source.as_str(), "int x = 2;");

        // Stale expected_mtime_ms triggers 409 Conflict unless forced.
        let conflict = fs.save_notebook(&created.path, &v1, Some(1), false, false);
        assert!(matches!(conflict, Err(FsError::Conflict { .. })));

        // Revert restores the last explicit checkpoint (v1, not autosaved v2).
        let reverted = fs.revert_checkpoint(&created.path).unwrap();
        assert_eq!(reverted.notebook.cells[0].source.as_str(), "int x = 1;");
        assert!(auto.mtime_ms >= saved.mtime_ms);
    }
}
