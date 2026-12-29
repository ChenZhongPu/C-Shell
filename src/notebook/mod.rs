//! Structured Jupyter-compatible C notebook engine for `c-shell --web`.
//!
//! Keeps notebook persistence (`.ipynb` nbformat v4.5, checkpoints, atomic
//! saves), C cell splitting, workspace file-tree sandboxing, and the
//! structured execution kernel cleanly isolated from the PTY terminal path in
//! `web.rs`.

pub(crate) mod format;
pub(crate) mod fs;
pub(crate) mod kernel;
pub(crate) mod split;
