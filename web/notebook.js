"use strict";

// Jupyter-compatible C Notebook workbench for `c-shell --web`, powered by
// CodeMirror 6 (`window.CShellCM`) with workspace file tree, atomic saves,
// `.ipynb_checkpoints`, 2-minute autosave, and .ipynb / .c import & export.

(() => {
  const CM = window.CShellCM;
  const AUTOSAVE_INTERVAL_MS = 120_000;

  let i18n = {};
  try {
    i18n = JSON.parse(document.body.dataset.i18n || "{}");
  } catch {
    i18n = {};
  }
  const t = (key, vars = {}) => {
    let text = i18n[key] || key;
    for (const [k, v] of Object.entries(vars)) {
      text = text.replace(`{$${k}}`, String(v));
    }
    return text;
  };

  // DOM references
  const elSidebar = document.getElementById("nb-sidebar");
  const elFilesTitle = document.getElementById("nb-files-title");
  const elBreadcrumbs = document.getElementById("nb-breadcrumbs");
  const elTree = document.getElementById("nb-tree");
  const elFileInput = document.getElementById("nb-file-input");

  const elDocName = document.getElementById("nb-doc-name");
  const elDirtyDot = document.getElementById("nb-dirty-dot");
  const elSaveState = document.getElementById("nb-save-state");
  const elKernelDot = document.getElementById("nb-kernel-dot");
  const elKernelText = document.getElementById("nb-kernel-text");
  const elHintBanner = document.getElementById("nb-hint-banner");
  const elHintText = document.getElementById("nb-hint-text");
  const btnHintDismiss = document.getElementById("nb-hint-dismiss");
  const elToast = document.getElementById("nb-toast");
  const elScroll = document.getElementById("nb-scroll");
  const elEmpty = document.getElementById("nb-empty");
  const elEmptyTitle = document.getElementById("nb-empty-title");
  const elEmptyHint = document.getElementById("nb-empty-hint");
  const elCells = document.getElementById("nb-cells");

  const btnNew = document.getElementById("nb-btn-new");
  const btnNewDir = document.getElementById("nb-btn-new-dir");
  const btnImport = document.getElementById("nb-btn-import");
  const btnRefresh = document.getElementById("nb-btn-refresh");
  const btnSidebar = document.getElementById("nb-btn-sidebar");
  const btnSave = document.getElementById("nb-btn-save");
  const btnRevert = document.getElementById("nb-btn-revert");
  const btnAddCode = document.getElementById("nb-btn-add-code");
  const btnAddMd = document.getElementById("nb-btn-add-md");
  const btnRun = document.getElementById("nb-btn-run");
  const btnRunAll = document.getElementById("nb-btn-run-all");
  const btnStop = document.getElementById("nb-btn-stop");
  const btnRestart = document.getElementById("nb-btn-restart");
  const btnRestartRunAll = document.getElementById("nb-btn-restart-run-all");
  const btnClear = document.getElementById("nb-btn-clear");
  const btnExportIpynb = document.getElementById("nb-btn-export-ipynb");
  const btnExportC = document.getElementById("nb-btn-export-c");
  const btnEmptyNew = document.getElementById("nb-empty-new");
  const btnEmptyImport = document.getElementById("nb-empty-import");

  const modalConflict = document.getElementById("nb-conflict-modal");
  const elConflictTitle = document.getElementById("nb-conflict-title");
  const elConflictBody = document.getElementById("nb-conflict-body");
  const btnConflictReload = document.getElementById("nb-conflict-reload");
  const btnConflictOverwrite = document.getElementById("nb-conflict-overwrite");
  const btnConflictCancel = document.getElementById("nb-conflict-cancel");

  // Workbench state
  const state = {
    initialized: false,
    basePath: "/",
    currentDir: "",
    rootName: "",
    entries: [],
    currentPath: null,
    mtimeMs: null,
    checkpointMtimeMs: null,
    notebook: null,
    dirty: false,
    saving: false,
    selectedIndex: 0,
    runningIndex: -1,
    busy: false,
    kernelStatus: null,
    editingMarkdown: new Set(),
    editors: new Map(), // cellId -> EditorView
    outputEditors: new Map(), // cellId -> EditorView[]
    durations: new Map(), // cellId -> ms
    autosaveTimer: null,
    pendingSaveCheckpoint: true,
    toastTimer: null,
    hintDismissed: false,
    theme: "dark",
  };

  function currentResolvedTheme() {
    if (window.CShellTheme && typeof window.CShellTheme.getResolved === "function") {
      return window.CShellTheme.getResolved();
    }
    return document.documentElement.dataset.theme === "light" ? "light" : "dark";
  }

  state.theme = currentResolvedTheme();

  const cmThemeCompartment = new CM.Compartment();
  const cmHighlightCompartment = new CM.Compartment();

  // CodeMirror 6 dark & light themes matching c-shell's palette
  const cmDarkHighlight = CM.HighlightStyle.define([
    { tag: CM.tags.keyword, color: "#ff7b72" },
    { tag: [CM.tags.typeName, CM.tags.standard(CM.tags.typeName)], color: "#79c0ff" },
    { tag: [CM.tags.string, CM.tags.special(CM.tags.string)], color: "#a5d6ff" },
    { tag: [CM.tags.number, CM.tags.bool, CM.tags.null], color: "#d2a8ff" },
    { tag: [CM.tags.comment, CM.tags.lineComment, CM.tags.blockComment], color: "#8b949e", fontStyle: "italic" },
    { tag: [CM.tags.function(CM.tags.variableName), CM.tags.function(CM.tags.propertyName)], color: "#55d6be" },
    { tag: [CM.tags.meta, CM.tags.processingInstruction, CM.tags.macroName], color: "#f0b429" },
    { tag: CM.tags.operator, color: "#c9d1d9" },
    { tag: CM.tags.heading, color: "#55d6be", fontWeight: "700" },
    { tag: CM.tags.strong, fontWeight: "700" },
    { tag: CM.tags.emphasis, fontStyle: "italic" },
    { tag: CM.tags.link, color: "#79c0ff" },
  ]);

  const cmLightHighlight = CM.HighlightStyle.define([
    { tag: CM.tags.keyword, color: "#cf222e" },
    { tag: [CM.tags.typeName, CM.tags.standard(CM.tags.typeName)], color: "#0550ae" },
    { tag: [CM.tags.string, CM.tags.special(CM.tags.string)], color: "#0a3069" },
    { tag: [CM.tags.number, CM.tags.bool, CM.tags.null], color: "#8250df" },
    { tag: [CM.tags.comment, CM.tags.lineComment, CM.tags.blockComment], color: "#6e7781", fontStyle: "italic" },
    { tag: [CM.tags.function(CM.tags.variableName), CM.tags.function(CM.tags.propertyName)], color: "#0f766e" },
    { tag: [CM.tags.meta, CM.tags.processingInstruction, CM.tags.macroName], color: "#9a6700" },
    { tag: CM.tags.operator, color: "#24292f" },
    { tag: CM.tags.heading, color: "#0f766e", fontWeight: "700" },
    { tag: CM.tags.strong, fontWeight: "700" },
    { tag: CM.tags.emphasis, fontStyle: "italic" },
    { tag: CM.tags.link, color: "#0969da" },
  ]);

  const cmDarkTheme = CM.EditorView.theme(
    {
      "&": {
        color: "#e6edf3",
        backgroundColor: "transparent",
      },
      ".cm-content": {
        caretColor: "#55d6be",
      },
      ".cm-cursor, .cm-dropCursor": {
        borderLeftColor: "#55d6be",
      },
      "&.cm-focused .cm-selectionBackground, .cm-selectionBackground": {
        backgroundColor: "#264f78",
      },
      ".cm-tooltip": {
        backgroundColor: "#161b22",
        border: "1px solid rgba(255,255,255,0.16)",
        color: "#e6edf3",
        boxShadow: "0 6px 18px rgba(0,0,0,0.4)",
      },
      ".cm-tooltip-autocomplete > ul > li[aria-selected]": {
        backgroundColor: "rgba(85, 214, 190, 0.22)",
        color: "#e6edf3",
      },
    },
    { dark: true },
  );

  const cmLightTheme = CM.EditorView.theme(
    {
      "&": {
        color: "#1f2328",
        backgroundColor: "transparent",
      },
      ".cm-content": {
        caretColor: "#0f766e",
      },
      ".cm-cursor, .cm-dropCursor": {
        borderLeftColor: "#0f766e",
      },
      "&.cm-focused .cm-selectionBackground, .cm-selectionBackground": {
        backgroundColor: "#cce5ff",
      },
      ".cm-tooltip": {
        backgroundColor: "#ffffff",
        border: "1px solid rgba(15,23,42,0.16)",
        color: "#1f2328",
        boxShadow: "0 6px 18px rgba(15,23,42,0.16)",
      },
      ".cm-tooltip-autocomplete > ul > li[aria-selected]": {
        backgroundColor: "rgba(15, 118, 110, 0.14)",
        color: "#0f766e",
      },
    },
    { dark: false },
  );

  function cmThemeExtension(theme) {
    return theme === "light" ? cmLightTheme : cmDarkTheme;
  }

  function cmHighlightExtension(theme) {
    return CM.syntaxHighlighting(
      theme === "light" ? cmLightHighlight : cmDarkHighlight,
    );
  }

  // ---------------- Helpers ----------------

  function joinLines(src) {
    if (Array.isArray(src)) {
      return src.join("");
    }
    return typeof src === "string" ? src : "";
  }

  function splitLines(text) {
    if (!text) {
      return [];
    }
    return text.match(/[^\n]*\n|[^\n]+$/g) || [text];
  }

  function makeCellId() {
    const bytes = new Uint8Array(4);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  }

  function formatTime(ms) {
    if (!ms) {
      return "";
    }
    const d = new Date(ms);
    return d.toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  }

  function showToast(message, isInfo = false) {
    clearTimeout(state.toastTimer);
    elToast.textContent = message;
    elToast.classList.toggle("info", isInfo);
    elToast.hidden = false;
    state.toastTimer = setTimeout(() => {
      elToast.hidden = true;
    }, 5000);
  }

  async function api(method, endpoint, body) {
    const options = {
      method,
      headers: {},
    };
    if (body !== undefined) {
      options.headers["Content-Type"] = "application/json";
      options.body = JSON.stringify(body);
    }
    const resp = await fetch(`${state.basePath}${endpoint}`, options);
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      const err = new Error(data.error || `HTTP ${resp.status}`);
      err.status = resp.status;
      err.data = data;
      throw err;
    }
    return data;
  }

  function kernelId() {
    return state.currentPath || "default";
  }

  function serializeNotebookForSave() {
    if (!state.notebook) {
      return null;
    }
    const cells = state.notebook.cells.map((cell) => {
      const text = getCellText(cell);
      const base = {
        id: cell.id,
        cell_type: cell.cell_type,
        metadata: cell.metadata || {},
        source: splitLines(text),
      };
      if (cell.cell_type === "code") {
        base.execution_count =
          cell.execution_count === undefined ? null : cell.execution_count;
        base.outputs = Array.isArray(cell.outputs) ? cell.outputs : [];
      }
      return base;
    });
    return {
      nbformat: state.notebook.nbformat || 4,
      nbformat_minor: state.notebook.nbformat_minor || 5,
      metadata: state.notebook.metadata || {},
      cells,
    };
  }

  function getCellText(cell) {
    const view = state.editors.get(cell.id);
    if (view) {
      return view.state.doc.toString();
    }
    return joinLines(cell.source);
  }

  function syncAllEditorsToState() {
    if (!state.notebook) {
      return;
    }
    for (const cell of state.notebook.cells) {
      const view = state.editors.get(cell.id);
      if (view) {
        cell.source = splitLines(view.state.doc.toString());
      }
    }
  }

  function markDirty() {
    if (!state.notebook) {
      return;
    }
    state.dirty = true;
    updateHeaderAndToolbar();
  }

  function updateHeaderAndToolbar() {
    const hasNb = Boolean(state.notebook && state.currentPath);
    elDocName.textContent = state.currentPath || "";
    elDirtyDot.hidden = !state.dirty;

    if (!hasNb) {
      elSaveState.textContent = "";
    } else if (state.dirty) {
      elSaveState.textContent = t("web-unsaved");
    } else if (state.lastSaveKind === "autosaved") {
      elSaveState.textContent = `${t("web-autosaved")} ${formatTime(state.mtimeMs)}`;
    } else if (state.checkpointMtimeMs) {
      elSaveState.textContent = `${t("web-saved")} ${formatTime(state.mtimeMs)} · ${t("web-checkpoint")}`;
    } else if (state.mtimeMs) {
      elSaveState.textContent = `${t("web-saved")} ${formatTime(state.mtimeMs)}`;
    }

    btnSave.disabled = !hasNb || state.saving;
    btnRevert.disabled = !hasNb || !state.checkpointMtimeMs || state.saving;
    btnAddCode.disabled = !hasNb;
    btnAddMd.disabled = !hasNb;
    btnRun.disabled = !hasNb || state.busy;
    btnRunAll.disabled = !hasNb || state.busy;
    btnStop.disabled = !hasNb || !state.busy;
    btnRestart.disabled = !hasNb;
    btnRestartRunAll.disabled = !hasNb || state.busy;
    btnClear.disabled = !hasNb;
    btnExportIpynb.disabled = !hasNb;
    btnExportC.disabled = !hasNb;

    const ks = state.kernelStatus;
    if (!ks) {
      elKernelDot.className = "kernel-dot idle";
      elKernelText.textContent = "";
      delete elKernelText.dataset.tooltip;
    } else if (ks.error) {
      elKernelDot.className = "kernel-dot error";
      elKernelText.textContent = `${t("web-kernel-error")}: ${ks.error}`;
      elKernelText.dataset.tooltip = ks.error;
    } else {
      elKernelDot.className = `kernel-dot ${state.busy || ks.busy ? "busy" : "idle"}`;
      elKernelText.textContent = ks.compiler || "C";
      elKernelText.dataset.tooltip = elKernelText.textContent;
    }

    if (ks && ks.fallback_hint && !state.hintDismissed) {
      elHintText.textContent = ks.fallback_hint;
      elHintBanner.hidden = false;
    } else {
      elHintBanner.hidden = true;
    }
  }

  // ---------------- File Tree ----------------

  async function refreshTree(dir = state.currentDir) {
    try {
      const listing = await api(
        "GET",
        `api/tree?path=${encodeURIComponent(dir)}`,
      );
      state.rootName = listing.root_name;
      state.currentDir = listing.path;
      state.entries = listing.entries;
      renderTree();
    } catch (err) {
      showToast(err.message);
    }
  }

  function renderTree() {
    elBreadcrumbs.replaceChildren();
    const parts = state.currentDir ? state.currentDir.split("/") : [];

    const addCrumb = (label, targetPath, isCurrent) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `crumb${isCurrent ? " current" : ""}`;
      btn.textContent = label;
      btn.addEventListener("click", () => refreshTree(targetPath));
      elBreadcrumbs.appendChild(btn);
    };

    addCrumb(state.rootName || "/", "", parts.length === 0);
    let acc = "";
    parts.forEach((part, idx) => {
      const sep = document.createElement("span");
      sep.textContent = "/";
      elBreadcrumbs.appendChild(sep);
      acc = acc ? `${acc}/${part}` : part;
      addCrumb(part, acc, idx === parts.length - 1);
    });

    elTree.replaceChildren();
    if (!state.entries.length) {
      const empty = document.createElement("div");
      empty.className = "tree-empty";
      empty.textContent = t("web-empty-dir");
      elTree.appendChild(empty);
      return;
    }

    for (const entry of state.entries) {
      const row = document.createElement("div");
      row.className = `tree-row${entry.path === state.currentPath ? " active" : ""}`;
      row.setAttribute("role", "treeitem");

      const icon = document.createElement("span");
      icon.className = "tree-icon";
      icon.textContent =
        entry.kind === "dir"
          ? "📁"
          : entry.kind === "notebook"
            ? "📓"
            : entry.kind === "c"
              ? "C"
              : "📄";

      const name = document.createElement("span");
      name.className = "tree-name";
      name.textContent = entry.name;
      name.dataset.tooltip = entry.path;

      const actions = document.createElement("span");
      actions.className = "tree-row-actions";

      if (entry.kind === "notebook") {
        const dl = document.createElement("button");
        dl.type = "button";
        dl.className = "tree-mini-btn";
        dl.textContent = "↓";
        dl.dataset.tooltip = t("web-download");
        dl.setAttribute("aria-label", t("web-download"));
        dl.addEventListener("click", (ev) => {
          ev.stopPropagation();
          downloadExport(entry.path, "ipynb");
        });
        actions.appendChild(dl);
      }

      const ren = document.createElement("button");
      ren.type = "button";
      ren.className = "tree-mini-btn";
      ren.textContent = "✎";
      ren.dataset.tooltip = t("web-rename");
      ren.setAttribute("aria-label", t("web-rename"));
      ren.addEventListener("click", (ev) => {
        ev.stopPropagation();
        renameEntry(entry);
      });
      actions.appendChild(ren);

      const del = document.createElement("button");
      del.type = "button";
      del.className = "tree-mini-btn danger";
      del.textContent = "×";
      del.dataset.tooltip = t("web-delete");
      del.setAttribute("aria-label", t("web-delete"));
      del.addEventListener("click", (ev) => {
        ev.stopPropagation();
        deleteEntry(entry);
      });
      actions.appendChild(del);

      row.append(icon, name, actions);
      row.addEventListener("click", () => {
        if (entry.kind === "dir") {
          refreshTree(entry.path);
        } else if (entry.kind === "notebook") {
          openNotebook(entry.path);
        } else if (entry.kind === "c") {
          openCFileAsNotebook(entry);
        }
      });
      elTree.appendChild(row);
    }
  }

  function confirmDiscardIfDirty() {
    if (!state.dirty) {
      return true;
    }
    return window.confirm(t("web-unsaved-leave"));
  }

  async function openNotebook(path, forceReload = false) {
    if (!forceReload && path === state.currentPath && state.notebook) {
      return;
    }
    if (!forceReload && !confirmDiscardIfDirty()) {
      return;
    }
    try {
      const loaded = await api(
        "GET",
        `api/file?path=${encodeURIComponent(path)}`,
      );
      loadNotebookIntoState(loaded);
      await refreshKernelStatus();
    } catch (err) {
      showToast(err.message);
    }
  }

  async function openCFileAsNotebook(entry) {
    if (!confirmDiscardIfDirty()) {
      return;
    }
    try {
      const loaded = await api(
        "GET",
        `api/file?path=${encodeURIComponent(entry.path)}`,
      );
      const created = await api("POST", "api/file", {
        dir: state.currentDir,
        kind: "notebook",
        name: entry.name.replace(/\.(c|h)$/i, ""),
        notebook: loaded.notebook,
        auto_rename: true,
      });
      loadNotebookIntoState(created);
      await refreshTree();
      await refreshKernelStatus();
      showToast(`${t("web-open-as-notebook")}: ${created.path}`, true);
    } catch (err) {
      showToast(err.message);
    }
  }

  function loadNotebookIntoState(loaded) {
    destroyAllEditors();
    state.currentPath = loaded.path;
    state.mtimeMs = loaded.mtime_ms;
    state.checkpointMtimeMs = loaded.checkpoint_mtime_ms || null;
    state.notebook = loaded.notebook;
    for (const cell of state.notebook.cells) {
      if (!cell.id) {
        cell.id = makeCellId();
      }
    }
    state.dirty = false;
    state.lastSaveKind = "saved";
    state.selectedIndex = 0;
    state.runningIndex = -1;
    state.editingMarkdown.clear();
    state.durations.clear();
    renderCells({ preserveScroll: false });
    renderTree();
    updateHeaderAndToolbar();
  }

  async function createNewNotebook() {
    if (!confirmDiscardIfDirty()) {
      return;
    }
    try {
      const created = await api("POST", "api/file", {
        dir: state.currentDir,
        kind: "notebook",
      });
      loadNotebookIntoState(created);
      await refreshTree();
      await refreshKernelStatus();
      focusCell(0);
    } catch (err) {
      showToast(err.message);
    }
  }

  async function createNewFolder() {
    const name = window.prompt(t("web-prompt-folder"));
    if (!name || !name.trim()) {
      return;
    }
    try {
      await api("POST", "api/file", {
        dir: state.currentDir,
        kind: "dir",
        name: name.trim(),
      });
      await refreshTree();
    } catch (err) {
      showToast(err.message);
    }
  }

  async function renameEntry(entry) {
    const nextName = window.prompt(t("web-prompt-rename"), entry.name);
    if (!nextName || !nextName.trim() || nextName.trim() === entry.name) {
      return;
    }
    const parent = entry.path.includes("/")
      ? entry.path.slice(0, entry.path.lastIndexOf("/"))
      : "";
    const to = parent ? `${parent}/${nextName.trim()}` : nextName.trim();
    try {
      const res = await api("PATCH", "api/file", { from: entry.path, to });
      if (state.currentPath === entry.path) {
        state.currentPath = res.path;
        updateHeaderAndToolbar();
      }
      await refreshTree();
    } catch (err) {
      showToast(err.message);
    }
  }

  async function deleteEntry(entry) {
    if (!window.confirm(t("web-confirm-delete", { name: entry.name }))) {
      return;
    }
    try {
      await api("DELETE", `api/file?path=${encodeURIComponent(entry.path)}`);
      if (state.currentPath === entry.path) {
        destroyAllEditors();
        state.currentPath = null;
        state.notebook = null;
        state.dirty = false;
        state.mtimeMs = null;
        state.checkpointMtimeMs = null;
        renderCells({ preserveScroll: false });
        updateHeaderAndToolbar();
      }
      await refreshTree();
    } catch (err) {
      showToast(err.message);
    }
  }

  async function importFileObject(file) {
    if (!file) {
      return;
    }
    if (!confirmDiscardIfDirty()) {
      return;
    }
    try {
      const content = await file.text();
      const imported = await api("POST", "api/import", {
        dir: state.currentDir,
        filename: file.name,
        content,
      });
      loadNotebookIntoState(imported);
      await refreshTree();
      await refreshKernelStatus();
    } catch (err) {
      showToast(err.message);
    }
  }

  // ---------------- Jupyter Save, Autosave, Conflict & Checkpoint ----------------

  async function saveNotebook({ createCheckpoint = true, force = false } = {}) {
    if (!state.notebook || !state.currentPath || state.saving) {
      return false;
    }
    state.saving = true;
    state.pendingSaveCheckpoint = createCheckpoint;
    updateHeaderAndToolbar();
    try {
      syncAllEditorsToState();
      const payload = serializeNotebookForSave();
      const receipt = await api("PUT", "api/file", {
        path: state.currentPath,
        notebook: payload,
        expected_mtime_ms: force ? null : state.mtimeMs,
        force,
        create_checkpoint: createCheckpoint,
      });
      state.mtimeMs = receipt.mtime_ms;
      state.checkpointMtimeMs = receipt.checkpoint_mtime_ms || state.checkpointMtimeMs;
      state.dirty = false;
      state.lastSaveKind = createCheckpoint ? "saved" : "autosaved";
      return true;
    } catch (err) {
      if (err.status === 409 && err.data && err.data.conflict) {
        openConflictModal();
      } else {
        showToast(err.message);
      }
      return false;
    } finally {
      state.saving = false;
      updateHeaderAndToolbar();
    }
  }

  function openConflictModal() {
    modalConflict.hidden = false;
  }

  function closeConflictModal() {
    modalConflict.hidden = true;
  }

  async function revertToCheckpoint() {
    if (!state.currentPath || !state.checkpointMtimeMs) {
      return;
    }
    if (!window.confirm(t("web-confirm-revert"))) {
      return;
    }
    try {
      const loaded = await api("POST", "api/checkpoint/revert", {
        path: state.currentPath,
      });
      loadNotebookIntoState(loaded);
      showToast(`${t("web-revert")}: ${loaded.path}`, true);
    } catch (err) {
      showToast(err.message);
    }
  }

  function triggerDownload(filename, mime, content) {
    const blob = new Blob([content], { type: mime });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = filename;
    document.body.appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  function downloadExport(path, format) {
    const link = document.createElement("a");
    link.href = `${state.basePath}api/export?path=${encodeURIComponent(path)}&format=${encodeURIComponent(format)}`;
    document.body.appendChild(link);
    link.click();
    link.remove();
  }

  async function exportCurrentIpynb() {
    if (!state.notebook || !state.currentPath) {
      return;
    }
    syncAllEditorsToState();
    const json = `${JSON.stringify(serializeNotebookForSave(), null, 2)}\n`;
    const baseName = state.currentPath.split("/").pop() || "notebook.ipynb";
    triggerDownload(baseName, "application/x-ipynb+json; charset=utf-8", json);
  }

  async function exportCurrentC() {
    if (!state.notebook || !state.currentPath) {
      return;
    }
    syncAllEditorsToState();
    try {
      const res = await api("POST", "api/export-c", {
        notebook: serializeNotebookForSave(),
      });
      const base = (state.currentPath.split("/").pop() || "notebook").replace(
        /\.ipynb$/i,
        "",
      );
      triggerDownload(`${base}.c`, "text/x-csrc; charset=utf-8", res.code);
    } catch (err) {
      showToast(err.message);
    }
  }

  // ---------------- Kernel Operations ----------------

  async function refreshKernelStatus() {
    try {
      state.kernelStatus = await api(
        "GET",
        `api/kernel/status?id=${encodeURIComponent(kernelId())}`,
      );
      updateHeaderAndToolbar();
    } catch (err) {
      state.kernelStatus = { error: err.message };
      updateHeaderAndToolbar();
    }
  }

  async function runCell(index, mode = "advance") {
    if (!state.notebook || index < 0 || index >= state.notebook.cells.length) {
      return false;
    }
    const cell = state.notebook.cells[index];
    state.selectedIndex = index;

    if (cell.cell_type === "markdown") {
      syncAllEditorsToState();
      state.editingMarkdown.delete(cell.id);
      renderCells();
      advanceAfterRun(index, mode);
      return true;
    }

    if (state.busy) {
      return false;
    }

    syncAllEditorsToState();
    const code = getCellText(cell);
    state.busy = true;
    state.runningIndex = index;
    updateCellRunningVisual(index, true);
    updateHeaderAndToolbar();

    try {
      const res = await api("POST", "api/kernel/execute", {
        id: kernelId(),
        code,
      });
      cell.execution_count = res.execution_count || null;
      cell.outputs = res.outputs || [];
      state.durations.set(cell.id, res.duration_ms);
      state.kernelStatus = res.status;
      state.dirty = true;
      updateCellOutputDOM(index);
      if (mode !== "batch") {
        advanceAfterRun(index, mode);
      }
      return res.ok;
    } catch (err) {
      cell.outputs = [
        {
          output_type: "error",
          ename: "KernelError",
          evalue: err.message,
          traceback: [err.message],
        },
      ];
      updateCellOutputDOM(index);
      showToast(err.message);
      return false;
    } finally {
      state.busy = false;
      state.runningIndex = -1;
      updateCellRunningVisual(index, false);
      updateHeaderAndToolbar();
    }
  }

  function advanceAfterRun(index, mode) {
    if (!state.notebook) {
      return;
    }
    if (mode === "insert") {
      insertCell(index + 1, "code");
    } else if (mode === "advance") {
      if (index + 1 < state.notebook.cells.length) {
        selectCell(index + 1, true);
      } else {
        insertCell(index + 1, "code");
      }
    }
  }

  async function runAllCells() {
    if (!state.notebook || state.busy) {
      return;
    }
    for (let i = 0; i < state.notebook.cells.length; i += 1) {
      const ok = await runCell(i, "batch");
      if (!ok) {
        break;
      }
    }
  }

  async function interruptKernel() {
    try {
      await api("POST", "api/kernel/interrupt", {});
    } catch (err) {
      showToast(err.message);
    }
  }

  async function restartKernel() {
    try {
      state.kernelStatus = await api("POST", "api/kernel/restart", {
        id: kernelId(),
      });
      updateHeaderAndToolbar();
      showToast(t("web-restart"), true);
    } catch (err) {
      showToast(err.message);
    }
  }

  async function restartAndRunAll() {
    await restartKernel();
    await runAllCells();
  }

  function clearAllOutputs() {
    if (!state.notebook) {
      return;
    }
    for (const cell of state.notebook.cells) {
      if (cell.cell_type === "code") {
        cell.execution_count = null;
        cell.outputs = [];
      }
    }
    state.durations.clear();
    markDirty();
    renderCells();
  }

  // ---------------- Cell CRUD ----------------

  function insertCell(atIndex, cellType = "code") {
    if (!state.notebook) {
      return;
    }
    syncAllEditorsToState();
    const cell =
      cellType === "markdown"
        ? { id: makeCellId(), cell_type: "markdown", metadata: {}, source: [] }
        : {
            id: makeCellId(),
            cell_type: "code",
            metadata: {},
            source: [],
            execution_count: null,
            outputs: [],
          };
    const idx = Math.max(0, Math.min(atIndex, state.notebook.cells.length));
    state.notebook.cells.splice(idx, 0, cell);
    if (cellType === "markdown") {
      state.editingMarkdown.add(cell.id);
    }
    state.selectedIndex = idx;
    markDirty();
    renderCells({ revealIndex: idx });
    focusCell(idx, { scrollIntoView: true });
  }

  function deleteCell(index) {
    if (!state.notebook || state.notebook.cells.length <= 1) {
      if (state.notebook && state.notebook.cells.length === 1) {
        const only = state.notebook.cells[0];
        only.source = [];
        if (only.cell_type === "code") {
          only.execution_count = null;
          only.outputs = [];
        }
        markDirty();
        renderCells();
      }
      return;
    }
    syncAllEditorsToState();
    const [removed] = state.notebook.cells.splice(index, 1);
    if (removed) {
      const view = state.editors.get(removed.id);
      if (view) {
        view.destroy();
        state.editors.delete(removed.id);
      }
      state.editingMarkdown.delete(removed.id);
    }
    state.selectedIndex = Math.min(index, state.notebook.cells.length - 1);
    markDirty();
    renderCells();
  }

  function moveCell(index, delta) {
    if (!state.notebook) {
      return;
    }
    const target = index + delta;
    if (target < 0 || target >= state.notebook.cells.length) {
      return;
    }
    syncAllEditorsToState();
    const [item] = state.notebook.cells.splice(index, 1);
    state.notebook.cells.splice(target, 0, item);
    state.selectedIndex = target;
    markDirty();
    renderCells();
  }

  function toggleCellType(index) {
    if (!state.notebook) {
      return;
    }
    syncAllEditorsToState();
    const cell = state.notebook.cells[index];
    if (cell.cell_type === "code") {
      cell.cell_type = "markdown";
      delete cell.execution_count;
      delete cell.outputs;
      state.editingMarkdown.add(cell.id);
    } else {
      cell.cell_type = "code";
      cell.execution_count = null;
      cell.outputs = [];
      state.editingMarkdown.delete(cell.id);
    }
    markDirty();
    renderCells({ revealIndex: index });
    focusCell(index, { scrollIntoView: true });
  }

  function ensureCellVisible(index) {
    if (!elScroll) {
      return;
    }
    const card = elCells.children[index];
    if (!card) {
      return;
    }
    const scRect = elScroll.getBoundingClientRect();
    const cardRect = card.getBoundingClientRect();
    const pad = 16;
    if (cardRect.top < scRect.top + pad) {
      elScroll.scrollTop -= scRect.top + pad - cardRect.top;
    } else if (cardRect.bottom > scRect.bottom - pad) {
      elScroll.scrollTop += cardRect.bottom - (scRect.bottom - pad);
    }
  }

  function selectCell(index, shouldFocus = false) {
    if (!state.notebook || index < 0 || index >= state.notebook.cells.length) {
      return;
    }
    state.selectedIndex = index;
    const nodes = elCells.querySelectorAll(".nb-cell");
    nodes.forEach((node, idx) => {
      node.classList.toggle("selected", idx === index);
    });
    if (shouldFocus) {
      focusCell(index, { scrollIntoView: true });
    }
  }

  function focusCell(index, { scrollIntoView = false } = {}) {
    if (!state.notebook || index < 0 || index >= state.notebook.cells.length) {
      return;
    }
    const cell = state.notebook.cells[index];
    const view = state.editors.get(cell.id);
    if (view) {
      if (view.contentDOM && typeof view.contentDOM.focus === "function") {
        view.contentDOM.focus({ preventScroll: true });
      } else {
        view.focus();
      }
      if (scrollIntoView) {
        ensureCellVisible(index);
        requestAnimationFrame(() => ensureCellVisible(index));
      }
    }
  }

  // ---------------- CodeMirror 6 Autocomplete ----------------

  async function cCompletionSource(context) {
    const lineObj = context.state.doc.lineAt(context.pos);
    const col = context.pos - lineObj.from;
    const text = lineObj.text;
    const prefix = text.slice(0, col);
    if (!context.explicit && !/[A-Za-z_%][A-Za-z0-9_]*$/.test(prefix)) {
      return null;
    }
    try {
      const res = await api("POST", "api/kernel/complete", {
        id: kernelId(),
        line: text,
        pos: col,
      });
      if (!res.candidates || res.candidates.length === 0) {
        return null;
      }
      return {
        from: lineObj.from + res.start,
        to: lineObj.from + res.end,
        options: res.candidates.map((label) => ({
          label,
          type: label.startsWith("%") ? "keyword" : "variable",
        })),
      };
    } catch {
      return null;
    }
  }

  function destroyOutputEditorsFor(cellId) {
    const views = state.outputEditors.get(cellId);
    if (!views) {
      return;
    }
    for (const view of views) {
      view.destroy();
    }
    state.outputEditors.delete(cellId);
  }

  function destroyAllEditors() {
    for (const view of state.editors.values()) {
      view.destroy();
    }
    state.editors.clear();
    for (const views of state.outputEditors.values()) {
      for (const view of views) {
        view.destroy();
      }
    }
    state.outputEditors.clear();
  }

  function mountReadOnlyCodeView(host, cellId, code) {
    const activeTheme = state.theme || currentResolvedTheme();
    const view = new CM.EditorView({
      state: CM.EditorState.create({
        doc: code,
        extensions: [
          CM.EditorState.readOnly.of(true),
          CM.EditorView.editable.of(false),
          CM.lineNumbers(),
          CM.cpp(),
          cmHighlightCompartment.of(cmHighlightExtension(activeTheme)),
          cmThemeCompartment.of(cmThemeExtension(activeTheme)),
        ],
      }),
      parent: host,
    });
    const list = state.outputEditors.get(cellId) || [];
    list.push(view);
    state.outputEditors.set(cellId, list);
  }

  function mountEditor(host, cell) {
    const isCode = cell.cell_type === "code";
    const currentIndex = () =>
      state.notebook ? state.notebook.cells.findIndex((c) => c.id === cell.id) : -1;
    const runBindings = CM.Prec.highest(
      CM.keymap.of([
        {
          key: "Shift-Enter",
          run: () => {
            const idx = currentIndex();
            if (idx >= 0) runCell(idx, "advance");
            return true;
          },
        },
        {
          key: "Mod-Enter",
          run: () => {
            const idx = currentIndex();
            if (idx >= 0) runCell(idx, "stay");
            return true;
          },
        },
        {
          key: "Ctrl-Enter",
          run: () => {
            const idx = currentIndex();
            if (idx >= 0) runCell(idx, "stay");
            return true;
          },
        },
        {
          key: "Alt-Enter",
          run: () => {
            const idx = currentIndex();
            if (idx >= 0) runCell(idx, "insert");
            return true;
          },
        },
        {
          key: "Mod-s",
          run: () => {
            saveNotebook({ createCheckpoint: true });
            return true;
          },
        },
        ...(isCode
          ? [
              {
                key: "Tab",
                run: (view) => {
                  const sel = view.state.selection.main;
                  if (!sel.empty) {
                    return false;
                  }
                  const line = view.state.doc.lineAt(sel.head);
                  const before = line.text.slice(0, sel.head - line.from);
                  if (/[A-Za-z_%][A-Za-z0-9_]*$/.test(before)) {
                    return CM.startCompletion(view);
                  }
                  return false;
                },
              },
            ]
          : []),
      ]),
    );

    const activeTheme = state.theme || currentResolvedTheme();
    const extensions = [
      runBindings,
      CM.lineNumbers(),
      CM.highlightActiveLine(),
      CM.highlightActiveLineGutter(),
      CM.drawSelection(),
      CM.history(),
      CM.bracketMatching(),
      CM.closeBrackets(),
      CM.indentOnInput(),
      CM.indentUnit.of("    "),
      CM.highlightSelectionMatches(),
      cmHighlightCompartment.of(cmHighlightExtension(activeTheme)),
      cmThemeCompartment.of(cmThemeExtension(activeTheme)),
      CM.placeholder(
        isCode ? t("web-code-placeholder") : t("web-markdown-placeholder"),
      ),
      isCode ? CM.cpp() : CM.markdown(),
      CM.keymap.of([
        ...CM.closeBracketsKeymap,
        ...CM.completionKeymap,
        ...CM.defaultKeymap,
        ...CM.historyKeymap,
        ...CM.searchKeymap,
        CM.indentWithTab,
      ]),
      CM.EditorView.updateListener.of((update) => {
        if (update.docChanged) {
          cell.source = splitLines(update.state.doc.toString());
          markDirty();
        }
        if (update.focusChanged && update.view.hasFocus) {
          const idx = currentIndex();
          if (idx >= 0) selectCell(idx, false);
        }
      }),
    ];

    if (isCode) {
      extensions.push(
        CM.autocompletion({
          override: [cCompletionSource],
          activateOnTyping: false,
          aboveCursor: true,
        }),
      );
    }

    const view = new CM.EditorView({
      state: CM.EditorState.create({
        doc: joinLines(cell.source),
        extensions,
      }),
      parent: host,
    });
    state.editors.set(cell.id, view);
  }

  // ---------------- Safe DOM Markdown Renderer ----------------

  function renderInlineMarkdown(parent, text) {
    const tokenRe = /`([^`]+)`|\*\*([^*]+)\*\*|\*([^*]+)\*|\[([^\]]+)\]\(([^)]+)\)/g;
    let last = 0;
    let match;
    while ((match = tokenRe.exec(text)) !== null) {
      if (match.index > last) {
        parent.appendChild(document.createTextNode(text.slice(last, match.index)));
      }
      if (match[1] !== undefined) {
        const code = document.createElement("code");
        code.textContent = match[1];
        parent.appendChild(code);
      } else if (match[2] !== undefined) {
        const strong = document.createElement("strong");
        strong.textContent = match[2];
        parent.appendChild(strong);
      } else if (match[3] !== undefined) {
        const em = document.createElement("em");
        em.textContent = match[3];
        parent.appendChild(em);
      } else if (match[4] !== undefined && match[5] !== undefined) {
        const href = match[5].trim();
        if (/^https?:\/\//i.test(href)) {
          const a = document.createElement("a");
          a.href = href;
          a.target = "_blank";
          a.rel = "noopener noreferrer";
          a.textContent = match[4];
          parent.appendChild(a);
        } else {
          parent.appendChild(document.createTextNode(match[4]));
        }
      }
      last = match.index + match[0].length;
    }
    if (last < text.length) {
      parent.appendChild(document.createTextNode(text.slice(last)));
    }
  }

  function renderSafeMarkdown(container, source) {
    container.replaceChildren();
    const trimmed = source.trim();
    if (!trimmed) {
      container.classList.add("placeholder");
      container.textContent = t("web-markdown-placeholder");
      return;
    }
    container.classList.remove("placeholder");

    const lines = source.replace(/\r\n/g, "\n").split("\n");
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (!line.trim()) {
        i += 1;
        continue;
      }
      if (line.trimStart().startsWith("```")) {
        const buf = [];
        i += 1;
        while (i < lines.length && !lines[i].trimStart().startsWith("```")) {
          buf.push(lines[i]);
          i += 1;
        }
        if (i < lines.length) {
          i += 1;
        }
        const pre = document.createElement("pre");
        const code = document.createElement("code");
        code.textContent = buf.join("\n");
        pre.appendChild(code);
        container.appendChild(pre);
        continue;
      }
      const heading = line.match(/^(#{1,6})\s+(.*)$/);
      if (heading) {
        const h = document.createElement(`h${heading[1].length}`);
        renderInlineMarkdown(h, heading[2]);
        container.appendChild(h);
        i += 1;
        continue;
      }
      if (/^---+$|^\*\*\*+$/.test(line.trim())) {
        container.appendChild(document.createElement("hr"));
        i += 1;
        continue;
      }
      if (line.startsWith("> ")) {
        const bq = document.createElement("blockquote");
        while (i < lines.length && lines[i].startsWith("> ")) {
          const p = document.createElement("p");
          renderInlineMarkdown(p, lines[i].slice(2));
          bq.appendChild(p);
          i += 1;
        }
        container.appendChild(bq);
        continue;
      }
      if (/^\s*[-*]\s+/.test(line)) {
        const ul = document.createElement("ul");
        while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
          const li = document.createElement("li");
          renderInlineMarkdown(li, lines[i].replace(/^\s*[-*]\s+/, ""));
          ul.appendChild(li);
          i += 1;
        }
        container.appendChild(ul);
        continue;
      }
      if (/^\s*\d+\.\s+/.test(line)) {
        const ol = document.createElement("ol");
        while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
          const li = document.createElement("li");
          renderInlineMarkdown(li, lines[i].replace(/^\s*\d+\.\s+/, ""));
          ol.appendChild(li);
          i += 1;
        }
        container.appendChild(ol);
        continue;
      }
      const para = [];
      while (
        i < lines.length &&
        lines[i].trim() &&
        !lines[i].trimStart().startsWith("```") &&
        !/^(#{1,6})\s+/.test(lines[i]) &&
        !lines[i].startsWith("> ") &&
        !/^\s*[-*]\s+/.test(lines[i]) &&
        !/^\s*\d+\.\s+/.test(lines[i])
      ) {
        para.push(lines[i]);
        i += 1;
      }
      const p = document.createElement("p");
      renderInlineMarkdown(p, para.join(" "));
      container.appendChild(p);
    }
  }

  // ---------------- Cell & Output Rendering ----------------

  function renderOutputsInto(container, cell) {
    destroyOutputEditorsFor(cell.id);
    container.replaceChildren();
    const outputs = Array.isArray(cell.outputs) ? cell.outputs : [];
    if (!outputs.length) {
      container.hidden = true;
      return;
    }
    container.hidden = false;

    for (const out of outputs) {
      if (out.output_type === "stream") {
        const pre = document.createElement("pre");
        pre.className = `out-block ${out.name === "stderr" ? "out-stderr" : "out-stdout"}`;
        pre.textContent = joinLines(out.text);
        container.appendChild(pre);
      } else if (out.output_type === "execute_result") {
        const wrap = document.createElement("div");
        wrap.className = "out-result";
        const label = document.createElement("span");
        label.className = "out-label";
        const count =
          out.execution_count != null ? out.execution_count : cell.execution_count || "";
        label.textContent = `Out[${count}]:`;
        const val = document.createElement("pre");
        val.className = "out-value";
        val.textContent = joinLines(out.data && out.data["text/plain"]);
        wrap.append(label, val);
        container.appendChild(wrap);
      } else if (out.output_type === "display_data") {
        const kind =
          out.metadata && out.metadata.c_shell && out.metadata.c_shell.kind;
        if (kind === "source") {
          const source = joinLines(
            (out.data && (out.data["text/x-csrc"] || out.data["text/plain"])) || "",
          );
          const host = document.createElement("div");
          host.className = "out-source";
          container.appendChild(host);
          mountReadOnlyCodeView(host, cell.id, source);
        } else {
          const pre = document.createElement("pre");
          pre.className = `out-block ${
            kind === "warning"
              ? "out-warning"
              : kind === "note"
                ? "out-note"
                : "out-stdout"
          }`;
          pre.textContent = joinLines(out.data && out.data["text/plain"]);
          container.appendChild(pre);
        }
      } else if (out.output_type === "error") {
        const pre = document.createElement("pre");
        pre.className = "out-block out-error";
        const tb = Array.isArray(out.traceback) && out.traceback.length
          ? out.traceback.join("\n")
          : `${out.ename || "Error"}: ${out.evalue || ""}`;
        pre.textContent = tb;
        container.appendChild(pre);
      }
    }
  }

  function updateCellRunningVisual(index, running) {
    const node = elCells.children[index];
    if (!node) {
      return;
    }
    node.classList.toggle("running", running);
    const prompt = node.querySelector(".cell-prompt");
    const cell = state.notebook.cells[index];
    if (prompt && cell && cell.cell_type === "code") {
      prompt.textContent = running
        ? "In [*]:"
        : `In [${cell.execution_count ?? " "}]:`;
    }
  }

  function updateCellOutputDOM(index) {
    const node = elCells.children[index];
    const cell = state.notebook && state.notebook.cells[index];
    if (!node || !cell) {
      return;
    }
    const savedScrollTop = elScroll ? elScroll.scrollTop : 0;
    const prompt = node.querySelector(".cell-prompt");
    if (prompt && cell.cell_type === "code") {
      prompt.textContent = `In [${cell.execution_count ?? " "}]:`;
    }
    const dur = node.querySelector(".cell-duration");
    if (dur) {
      const ms = state.durations.get(cell.id);
      dur.textContent = ms !== undefined ? `${ms} ms` : "";
    }
    const outBox = node.querySelector(".cell-outputs");
    if (outBox) {
      const prevHeight = outBox.offsetHeight;
      if (prevHeight > 0 && Array.isArray(cell.outputs) && cell.outputs.length > 0) {
        outBox.style.minHeight = `${prevHeight}px`;
      }
      renderOutputsInto(outBox, cell);
      if (elScroll) {
        elScroll.scrollTop = savedScrollTop;
      }
      if (outBox.style.minHeight) {
        requestAnimationFrame(() => {
          outBox.style.minHeight = "";
        });
      }
    }
  }

  let renderScrollSeq = 0;

  function renderCells({ preserveScroll = true, revealIndex = null } = {}) {
    const savedScrollTop = preserveScroll && elScroll ? elScroll.scrollTop : 0;
    const prevHeight = preserveScroll ? elCells.offsetHeight : 0;
    renderScrollSeq += 1;
    const mySeq = renderScrollSeq;

    if (prevHeight > 0) {
      // Keep the scroll container's height stable across DOM replacement so
      // the browser never clamps `#nb-scroll.scrollTop` back to 0.
      elCells.style.minHeight = `${prevHeight}px`;
    }

    destroyAllEditors();
    elCells.replaceChildren();

    if (!state.notebook) {
      elCells.style.minHeight = "";
      elEmpty.hidden = false;
      elCells.hidden = true;
      if (elScroll) {
        elScroll.scrollTop = 0;
      }
      return;
    }
    elEmpty.hidden = true;
    elCells.hidden = false;

    state.notebook.cells.forEach((cell, index) => {
      const card = document.createElement("article");
      card.className = `nb-cell${index === state.selectedIndex ? " selected" : ""}${
        index === state.runningIndex ? " running" : ""
      }`;
      card.addEventListener("mousedown", () => selectCell(index, false));

      const head = document.createElement("div");
      head.className = "cell-head";

      const headLeft = document.createElement("div");
      headLeft.className = "cell-head-left";

      const prompt = document.createElement("span");
      prompt.className = "cell-prompt";
      if (cell.cell_type === "code") {
        prompt.textContent =
          index === state.runningIndex
            ? "In [*]:"
            : `In [${cell.execution_count ?? " "}]:`;
      } else {
        prompt.textContent = "MD";
      }

      const typeBadge = document.createElement("span");
      typeBadge.className = "cell-type-badge";
      typeBadge.textContent = cell.cell_type === "code" ? "C" : "Markdown";

      const dur = document.createElement("span");
      dur.className = "cell-duration";
      const ms = state.durations.get(cell.id);
      dur.textContent = ms !== undefined ? `${ms} ms` : "";

      headLeft.append(prompt, typeBadge, dur);

      const ctrls = document.createElement("div");
      ctrls.className = "cell-controls";

      const mkBtn = (label, tip, cls, onClick) => {
        const b = document.createElement("button");
        b.type = "button";
        b.className = `cell-btn ${cls}`;
        b.textContent = label;
        b.dataset.tooltip = tip;
        b.setAttribute("aria-label", tip);
        b.addEventListener("click", (ev) => {
          ev.stopPropagation();
          onClick();
        });
        return b;
      };

      ctrls.append(
        mkBtn("▶", t("web-run"), "run", () => runCell(index, "stay")),
        mkBtn("↑", t("web-move-up"), "", () => moveCell(index, -1)),
        mkBtn("↓", t("web-move-down"), "", () => moveCell(index, 1)),
        mkBtn(
          cell.cell_type === "code" ? "MD" : "C",
          t("web-toggle-cell-type"),
          "",
          () => toggleCellType(index),
        ),
        mkBtn("+C", t("web-add-code"), "", () => insertCell(index + 1, "code")),
        mkBtn("×", t("web-delete"), "danger", () => deleteCell(index)),
      );

      head.append(headLeft, ctrls);
      card.appendChild(head);

      const isMdRendered =
        cell.cell_type === "markdown" && !state.editingMarkdown.has(cell.id);

      if (isMdRendered) {
        const md = document.createElement("div");
        md.className = "md-rendered";
        renderSafeMarkdown(md, joinLines(cell.source));
        md.addEventListener("dblclick", () => {
          state.editingMarkdown.add(cell.id);
          state.selectedIndex = index;
          renderCells({ revealIndex: index });
          focusCell(index, { scrollIntoView: true });
        });
        card.appendChild(md);
      } else {
        const edHost = document.createElement("div");
        edHost.className = "cell-editor";
        card.appendChild(edHost);
        mountEditor(edHost, cell);
      }

      if (cell.cell_type === "code") {
        const outBox = document.createElement("div");
        outBox.className = "cell-outputs";
        renderOutputsInto(outBox, cell);
        card.appendChild(outBox);
      }

      elCells.appendChild(card);
    });

    if (elScroll) {
      elScroll.scrollTop = preserveScroll ? savedScrollTop : 0;
    }
    if (revealIndex !== null) {
      ensureCellVisible(revealIndex);
    }
    if (prevHeight > 0) {
      requestAnimationFrame(() => {
        if (renderScrollSeq !== mySeq) {
          return;
        }
        elCells.style.minHeight = "";
        if (preserveScroll && elScroll) {
          elScroll.scrollTop = savedScrollTop;
        }
        if (revealIndex !== null) {
          ensureCellVisible(revealIndex);
        }
      });
    }
  }

  // ---------------- Wiring & Init ----------------

  function applyLabels() {
    elFilesTitle.textContent = t("web-files-title");
    elDirtyDot.dataset.tooltip = t("web-unsaved");
    btnSidebar.dataset.tooltip = t("web-files-title");
    btnSidebar.setAttribute("aria-label", t("web-files-title"));
    btnNew.dataset.tooltip = t("web-new-notebook");
    btnNew.setAttribute("aria-label", t("web-new-notebook"));
    btnNewDir.dataset.tooltip = t("web-new-folder");
    btnNewDir.setAttribute("aria-label", t("web-new-folder"));
    btnImport.dataset.tooltip = t("web-import");
    btnImport.setAttribute("aria-label", t("web-import"));
    btnRefresh.dataset.tooltip = t("web-refresh");
    btnRefresh.setAttribute("aria-label", t("web-refresh"));
    btnSave.textContent = t("web-save");
    btnRevert.textContent = t("web-revert");
    btnAddCode.textContent = t("web-add-code");
    btnAddMd.textContent = t("web-add-markdown");
    btnRun.textContent = `▶ ${t("web-run")}`;
    btnRunAll.textContent = t("web-run-all");
    btnStop.textContent = `■ ${t("web-stop")}`;
    btnRestart.textContent = t("web-restart");
    btnRestartRunAll.textContent = t("web-restart-run-all");
    btnClear.textContent = t("web-clear-outputs");
    btnExportIpynb.textContent = t("web-export-ipynb");
    btnExportC.textContent = t("web-export-c");
    elEmptyTitle.textContent = t("web-no-notebook-title");
    elEmptyHint.textContent = t("web-no-notebook-hint");
    btnEmptyNew.textContent = t("web-new-notebook");
    btnEmptyImport.textContent = t("web-import");
    elConflictTitle.textContent = t("web-conflict-title");
    elConflictBody.textContent = t("web-conflict-body");
    btnConflictReload.textContent = t("web-conflict-reload");
    btnConflictOverwrite.textContent = t("web-conflict-overwrite");
    btnConflictCancel.textContent = t("web-cancel");
  }

  function wireEvents() {
    btnNew.addEventListener("click", createNewNotebook);
    btnEmptyNew.addEventListener("click", createNewNotebook);
    btnNewDir.addEventListener("click", createNewFolder);
    btnRefresh.addEventListener("click", () => refreshTree());
    btnSidebar.addEventListener("click", () => {
      elSidebar.classList.toggle("collapsed");
    });

    const triggerImport = () => {
      elFileInput.value = "";
      elFileInput.click();
    };
    btnImport.addEventListener("click", triggerImport);
    btnEmptyImport.addEventListener("click", triggerImport);
    elFileInput.addEventListener("change", () => {
      if (elFileInput.files && elFileInput.files[0]) {
        importFileObject(elFileInput.files[0]);
      }
    });

    // Drag-and-drop import onto sidebar
    elSidebar.addEventListener("dragover", (ev) => {
      ev.preventDefault();
      elSidebar.classList.add("drag-over");
    });
    elSidebar.addEventListener("dragleave", () => {
      elSidebar.classList.remove("drag-over");
    });
    elSidebar.addEventListener("drop", (ev) => {
      ev.preventDefault();
      elSidebar.classList.remove("drag-over");
      if (ev.dataTransfer && ev.dataTransfer.files && ev.dataTransfer.files[0]) {
        importFileObject(ev.dataTransfer.files[0]);
      }
    });

    btnSave.addEventListener("click", () =>
      saveNotebook({ createCheckpoint: true }),
    );
    btnRevert.addEventListener("click", revertToCheckpoint);
    btnAddCode.addEventListener("click", () =>
      insertCell(state.selectedIndex + 1, "code"),
    );
    btnAddMd.addEventListener("click", () =>
      insertCell(state.selectedIndex + 1, "markdown"),
    );
    btnRun.addEventListener("click", () => runCell(state.selectedIndex, "advance"));
    btnRunAll.addEventListener("click", runAllCells);
    btnStop.addEventListener("click", interruptKernel);
    btnRestart.addEventListener("click", restartKernel);
    btnRestartRunAll.addEventListener("click", restartAndRunAll);
    btnClear.addEventListener("click", clearAllOutputs);
    btnExportIpynb.addEventListener("click", exportCurrentIpynb);
    btnExportC.addEventListener("click", exportCurrentC);

    btnConflictReload.addEventListener("click", async () => {
      closeConflictModal();
      if (state.currentPath) {
        await openNotebook(state.currentPath, true);
      }
    });
    btnConflictOverwrite.addEventListener("click", async () => {
      closeConflictModal();
      await saveNotebook({
        createCheckpoint: state.pendingSaveCheckpoint,
        force: true,
      });
    });
    btnConflictCancel.addEventListener("click", closeConflictModal);
    btnHintDismiss.addEventListener("click", () => {
      state.hintDismissed = true;
      elHintBanner.hidden = true;
    });

    // Global Ctrl+S when Notebook tab is active
    window.addEventListener("keydown", (ev) => {
      const nbView = document.getElementById("notebook-view");
      if (nbView.hidden) {
        return;
      }
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "s") {
        ev.preventDefault();
        saveNotebook({ createCheckpoint: true });
      }
    });
  }

  function startAutosave() {
    if (state.autosaveTimer) {
      return;
    }
    state.autosaveTimer = setInterval(() => {
      if (
        state.notebook &&
        state.currentPath &&
        state.dirty &&
        !state.saving &&
        modalConflict.hidden
      ) {
        saveNotebook({ createCheckpoint: false });
      }
    }, AUTOSAVE_INTERVAL_MS);
  }

  window.CShellNotebook = {
    activate(basePath) {
      state.basePath = basePath;
      state.theme = currentResolvedTheme();
      if (!state.initialized) {
        state.initialized = true;
        applyLabels();
        wireEvents();
        startAutosave();
        renderCells();
        updateHeaderAndToolbar();
        refreshTree("");
        refreshKernelStatus();
      } else {
        refreshTree();
      }
    },
    setTheme(resolved) {
      state.theme = resolved === "light" ? "light" : "dark";
      const effects = [
        cmThemeCompartment.reconfigure(cmThemeExtension(state.theme)),
        cmHighlightCompartment.reconfigure(cmHighlightExtension(state.theme)),
      ];
      for (const view of state.editors.values()) {
        view.dispatch({ effects });
      }
      for (const views of state.outputEditors.values()) {
        for (const view of views) {
          view.dispatch({ effects });
        }
      }
    },
    hasUnsavedChanges() {
      return Boolean(state.dirty && state.notebook);
    },
  };
})();
