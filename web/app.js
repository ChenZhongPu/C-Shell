"use strict";

// Existing PTY terminal mode (untouched WebSocket protocol) + top-bar switcher
// between Terminal (default) and Notebook + Light/Dark/System theme manager +
// top-positioned floating tooltip controller.

const container = document.getElementById("terminal");
const status = document.getElementById("status");
const tabTerminal = document.getElementById("tab-terminal");
const tabNotebook = document.getElementById("tab-notebook");
const notebookView = document.getElementById("notebook-view");
const nbHeaderMeta = document.getElementById("nb-header-meta");
const nbKernelBadge = document.getElementById("nb-kernel-badge");
const themeButtons = Array.from(document.querySelectorAll("[data-theme-choice]"));
const colorSchemeMeta = document.querySelector('meta[name="color-scheme"]');
const tooltipEl = document.getElementById("ui-tooltip");

// ---------------- Theme (Light / Dark / System, default System) ----------------

const THEME_STORAGE_KEY = "c-shell-theme";
const mediaDark = window.matchMedia("(prefers-color-scheme: dark)");

const TERMINAL_THEMES = {
  dark: {
    background: "#101317",
    foreground: "#e6edf3",
    cursor: "#55d6be",
    cursorAccent: "#101317",
    selectionBackground: "#264f78",
    black: "#484f58",
    red: "#ff7b72",
    green: "#3fb950",
    yellow: "#d29922",
    blue: "#58a6ff",
    magenta: "#bc8cff",
    cyan: "#55d6be",
    white: "#e6edf3",
    brightBlack: "#8b949e",
    brightRed: "#ffa198",
    brightGreen: "#56d364",
    brightYellow: "#e3b341",
    brightBlue: "#79c0ff",
    brightMagenta: "#d2a8ff",
    brightCyan: "#7ee7d4",
    brightWhite: "#ffffff",
  },
  light: {
    background: "#f6f8fa",
    foreground: "#1f2328",
    cursor: "#0f766e",
    cursorAccent: "#f6f8fa",
    selectionBackground: "#b6d7ff",
    black: "#24292f",
    red: "#cf222e",
    green: "#116329",
    yellow: "#9a6700",
    blue: "#0969da",
    magenta: "#8250df",
    cyan: "#0f766e",
    white: "#6e7781",
    brightBlack: "#57606a",
    brightRed: "#a40e26",
    brightGreen: "#1a7f37",
    brightYellow: "#7d4e00",
    brightBlue: "#218bff",
    brightMagenta: "#a475f9",
    brightCyan: "#0e7490",
    brightWhite: "#8c959f",
  },
};

function readThemePreference() {
  try {
    const saved = localStorage.getItem(THEME_STORAGE_KEY);
    if (saved === "light" || saved === "dark" || saved === "system") {
      return saved;
    }
  } catch {
    // Ignore restricted storage environments.
  }
  return "system";
}

function resolveTheme(preference) {
  if (preference === "light" || preference === "dark") {
    return preference;
  }
  return mediaDark.matches ? "dark" : "light";
}

let themePreference = readThemePreference();
let resolvedTheme = resolveTheme(themePreference);

window.CShellTheme = {
  getPreference: () => themePreference,
  getResolved: () => resolvedTheme,
};

let terminal = null;

function applyTheme(preference, persist = false) {
  themePreference =
    preference === "light" || preference === "dark" ? preference : "system";
  resolvedTheme = resolveTheme(themePreference);

  document.documentElement.dataset.theme = resolvedTheme;
  if (colorSchemeMeta) {
    colorSchemeMeta.setAttribute("content", resolvedTheme);
  }

  for (const btn of themeButtons) {
    const active = btn.dataset.themeChoice === themePreference;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-checked", String(active));
  }

  if (terminal) {
    terminal.options.theme = TERMINAL_THEMES[resolvedTheme];
  }
  if (window.CShellNotebook && typeof window.CShellNotebook.setTheme === "function") {
    window.CShellNotebook.setTheme(resolvedTheme);
  }

  if (persist) {
    try {
      localStorage.setItem(THEME_STORAGE_KEY, themePreference);
    } catch {
      // Ignore storage errors.
    }
  }
}

applyTheme(themePreference, false);

for (const btn of themeButtons) {
  btn.addEventListener("click", (event) => {
    applyTheme(btn.dataset.themeChoice, true);
    if (event.detail > 0 && !container.hidden && terminal) {
      terminal.focus();
    }
  });
}

const onSystemThemeChange = () => {
  if (themePreference === "system") {
    applyTheme("system", false);
  }
};
if (typeof mediaDark.addEventListener === "function") {
  mediaDark.addEventListener("change", onSystemThemeChange);
} else if (typeof mediaDark.addListener === "function") {
  mediaDark.addListener(onSystemThemeChange);
}

// ---------------- Global Top-Positioned Tooltip ----------------

let activeTooltipTarget = null;

function hideTooltip() {
  activeTooltipTarget = null;
  if (tooltipEl) {
    tooltipEl.hidden = true;
  }
}

