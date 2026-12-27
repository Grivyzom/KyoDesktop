// Puente xterm.js <-> Rust (Kyo Desktop). Se ejecuta dentro de un `document::eval` de larga vida:
//   Rust -> JS: dioxus.recv()  {op: create|data|paste|exit|error|status|focus|dispose|refit}
//   JS -> Rust: dioxus.send()  {op: ready|input|binary|copy|paste|resize|restart}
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

// El WebView carga desde http://dioxus.index.html, que no es un contexto seguro: ahí
// `navigator.clipboard` no existe. El portapapeles lo lee y escribe Rust (op copy / paste).
function copySelection(tab, term) {
  const text = term.getSelection();
  if (!text) return false;
  dioxus.send({ op: 'copy', tab, text });
  term.clearSelection();
  return true;
}

function requestPaste(tab) {
  dioxus.send({ op: 'paste', tab });
}

// Deshacer/rehacer de lo escrito en la línea actual. Solo recuerda texto insertado justo antes del
// cursor, así que deshacer es borrar hacia atrás y funciona igual en cmd, bash o un host SSH.
// Cualquier tecla que mueva el cursor o cambie la línea por otra vía olvida el historial.
function createLineHistory() {
  let undo = [];
  let redo = [];
  const reset = () => { undo = []; redo = []; };
  return {
    reset,
    canUndo: () => undo.length > 0,
    canRedo: () => redo.length > 0,
    record(data) {
      if (data === '\x7f') {
        redo = [];
        if (!undo.length) return;
        const rest = Array.from(undo.pop()).slice(0, -1).join('');
        if (rest) undo.push(rest);
        return;
      }
      const pasted = data.startsWith('\x1b[200~') && data.endsWith('\x1b[201~');
      const text = pasted ? data.slice(6, -6) : data;
      // Controles y caracteres que no equivalen a un solo borrado (combinados, emoji).
      if (!text || /[\x00-\x1f\x7f\u200d\ufe0f\p{M}\u{10000}-\u{10ffff}]/u.test(text)) {
        reset();
        return;
      }
      redo = [];
      const last = undo[undo.length - 1];
      const sameWord = last !== undefined && text.length === 1 && !(/\s$/.test(last) && /\S/.test(text));
      if (sameWord) undo[undo.length - 1] = last + text;
      else undo.push(text);
    },
    undo() {
      const text = undo.pop();
      redo.push(text);
      return '\x7f'.repeat(Array.from(text).length);
    },
    redo() {
      const text = redo.pop();
      undo.push(text);
      return text;
    },
  };
}

async function createTerm(tab, nativeUndo) {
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
  const history = createLineHistory();
  const t = { term, fit, el, history, exited: false, lastCols: 0, lastRows: 0 };
  terms.set(tab, t);

  // Atajos: Ctrl+C con selección copia (sin selección interrumpe), Ctrl+Shift+C/V, Ctrl+V pega,
  // Ctrl+Z / Ctrl+Y deshacen y rehacen. PowerShell ya trae deshacer propio (PSReadLine), y las
  // apps a pantalla completa reciben la tecla tal cual. Sin nada que deshacer, Ctrl+Z llega al
  // shell y sigue suspendiendo procesos.
  term.attachCustomKeyEventHandler((ev) => {
    if (ev.type !== 'keydown') return true;
    const k = ev.key.toLowerCase();
    if (ev.ctrlKey && !ev.altKey && k === 'c' && (ev.shiftKey || term.hasSelection())) {
      copySelection(tab, term);
      ev.preventDefault();
      return false;
    }
    if (ev.ctrlKey && !ev.altKey && k === 'v') {
      if (!t.exited) requestPaste(tab);
      ev.preventDefault();
      return false;
    }
    const lineEditing = !nativeUndo && !t.exited && term.buffer.active.type === 'normal';
    if (lineEditing && ev.ctrlKey && !ev.altKey && !ev.shiftKey) {
      const undoing = k === 'z' && history.canUndo();
      if (undoing || (k === 'y' && history.canRedo())) {
        dioxus.send({ op: 'input', tab, data: undoing ? history.undo() : history.redo() });
        ev.preventDefault();
        return false;
      }
    }
    return true;
  });
  el.addEventListener('contextmenu', (ev) => {
    ev.preventDefault();
    if (!copySelection(tab, term) && !t.exited) requestPaste(tab);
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
    if (term.buffer.active.type === 'normal') history.record(data);
    else history.reset();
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
      createTerm(m.tab, m.native_undo);
      break;
    case 'data':
      if (t) t.term.write(b64ToBytes(m.b64));
      break;
    case 'paste':
      if (t && !t.exited) t.term.paste(m.text);
      break;
    case 'status':
      if (t) t.term.write(m.text);
      break;
    case 'exit':
      if (t) {
        t.exited = true;
        t.history.reset();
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
