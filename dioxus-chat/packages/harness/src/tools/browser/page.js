// Se ejecuta en un mundo aislado: la página no puede leer ni alterar estas referencias.
(() => {
  const MAX_CHARS = 60000;
  const refs = [];
  globalThis.kyoRefs = refs;
  const SELECTOR =
    'a[href],button,input:not([type=hidden]),select,textarea,summary,[contenteditable=""],[contenteditable="true"],' +
    ['button', 'link', 'menuitem', 'tab', 'checkbox', 'radio', 'option', 'combobox', 'switch', 'textbox', 'searchbox']
      .map((r) => `[role=${r}]`)
      .join(',');
  const clean = (t, max) => {
    const s = (t || '').replace(/\s+/g, ' ').trim();
    return s.length > max ? s.slice(0, max) + '…' : s;
  };
  // Datos que escribe el usuario, nunca el modelo.
  globalThis.kyoSecret = (el) => {
    const auto = (el.getAttribute('autocomplete') || '').toLowerCase();
    return el.type === 'password' || /(^|\s)(cc-|one-time-code|current-password|new-password)/.test(auto);
  };
  const labelOf = (el) =>
    clean(
      el.getAttribute('aria-label') ||
        (el.labels && el.labels[0] && el.labels[0].innerText) ||
        el.innerText ||
        el.getAttribute('placeholder') ||
        el.getAttribute('title') ||
        (el.querySelector && el.querySelector('img[alt]') && el.querySelector('img[alt]').alt) ||
        (['submit', 'button', 'reset'].includes(el.type) && el.value) ||
        el.getAttribute('name') ||
        '',
      120,
    );
  const kindOf = (el) => {
    const role = el.getAttribute('role');
    if (role) return role;
    const tag = el.tagName.toLowerCase();
    if (tag === 'a') return 'enlace';
    if (tag === 'button' || tag === 'summary') return 'botón';
    if (tag === 'select') return 'lista';
    if (tag === 'input') {
      if (['submit', 'button', 'reset', 'image'].includes(el.type)) return 'botón';
      return ['checkbox', 'radio', 'file'].includes(el.type) ? el.type : 'campo';
    }
    return 'campo';
  };
  let out = '';
  let full = false;
  const put = (s) => {
    if (out.length > MAX_CHARS) full = true;
    else out += s;
  };
  const line = () => {
    if (out && !out.endsWith('\n')) put('\n');
  };
  const describe = (el) => {
    const label = labelOf(el);
    const kind = kindOf(el);
    const secret = globalThis.kyoSecret(el);
    const search = el.type === 'search' || kind === 'searchbox' || /search|buscar|búsqueda/i.test(label + ' ' + (el.name || ''));
    refs.push({ el, label, search });
    let s = `[${refs.length}] ${kind} «${label}»`;
    if (secret) s += ' (lo escribe el usuario)';
    else if (el.tagName === 'SELECT') {
      s += ` = ${clean(el.selectedOptions[0] && el.selectedOptions[0].text, 80)}`;
      s += ` (opciones: ${clean([...el.options].map((o) => o.text).join(' | '), 400)})`;
    } else if (el.type === 'checkbox' || el.type === 'radio') s += el.checked ? ' (marcado)' : ' (sin marcar)';
    else if (kind === 'campo' && 'value' in el) s += ` = ${clean(el.value, 200) || '(vacío)'}`;
    if (el.disabled || el.getAttribute('aria-disabled') === 'true') s += ' (desactivado)';
    if (el.tagName === 'A' && el.host && el.host !== location.host) s += ` → ${el.host}`;
    put(s + ' ');
  };
  const walk = (node) => {
    if (full) return;
    if (node.nodeType === Node.TEXT_NODE) {
      const t = node.data.replace(/\s+/g, ' ');
      if (t.trim()) put(t);
      return;
    }
    if (node.nodeType === Node.DOCUMENT_NODE || node.nodeType === Node.DOCUMENT_FRAGMENT_NODE) {
      node.childNodes.forEach(walk);
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    const tag = node.tagName;
    if (['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'SVG', 'svg'].includes(tag)) return;
    const display = getComputedStyle(node).display;
    // `contents` no tiene caja propia, pero sí hijos visibles.
    if (display !== 'contents' && !node.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) {
      // Un hijo puede volver a ser visible, salvo con display: none.
      if (display !== 'none' && getComputedStyle(node).visibility !== 'visible') node.childNodes.forEach((c) => c.nodeType === 1 && walk(c));
      return;
    }
    const block = !display.startsWith('inline') && display !== 'contents';
    if (block) line();
    if (/^H[1-6]$/.test(tag)) put('#'.repeat(+tag[1]) + ' ');
    if (tag === 'IFRAME') {
      let inner = null;
      try {
        inner = node.contentDocument;
      } catch (e) {}
      if (inner && inner.body) walk(inner.body);
      else put(`(marco de otro sitio, sin acceso: ${clean(node.title || node.src, 100)}) `);
    } else if (node.matches(SELECTOR)) {
      describe(node);
      if (node.isContentEditable) put(`= ${clean(node.innerText, 500) || '(vacío)'} `);
    } else {
      if (tag === 'IMG' && node.alt) put(`(imagen: ${clean(node.alt, 100)}) `);
      (node.shadowRoot || node).childNodes.forEach(walk);
      if (node.shadowRoot) node.querySelectorAll(':scope > [slot]').forEach(walk);
    }
    if (block) line();
  };
  if (document.body) walk(document.body);
  return {
    origin: location.origin,
    url: location.origin + location.pathname,
    title: document.title,
    text: out.replace(/\n{2,}/g, '\n').trim(),
    cut: full,
    refs: refs.map((r) => ({ label: r.label, search: r.search })),
  };
})()