function showTooltip(target) {
  if (!tooltipEl || !target) {
    return;
  }
  const text = target.dataset.tooltip;
  if (!text) {
    hideTooltip();
    return;
  }
  activeTooltipTarget = target;
  tooltipEl.textContent = text;
  tooltipEl.dataset.placement = "top";
  tooltipEl.hidden = false;

  const rect = target.getBoundingClientRect();
  const tipRect = tooltipEl.getBoundingClientRect();
  const gap = 8;
  const pad = 8;

  let placement = "top";
  let top = rect.top - tipRect.height - gap;
  if (top < pad) {
    if (rect.top >= tipRect.height + 2) {
      top = 2;
    } else {
      placement = "bottom";
      top = rect.bottom + gap;
    }
  }

  const targetCenter = rect.left + rect.width / 2;
  const left = Math.max(
    pad,
    Math.min(targetCenter - tipRect.width / 2, window.innerWidth - tipRect.width - pad),
  );
  const arrowX = Math.max(10, Math.min(targetCenter - left, tipRect.width - 10));

  tooltipEl.dataset.placement = placement;
  tooltipEl.style.left = `${Math.round(left)}px`;
  tooltipEl.style.top = `${Math.round(top)}px`;
  tooltipEl.style.setProperty("--arrow-x", `${Math.round(arrowX)}px`);
}

document.addEventListener("pointerover", (event) => {
  const target =
    event.target instanceof Element ? event.target.closest("[data-tooltip]") : null;
  if (target && target !== activeTooltipTarget) {
    showTooltip(target);
  }
});

document.addEventListener("pointerout", (event) => {
  if (!activeTooltipTarget) {
    return;
  }
  const related =
    event.relatedTarget instanceof Element
      ? event.relatedTarget.closest("[data-tooltip]")
      : null;
  if (related !== activeTooltipTarget) {
    if (related) {
      showTooltip(related);
    } else {
      hideTooltip();
    }
  }
});

document.addEventListener("focusin", (event) => {
  const target =
    event.target instanceof Element ? event.target.closest("[data-tooltip]") : null;
  if (target) {
    showTooltip(target);
  }
});

document.addEventListener("focusout", hideTooltip);
document.addEventListener("pointerdown", hideTooltip);
window.addEventListener("scroll", hideTooltip, true);
window.addEventListener("resize", hideTooltip);
window.addEventListener("keydown", (event) => {
  if (event.key === "Escape") {
    hideTooltip();
  }
});

// ---------------- PTY Terminal ----------------

terminal = new Terminal({
  allowProposedApi: false,
  cursorBlink: true,
  cursorStyle: "bar",
  fontFamily:
    'ui-monospace, "Cascadia Code", "SFMono-Regular", Consolas, "Liberation Mono", monospace',
  fontSize: 15,
  scrollback: 5000,
  theme: TERMINAL_THEMES[resolvedTheme],
});
const fitAddon = new FitAddon.FitAddon();
terminal.loadAddon(fitAddon);
terminal.open(container);
fitAddon.fit();
terminal.focus();

const basePath = window.location.pathname.endsWith("/")
  ? window.location.pathname
  : `${window.location.pathname}/`;
const protocol = window.location.protocol === "https:" ? "wss:" : "ws:";
const socket = new WebSocket(
  `${protocol}//${window.location.host}${basePath}ws`,
);
socket.binaryType = "arraybuffer";

const encoder = new TextEncoder();
const sendSize = () => {
  if (!container.hidden && socket.readyState === WebSocket.OPEN) {
    socket.send(`resize:${terminal.cols}:${terminal.rows}`);
  }
};

socket.addEventListener("open", () => {
  status.hidden = true;
  sendSize();
  if (!container.hidden) {
    terminal.focus();
  }
});

socket.addEventListener("message", (event) => {
  if (event.data instanceof ArrayBuffer) {
    terminal.write(new Uint8Array(event.data));
  }
});

socket.addEventListener("close", () => {
  status.textContent = document.body.dataset.disconnected;
  status.classList.add("disconnected");
  status.hidden = false;
});

socket.addEventListener("error", () => {
  status.textContent = document.body.dataset.disconnected;
  status.classList.add("disconnected");
  status.hidden = false;
});

terminal.onData((data) => {
  if (socket.readyState === WebSocket.OPEN) {
    socket.send(encoder.encode(data));
  }
});

// Mouse protocols and a few legacy terminal modes use arbitrary 8-bit input
// rather than Unicode text.
terminal.onBinary((data) => {
  if (socket.readyState !== WebSocket.OPEN) {
    return;
  }
  const bytes = new Uint8Array(data.length);
  for (let index = 0; index < data.length; index += 1) {
    bytes[index] = data.charCodeAt(index) & 0xff;
  }
  socket.send(bytes);
});

let resizeFrame;
const resizeObserver = new ResizeObserver(() => {
  if (container.hidden) {
    return;
  }
  cancelAnimationFrame(resizeFrame);
  resizeFrame = requestAnimationFrame(() => {
    fitAddon.fit();
    sendSize();
  });
});
resizeObserver.observe(container);

// ---------------- Mode Switcher (Terminal default | Notebook) ----------------

function setMode(mode) {
  hideTooltip();
  const isNotebook = mode === "notebook";
  container.hidden = isNotebook;
  notebookView.hidden = !isNotebook;
  nbHeaderMeta.hidden = !isNotebook;
  nbKernelBadge.hidden = !isNotebook;

  tabTerminal.classList.toggle("active", !isNotebook);
  tabTerminal.setAttribute("aria-selected", String(!isNotebook));
  tabNotebook.classList.toggle("active", isNotebook);
  tabNotebook.setAttribute("aria-selected", String(isNotebook));

  if (isNotebook) {
    if (window.CShellNotebook) {
      window.CShellNotebook.activate(basePath);
    }
  } else {
    requestAnimationFrame(() => {
      fitAddon.fit();
      sendSize();
      terminal.focus();
    });
  }
}

tabTerminal.addEventListener("click", () => setMode("terminal"));
tabNotebook.addEventListener("click", () => setMode("notebook"));

window.addEventListener("beforeunload", (event) => {
  if (window.CShellNotebook && window.CShellNotebook.hasUnsavedChanges()) {
    event.preventDefault();
    event.returnValue = "";
    return;
  }
  socket.close();
});
