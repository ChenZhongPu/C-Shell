//! Standard Jupyter `.ipynb` (nbformat v4.5) serialization plus `.c` export
//! and import helpers.

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use crate::codegen;
use crate::eval;
use crate::magic;
use crate::notebook::split::{ChunkKind, split_cell};

/// A Jupyter nbformat v4 `source` / `text` field.
///
/// The nbformat specification permits either a single string or an array of
/// line strings on input; canonical Jupyter output serializes as an array of
/// lines (each ending with `\n` except possibly the last) for clean diffs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MultilineText(pub(crate) String);

impl MultilineText {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for MultilineText {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for MultilineText {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl Serialize for MultilineText {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let lines = split_nbformat_lines(&self.0);
        lines.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MultilineText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Single(String),
            Lines(Vec<String>),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Single(s) => Ok(Self(s)),
            Raw::Lines(lines) => Ok(Self(lines.concat())),
        }
    }
}

pub(crate) fn split_nbformat_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n').map(str::to_string).collect()
}

pub(crate) fn random_cell_id() -> String {
    let mut bytes = [0_u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return "cell0001".to_string();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn default_nbformat() -> u32 {
    4
}

fn default_nbformat_minor() -> u32 {
    5
}

fn default_cell_id() -> String {
    random_cell_id()
}

fn default_metadata_object() -> Value {
    Value::Object(Map::new())
}

pub(crate) fn default_notebook_metadata() -> Value {
    json!({
        "kernelspec": {
            "display_name": "C (c-shell)",
            "language": "c",
            "name": "c-shell"
        },
        "language_info": {
            "name": "c",
            "file_extension": ".c",
            "mimetype": "text/x-csrc"
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CellType {
    Code,
    Markdown,
    Raw,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Cell {
    #[serde(default = "default_cell_id")]
    pub(crate) id: String,
    pub(crate) cell_type: CellType,
    #[serde(default = "default_metadata_object")]
    pub(crate) metadata: Value,
    #[serde(default)]
    pub(crate) source: MultilineText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution_count: Option<Option<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) outputs: Option<Vec<Value>>,
}

impl Cell {
    pub(crate) fn code(source: impl Into<String>) -> Self {
        Self {
            id: random_cell_id(),
            cell_type: CellType::Code,
            metadata: default_metadata_object(),
            source: MultilineText(source.into()),
            execution_count: Some(None),
            outputs: Some(Vec::new()),
        }
    }

    pub(crate) fn markdown(source: impl Into<String>) -> Self {
        Self {
            id: random_cell_id(),
            cell_type: CellType::Markdown,
            metadata: default_metadata_object(),
            source: MultilineText(source.into()),
            execution_count: None,
            outputs: None,
        }
    }

    /// Ensure nbformat v4 invariants: code cells always carry `execution_count`
    /// and `outputs`, whereas markdown/raw cells omit both.
    pub(crate) fn normalize(&mut self) {
        if self.id.trim().is_empty() {
            self.id = random_cell_id();
        }
        if !self.metadata.is_object() {
            self.metadata = default_metadata_object();
        }
        match self.cell_type {
            CellType::Code => {
                if self.execution_count.is_none() {
                    self.execution_count = Some(None);
                }
                if self.outputs.is_none() {
                    self.outputs = Some(Vec::new());
                }
            }
            CellType::Markdown | CellType::Raw => {
                self.execution_count = None;
                self.outputs = None;
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Notebook {
    #[serde(default = "default_nbformat")]
    pub(crate) nbformat: u32,
    #[serde(default = "default_nbformat_minor")]
    pub(crate) nbformat_minor: u32,
    #[serde(default = "default_notebook_metadata")]
    pub(crate) metadata: Value,
    #[serde(default)]
    pub(crate) cells: Vec<Cell>,
}

impl Notebook {
    pub(crate) fn empty() -> Self {
        Self {
            nbformat: 4,
            nbformat_minor: 5,
            metadata: default_notebook_metadata(),
            cells: vec![Cell::code("")],
        }
    }

    pub(crate) fn normalize(&mut self) {
        if self.nbformat == 0 {
            self.nbformat = 4;
        }
        if self.nbformat == 4 && self.nbformat_minor < 5 {
            self.nbformat_minor = 5;
        }
        if !self.metadata.is_object() {
            self.metadata = default_notebook_metadata();
        }
        if let Some(obj) = self.metadata.as_object_mut() {
            obj.entry("kernelspec").or_insert_with(|| {
                json!({
                    "display_name": "C (c-shell)",
                    "language": "c",
                    "name": "c-shell"
                })
            });
            obj.entry("language_info").or_insert_with(|| {
                json!({
                    "name": "c",
                    "file_extension": ".c",
                    "mimetype": "text/x-csrc"
                })
            });
        }
        for cell in &mut self.cells {
            cell.normalize();
        }
    }

    pub(crate) fn from_json_str(text: &str) -> Result<Self> {
        let mut nb: Self = serde_json::from_str(text).context("invalid .ipynb JSON")?;
        nb.normalize();
        Ok(nb)
    }

    pub(crate) fn to_pretty_json(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.normalize();
        let mut out = serde_json::to_string_pretty(&copy).context("cannot serialize .ipynb")?;
        out.push('\n');
        Ok(out)
    }
}

/// Build standard nbformat v4 `stream` output (`stdout` or `stderr`).
pub(crate) fn output_stream(name: &str, text: &str) -> Value {
    json!({
        "output_type": "stream",
        "name": name,
        "text": split_nbformat_lines(text),
    })
}

/// Build standard nbformat v4 `execute_result` output for `Out[n]`.
pub(crate) fn output_execute_result(execution_count: usize, plain: &str) -> Value {
    let mut data = BTreeMap::new();
    data.insert("text/plain", split_nbformat_lines(plain));
    json!({
        "output_type": "execute_result",
        "execution_count": execution_count,
        "data": data,
        "metadata": {},
    })
}

/// Build standard nbformat v4 `error` output for compile/runtime failures.
pub(crate) fn output_error(ename: &str, evalue: &str, traceback: Vec<String>) -> Value {
    json!({
        "output_type": "error",
        "ename": ename,
        "evalue": evalue,
        "traceback": traceback,
    })
}

/// Build a `display_data` output for structured c-shell notices/warnings so
/// standard Jupyter viewers render `text/plain` while `c-shell`'s UI can style
/// warnings and notes distinctly.
pub(crate) fn output_notice(kind: &str, text: &str) -> Value {
    json!({
        "output_type": "display_data",
        "data": {
            "text/plain": split_nbformat_lines(text),
        },
        "metadata": {
            "c_shell": {
                "kind": kind
            }
        }
    })
}

pub(crate) fn output_code_source(lang: &str, code: &str) -> Value {
    json!({
        "output_type": "display_data",
        "data": {
            "text/plain": split_nbformat_lines(code),
            "text/x-csrc": split_nbformat_lines(code),
        },
        "metadata": {
            "c_shell": {
                "kind": "source",
                "language": lang
            }
        }
    })
}

/// Assemble a standalone, compilable `.c` program from all code cells in a
/// notebook. Top-level `#include`/`#define`/type/function items go at file
/// scope; statements and expressions go inside `main(void)`.
pub(crate) fn export_c_from_notebook(nb: &Notebook) -> String {
    let mut file_items = Vec::new();
    let mut body_items = Vec::new();

    for cell in &nb.cells {
        if cell.cell_type != CellType::Code {
            continue;
        }
        for chunk in split_cell(cell.source.as_str()) {
            let trimmed = chunk.text.trim();
            if trimmed.is_empty() || chunk.kind == ChunkKind::Magic {
                continue;
            }
            if eval::looks_file_scope(trimmed) {
                file_items.push(trimmed.to_string());
            } else if trimmed.ends_with(';') || trimmed.ends_with('}') {
                body_items.push(trimmed.to_string());
            } else {
                body_items.push(format!("(void)({trimmed});"));
            }
        }
    }

    let mut out = String::from(codegen::HEADERS);
    if !file_items.is_empty() {
        out.push('\n');
        for item in &file_items {
            out.push_str(item);
            out.push('\n');
        }
    }
    out.push_str("\nint main(void)\n{\n");
    for stmt in &body_items {
        for line in stmt.lines() {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("    return 0;\n}\n");
    magic::format_c(&out)
}

/// Convert a `.c` source file into a notebook by placing a brief Markdown
/// header and splitting top-level items cleanly into code cells.
pub(crate) fn import_c_as_notebook(filename: &str, source: &str) -> Notebook {
    let title = format!("# {filename}");
    let trimmed = source.trim();
    let cells = if trimmed.is_empty() {
        vec![Cell::markdown(title), Cell::code("")]
    } else {
        vec![Cell::markdown(title), Cell::code(trimmed)]
    };
    let mut nb = Notebook {
        nbformat: 4,
        nbformat_minor: 5,
        metadata: default_notebook_metadata(),
        cells,
    };
    nb.normalize();
    nb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipynb_round_trips_both_string_and_array_sources() {
        let raw = r##"{
            "nbformat": 4,
            "nbformat_minor": 4,
            "metadata": {"custom": 1},
            "cells": [
                {"cell_type": "markdown", "metadata": {}, "source": "# Title\nHello"},
                {"cell_type": "code", "metadata": {}, "source": ["int x = 1;\n", "x + 2"], "execution_count": 3, "outputs": []}
            ]
        }"##;
        let nb = Notebook::from_json_str(raw).expect("parse ipynb");
        assert_eq!(nb.nbformat, 4);
        assert_eq!(nb.nbformat_minor, 5);
        assert_eq!(nb.metadata["custom"], 1);
        assert_eq!(nb.metadata["kernelspec"]["language"], "c");
        assert_eq!(nb.cells.len(), 2);
        assert_eq!(nb.cells[0].source.as_str(), "# Title\nHello");
        assert!(nb.cells[0].execution_count.is_none());
        assert_eq!(nb.cells[1].source.as_str(), "int x = 1;\nx + 2");
        assert_eq!(nb.cells[1].execution_count, Some(Some(3)));

        let serialized = nb.to_pretty_json().expect("serialize ipynb");
        let reparsed = Notebook::from_json_str(&serialized).expect("reparse");
        assert_eq!(reparsed.cells[0].source.as_str(), "# Title\nHello");
        assert_eq!(reparsed.cells[1].source.as_str(), "int x = 1;\nx + 2");
    }

    #[test]
    fn export_c_separates_file_scope_from_main_body_and_skips_magics() {
        let mut nb = Notebook::empty();
        nb.cells = vec![
            Cell::markdown("# Demo"),
            Cell::code(
                "#define MUL 3\nint add(int a, int b) { return a + b; }\n%type add\nint r = add(2, 5);\nr * MUL",
            ),
        ];
        let c = export_c_from_notebook(&nb);
        assert!(c.contains("#define MUL 3"), "{c}");
        assert!(c.contains("int add(int a, int b)"), "{c}");
        assert!(c.contains("int main(void)"), "{c}");
        assert!(c.contains("int r = add(2, 5);"), "{c}");
        assert!(c.contains("(void)(r * MUL);"), "{c}");
        assert!(!c.contains("%type"), "{c}");
    }
}
