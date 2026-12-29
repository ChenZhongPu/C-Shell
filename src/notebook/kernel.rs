//! Structured Notebook kernel wrapping `Session` + `Evaluator` on a dedicated
//! worker thread so Axum stays async and cancellation works via `proc`.

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::codegen;
use crate::editor;
use crate::eval::{Eval, Evaluator};
use crate::i18n::Language;
use crate::magic;
use crate::notebook::format::{
    output_code_source, output_error, output_execute_result, output_notice, output_stream,
};
use crate::notebook::split::{ChunkKind, remap_chunk_diagnostics, split_cell};
use crate::proc;
use crate::session::Session;
use crate::toolchain::Toolchain;
use crate::ui::{BufferSink, OutputSink, Ui};

#[derive(Clone, Debug)]
pub(crate) struct KernelConfig {
    pub(crate) cc: Option<String>,
    pub(crate) std: Option<String>,
    pub(crate) timeout: Duration,
    pub(crate) resident: bool,
    pub(crate) fallback_hint: Option<String>,
    pub(crate) language: Language,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct KernelStatus {
    pub(crate) initialized: bool,
    pub(crate) busy: bool,
    pub(crate) resident: bool,
    pub(crate) compiler: String,
    pub(crate) execution_count: usize,
    pub(crate) fallback_hint: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ExecuteResponse {
    pub(crate) ok: bool,
    pub(crate) execution_count: usize,
    pub(crate) duration_ms: u64,
    pub(crate) outputs: Vec<Value>,
    pub(crate) status: KernelStatus,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CompleteResponse {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) candidates: Vec<String>,
}

struct LiveKernel {
    session: Session,
    ev: Evaluator,
    ui: Ui,
    fallback_hint: Option<String>,
}

impl LiveKernel {
    fn spawn(cfg: &KernelConfig) -> Result<Self> {
        let tc = Toolchain::detect_for(cfg.cc.as_deref(), cfg.std.as_deref(), cfg.resident)?;
        let mut ev = Evaluator::new(tc, cfg.timeout)?;
        if cfg.resident {
            ev.enable_resident()?;
        }
        // Notebook cells run asynchronously in the web server process; never
        // inherit the server's own controlling terminal stdin/stdout.
        ev.set_stream_output(false);
        ev.set_program_stdin(false);
        let ui = Ui {
            color: false,
            hyperlinks: false,
            language: cfg.language,
        };
        Ok(Self {
            session: Session::default(),
            ev,
            ui,
            fallback_hint: cfg.fallback_hint.clone(),
        })
    }

    fn status(&self, busy: bool) -> KernelStatus {
        KernelStatus {
            initialized: true,
            busy,
            resident: self.ev.is_resident(),
            compiler: self.ev.tc().describe(),
            execution_count: self.session.counter,
            fallback_hint: self.fallback_hint.clone(),
            error: None,
        }
    }

    fn execute_cell(&mut self, code: &str) -> Result<ExecuteResponse> {
        let started = Instant::now();
        let chunks = split_cell(code);
        if chunks.is_empty() {
            return Ok(ExecuteResponse {
                ok: true,
                execution_count: self.session.counter,
                duration_ms: 0,
                outputs: Vec::new(),
                status: self.status(false),
            });
        }

        let mut outputs: Vec<Value> = Vec::new();
        let mut all_ok = true;
        let has_only_reset = chunks.len() == 1
            && chunks[0].kind == ChunkKind::Magic
            && chunks[0]
                .text
                .trim()
                .trim_start_matches('%')
                .split_whitespace()
                .next()
                == Some("reset");
        let cell_exec_count = if has_only_reset {
            0
        } else {
            let n = self.session.counter + 1;
            self.session.counter = n;
            self.session.remember_input(n, code);
            n
        };

        for chunk in chunks {
            proc::begin_input();
            let mut sink = BufferSink::default();
            match chunk.kind {
                ChunkKind::Magic => {
                    let cmd_name = chunk
                        .text
                        .trim()
                        .trim_start_matches('%')
                        .split_whitespace()
                        .next()
                        .unwrap_or("");
                    if matches!(cmd_name, "quit" | "exit" | "q") {
                        outputs.push(output_notice(
                            "note",
                            "Use the toolbar Restart button to reset the notebook kernel.",
                        ));
                        continue;
                    }
                    if cmd_name == "clear" {
                        outputs.push(output_notice(
                            "note",
                            "Use Clear Outputs in the toolbar to clear cell outputs.",
                        ));
                        continue;
                    }
                    match magic::handle_with_sink(
                        &chunk.text,
                        &mut self.session,
                        &mut self.ev,
                        &self.ui,
                        &mut sink,
                    )? {
                        magic::Action::Quit => {}
                        magic::Action::Prefill(_) => {
                            sink.error_line(&self.ui.text("edit-interactive-only"));
                            all_ok = false;
                        }
                        magic::Action::Continue(ok) => {
                            if !ok {
                                all_ok = false;
                            }
                        }
                    }
                    flush_sink(&sink, cell_exec_count, chunk.start_line, &mut outputs);
                    if !all_ok {
                        break;
                    }
                }
                ChunkKind::C => {
                    let external_warning = crate::warn_external_replay_with_sink(
                        &chunk.text,
                        &self.session,
                        &self.ev,
                        &self.ui,
                        &mut sink,
                    );

                    match self.ev.eval(&self.session, &chunk.text)? {
                        Eval::CompileError(diag) => {
                            let remapped =
                                remap_chunk_diagnostics(diag.trim_end(), chunk.start_line);
                            sink.error_line(&remapped);
                            all_ok = false;
                            flush_sink(&sink, cell_exec_count, chunk.start_line, &mut outputs);
                            break;
                        }
                        Eval::Done(mut outcome) => {
                            if !outcome.warnings.is_empty() {
                                outcome.warnings =
                                    remap_chunk_diagnostics(&outcome.warnings, chunk.start_line);
                            }
                            let ok = crate::finish_input_with_sink(
                                &chunk.text,
                                *outcome,
                                &mut self.session,
                                &self.ui,
                                external_warning,
                                &mut sink,
                            );
                            flush_sink(&sink, cell_exec_count, chunk.start_line, &mut outputs);
                            if !ok {
                                all_ok = false;
                                break;
                            }
                        }
                    }
                }
            }
        }

        Ok(ExecuteResponse {
            ok: all_ok,
            execution_count: cell_exec_count,
            duration_ms: started.elapsed().as_millis() as u64,
            outputs,
            status: self.status(false),
        })
    }

    fn restart(&mut self) -> KernelStatus {
        self.ev.reset(&mut self.session);
        self.status(false)
    }

    fn complete(&self, line: &str, utf16_pos: usize) -> CompleteResponse {
        complete_utf16(line, utf16_pos, &self.session.identifiers())
    }

    fn export_session_c(&self) -> String {
        magic::format_c(&codegen::build_user_view(&self.session))
    }
}

fn flush_sink(
    sink: &BufferSink,
    execution_count: usize,
    _start_line: usize,
    outputs: &mut Vec<Value>,
) {
    if !sink.warnings.is_empty() {
        for warning in &sink.warnings {
            outputs.push(output_notice("warning", warning));
        }
    }
    if !sink.stdout.is_empty() {
        outputs.push(output_stream("stdout", &sink.stdout));
    }
    for (lang, code) in &sink.sources {
        outputs.push(output_code_source(lang, code));
    }
    if !sink.stderr.is_empty() {
        outputs.push(output_stream("stderr", &sink.stderr));
    }
    if let Some(value) = &sink.value {
        outputs.push(output_execute_result(execution_count, value));
    }
    for note in &sink.notes {
        outputs.push(output_notice("note", note));
    }
    if !sink.errors.is_empty() {
        let joined = sink.errors.join("\n");
        let first_line = joined.lines().next().unwrap_or("Error").to_string();
        let traceback = joined.lines().map(str::to_string).collect();
        outputs.push(output_error("CError", &first_line, traceback));
    }
}

const MAX_LIVE_KERNELS: usize = 8;

/// Manages lazy per-notebook kernels for the local web server.
#[derive(Clone)]
pub(crate) struct KernelManager {
    config: KernelConfig,
    kernels: Arc<Mutex<HashMap<String, Arc<Mutex<LiveKernel>>>>>,
    busy: Arc<Mutex<HashMap<String, bool>>>,
}

impl KernelManager {
    pub(crate) fn new(config: KernelConfig) -> Self {
        Self {
            config,
            kernels: Arc::new(Mutex::new(HashMap::new())),
            busy: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn normalize_id(id: Option<&str>) -> String {
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => "default".to_string(),
        }
    }

    fn get_or_spawn(&self, id: &str) -> Result<Arc<Mutex<LiveKernel>>> {
        let mut map = self.kernels.lock().expect("kernel map");
        if let Some(existing) = map.get(id) {
            return Ok(Arc::clone(existing));
        }
        if map.len() >= MAX_LIVE_KERNELS
            && let Some(evict) = map.keys().find(|k| k.as_str() != id).cloned()
        {
            map.remove(&evict);
        }
        let live = Arc::new(Mutex::new(LiveKernel::spawn(&self.config)?));
        map.insert(id.to_string(), Arc::clone(&live));
        Ok(live)
    }

    pub(crate) fn status(&self, id: Option<&str>) -> KernelStatus {
        let key = Self::normalize_id(id);
        let is_busy = self
            .busy
            .lock()
            .expect("busy map")
            .get(&key)
            .copied()
            .unwrap_or(false);
        let handle = {
            let map = self.kernels.lock().expect("kernel map");
            map.get(&key).cloned()
        };
        if let Some(handle) = handle {
            if let Ok(guard) = handle.try_lock() {
                return guard.status(is_busy);
            }
            return KernelStatus {
                initialized: true,
                busy: true,
                resident: self.config.resident,
                compiler: String::new(),
                execution_count: 0,
                fallback_hint: self.config.fallback_hint.clone(),
                error: None,
            };
        }
        // Lazily initialize on status check only when requested, or report
        // initialized compiler immediately so the top bar shows the toolchain.
        match self.get_or_spawn(&key) {
            Ok(handle) => {
                let guard = handle.lock().expect("kernel lock");
                guard.status(false)
            }
            Err(err) => KernelStatus {
                initialized: false,
                busy: false,
                resident: self.config.resident,
                compiler: String::new(),
                execution_count: 0,
                fallback_hint: self.config.fallback_hint.clone(),
                error: Some(format!("{err:#}")),
            },
        }
    }

    pub(crate) fn execute(&self, id: Option<&str>, code: &str) -> Result<ExecuteResponse> {
        let key = Self::normalize_id(id);
        let handle = self.get_or_spawn(&key)?;
        self.busy
            .lock()
            .expect("busy map")
            .insert(key.clone(), true);
        let result = {
            let mut guard = handle.lock().expect("kernel lock");
            guard.execute_cell(code)
        };
        self.busy.lock().expect("busy map").insert(key, false);
        result
    }

    pub(crate) fn interrupt(&self) {
        proc::request_interrupt();
    }

    pub(crate) fn shutdown_all(&self) {
        proc::request_interrupt();
        if let Ok(mut map) = self.kernels.lock() {
            map.clear();
        }
    }

    pub(crate) fn restart(&self, id: Option<&str>) -> Result<KernelStatus> {
        let key = Self::normalize_id(id);
        let handle = self.get_or_spawn(&key)?;
        let mut guard = handle.lock().expect("kernel lock");
        Ok(guard.restart())
    }

    pub(crate) fn complete(
        &self,
        id: Option<&str>,
        line: &str,
        utf16_pos: usize,
    ) -> Result<CompleteResponse> {
        let key = Self::normalize_id(id);
        let map = self.kernels.lock().expect("kernel map");
        if let Some(handle) = map.get(&key)
            && let Ok(guard) = handle.try_lock()
        {
            return Ok(guard.complete(line, utf16_pos));
        }
        Ok(complete_utf16(line, utf16_pos, &[]))
    }

    pub(crate) fn export_session_c(&self, id: Option<&str>) -> Result<String> {
        let key = Self::normalize_id(id);
        let handle = self.get_or_spawn(&key)?;
        let guard = handle.lock().expect("kernel lock");
        Ok(guard.export_session_c())
    }
}

fn utf16_to_byte_offset(text: &str, utf16_pos: usize) -> usize {
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units >= utf16_pos {
            return byte_idx;
        }
        units += ch.len_utf16();
    }
    text.len()
}

fn byte_to_utf16_offset(text: &str, byte_pos: usize) -> usize {
    let clamped = byte_pos.min(text.len());
    text[..clamped].encode_utf16().count()
}

fn complete_utf16(line: &str, utf16_pos: usize, idents: &[String]) -> CompleteResponse {
    let byte_pos = utf16_to_byte_offset(line, utf16_pos);
    let (byte_start, candidates) = editor::completion_candidates(line, byte_pos, idents);
    CompleteResponse {
        start: byte_to_utf16_offset(line, byte_start),
        end: byte_to_utf16_offset(line, byte_pos),
        candidates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_completion_handles_multibyte_prefixes_safely() {
        let line = "/* 中文 */ pri";
        let utf16_end = line.encode_utf16().count();
        let res = complete_utf16(line, utf16_end, &["my_prime".to_string()]);
        assert!(res.candidates.iter().any(|c| c == "printf"), "{res:?}");
        assert_eq!(res.end, utf16_end);
        assert_eq!(res.end - res.start, 3);
    }

    #[test]
    fn kernel_executes_multi_item_cell_and_preserves_state_across_cells() {
        let mgr = KernelManager::new(KernelConfig {
            cc: None,
            std: None,
            timeout: Duration::from_secs(10),
            resident: false,
            fallback_hint: None,
            language: Language::English,
        });
        let first = mgr
            .execute(
                Some("test"),
                "int add(int a, int b) { return a + b; }\nint base = 40;\nadd(base, 2)",
            )
            .expect("run cell 1");
        assert!(first.ok, "{first:?}");
        assert_eq!(first.execution_count, 1);
        assert!(
            first.outputs.iter().any(|o| {
                o["output_type"] == "execute_result"
                    && o["data"]["text/plain"] == serde_json::json!(["42"])
            }),
            "{:?}",
            first.outputs
        );

        let second = mgr.execute(Some("test"), "%type base").expect("run magic");
        assert!(second.ok, "{second:?}");
        assert_eq!(second.execution_count, 2);
        assert!(
            second.outputs.iter().any(|o| {
                o["output_type"] == "stream" && o["text"] == serde_json::json!(["int\n"])
            }),
            "{:?}",
            second.outputs
        );

        let status = mgr.restart(Some("test")).expect("restart");
        assert_eq!(status.execution_count, 0);
    }
}
