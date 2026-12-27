// Función llamada como `(…)(número, acción, texto)` en el mundo aislado de la última lectura.
(n, action, text) => {
  const found = (globalThis.kyoRefs || [])[n - 1];
  const el = found && found.el;
  if (!el || !el.isConnected) return { error: 'Ese elemento ya no está en la página; vuelve a leerla con browser_read' };
  el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  if (action === 'type') {
    if (globalThis.kyoSecret(el))
      return { error: 'Ese campo es una contraseña, un código o una tarjeta: pide al usuario que lo escriba él en la ventana del navegador' };
    if (el.disabled || el.readOnly) return { error: 'Ese campo no se puede editar' };
    if (el.tagName === 'SELECT') {
      const wanted = text.trim().toLowerCase();
      const options = [...el.options];
      const option = options.find((o) => o.text.trim().toLowerCase() === wanted) || options.find((o) => o.value.toLowerCase() === wanted);
      if (!option) return { error: 'La lista no tiene esa opción' };
      el.value = option.value;
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
      return { done: true };
    }
    el.focus();
    if (typeof el.select === 'function') el.select();
    else if (el.isContentEditable) el.ownerDocument.getSelection().selectAllChildren(el);
    else return { error: 'Ese elemento no admite texto' };
    return { focused: true };
  }
  // Un enlace partido en varias líneas tiene varias cajas: el centro de la suma puede caer fuera.
  const box = [...el.getClientRects()].find((r) => r.width > 1 && r.height > 1);
  if (!box) return { error: 'Ese elemento no está visible' };
  let x = box.left + box.width / 2;
  let y = box.top + box.height / 2;
  const root = el.getRootNode();
  const hit = root.elementFromPoint(x, y);
  const label = hit && hit.closest && hit.closest('label');
  if (hit && !el.contains(hit) && !hit.contains(el) && !(label && label.control === el))
    return { error: 'Otro elemento lo tapa (quizá un aviso abierto): ' + (hit.innerText || hit.tagName).trim().slice(0, 100) };
  for (let w = el.ownerDocument.defaultView; w !== window && w.frameElement; w = w.parent) {
    const frame = w.frameElement.getBoundingClientRect();
    x += frame.left + w.frameElement.clientLeft;
    y += frame.top + w.frameElement.clientTop;
  }
  return { x, y };
}
