// Puente xterm.js <-> Rust (Kyo Desktop). Se ejecuta dentro de un `document::eval` de larga vida:
//   Rust -> JS: dioxus.recv()  {op: create|data|exit|error|status|focus|dispose|refit}
//   JS -> Rust: dioxus.send()  {op: ready|input|binary|resize|restart}
// La librería xterm.js (UMD) se ha cargado justo antes en este mismo script.

const terms = new Map();
const rootEl = () => document.querySelector('.kyo-term-root') || document.documentElement;

function cssVar(name, fallback) {
  const v = getComputedStyle(rootEl()).getPropertyValue(name).trim();
  return v || fallback;
}

function buildTheme() {
  const bg = cssVar('--kyo-term-bg', cssVar('--kyo-surface-0', ''));
  const fg = cssVar('--kyo-fg-primary', '');
  const accent = cssVar('--kyo-accent', '');
  const theme = {};
  if (bg) theme.background = bg;
  if (fg) { theme.foreground = fg; theme.cursorAccent = bg || undefined; }
  if (accent) theme.cursor = accent;
  const sel = cssVar('--kyo-accent-soft', '');
  if (sel) theme.selectionBackground = sel;
  return theme;
}

function monoFont() {
  return cssVar('--kyo-term-font', 'ui-monospace, Consolas, monospace');
}

function b64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

async function waitForEl(id) {
  for (let i = 0; i < 200; i++) {
    const el = document.getElementById(id);
    if (el) return el;
    await new Promise((r) => requestAnimationFrame(r));
  }
  return null;
}

function fitTerm(t) {
  const el = t.el;
  if (!el || !el.isConnected || el.offsetWidth < 20 || el.offsetHeight < 20) return;
  try {
    t.fit.fit();
  } catch (_) {}
}

async function copySelection(term) {
  const s = term.getSelection();
  if (!s) return false;
  try { await navigator.clipboard.writeText(s); } catch (_) {}
  term.clearSelection();
  return true;
}

async function pasteInto(term) {
  try {
    const text = await navigator.clipboard.readText();
    if (text) term.paste(text);
  } catch (_) {}
}

async function createTerm(tab) {
  if (terms.has(tab)) return;
  const el = await waitForEl('kyo-term-' + tab);
  if (!el) return;
  const term = new Terminal({
    allowProposedApi: false,
    cursorBlink: true,
    fontFamily: monoFont(),
    fontSize: 13,
    lineHeight: 1.15,
    scrollback: 5000,
    minimumContrastRatio: 4.5,
    theme: buildTheme(),
  });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(el);
  const t = { term, fit, el, exited: false, lastCols: 0, lastRows: 0 };
  terms.set(tab, t);

  // Atajos tipo Windows Terminal: Ctrl+C con selección copia, Ctrl+Shift+C/V, Ctrl+V pega.
  term.attachCustomKeyEventHandler((ev) => {
    if (ev.type !== 'keydown') return true;
    const k = ev.key.toLowerCase();
    if (ev.ctrlKey && !ev.altKey && k === 'c' && (ev.shiftKey || term.hasSelection())) {
      copySelection(term);
      ev.preventDefault();
      return false;
    }
    if (ev.ctrlKey && !ev.altKey && k === 'v') {
      pasteInto(term);
      ev.preventDefault();
      return false;
    }
    return true;
  });
  el.addEventListener('contextmenu', async (ev) => {
    ev.preventDefault();
    if (!(await copySelection(term))) pasteInto(term);
  });

  term.onData((data) => {
    if (t.exited) {
      if (data === '\r') {
        t.exited = false;
        term.reset();
        dioxus.send({ op: 'restart', tab, cols: term.cols, rows: term.rows });
      }
      return;
    }
    dioxus.send({ op: 'input', tab, data });
  });
  term.onBinary((data) => dioxus.send({ op: 'binary', tab, data }));
  term.onResize(({ cols, rows }) => {
    if (cols === t.lastCols && rows === t.lastRows) return;
    t.lastCols = cols;
    t.lastRows = rows;
    dioxus.send({ op: 'resize', tab, cols, rows });
  });

  let pending = 0;
  t.observer = new ResizeObserver(() => {
    cancelAnimationFrame(pending);
    pending = requestAnimationFrame(() => fitTerm(t));
  });
  t.observer.observe(el);

  fitTerm(t);
  t.lastCols = term.cols;
  t.lastRows = term.rows;
  term.focus();
  dioxus.send({ op: 'ready', tab, cols: term.cols, rows: term.rows });
}

function applyTheme() {
  const theme = buildTheme();
  const font = monoFont();
  for (const t of terms.values()) {
    t.term.options.theme = theme;
    if (t.term.options.fontFamily !== font) t.term.options.fontFamily = font;
  }
}

// Seguir el cambio claro/oscuro de la app.
new MutationObserver(() => requestAnimationFrame(applyTheme)).observe(document.documentElement, {
  attributes: true,
  attributeFilter: ['class', 'style'],
});

while (true) {
  const m = await dioxus.recv();
  const t = terms.get(m.tab);
  switch (m.op) {
    case 'create':
      createTerm(m.tab);
      break;
    case 'data':
      if (t) t.term.write(b64ToBytes(m.b64));
      break;
    case 'status':
      if (t) t.term.write(m.text);
      break;
    case 'exit':
      if (t) {
        t.exited = true;
        const code = m.code === null || m.code === undefined ? '' : ' (código ' + m.code + ')';
        t.term.write('\r\n\x1b[2m[Proceso terminado' + code + '. Pulsa Enter para reiniciar]\x1b[0m\r\n');
      }
      break;
    case 'error':
      if (t) {
        t.exited = true;
        t.term.write('\r\n\x1b[31m' + m.msg + '\x1b[0m\r\n\x1b[2m[Pulsa Enter para reintentar]\x1b[0m\r\n');
      }
      break;
    case 'focus':
      if (t) {
        requestAnimationFrame(() => {
          fitTerm(t);
          t.term.focus();
        });
      }
      break;
    case 'refit':
      for (const x of terms.values()) fitTerm(x);
      applyTheme();
      break;
    case 'dispose':
      if (t) {
        t.observer.disconnect();
        t.term.dispose();
        terms.delete(m.tab);
      }
      break;
  }
}
