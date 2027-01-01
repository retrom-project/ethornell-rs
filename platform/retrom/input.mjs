// Retrom additions: MPL-2.0.
export function attachInput(canvas, send, gesture, getSize = () => ({width: canvas.width, height: canvas.height}), inputGate = null) {
  const bindings = [], keys = new Set();
  const listen = (target, name, handler, options) => {target.addEventListener(name, handler, options);
    bindings.push(() => target.removeEventListener(name, handler, options));};
  const point = event => {
    const r = canvas.getBoundingClientRect();
    const dims = getSize?.() ?? {width: canvas.width, height: canvas.height};
    const w = Math.max(dims.width || 1, 1), h = Math.max(dims.height || 1, 1);
    const x = (event.clientX - r.left) * w / Math.max(r.width, 1);
    const y = (event.clientY - r.top) * h / Math.max(r.height, 1);
    return [Math.min(Math.max(x, 0), Math.max(w - 1, 0)), Math.min(Math.max(y, 0), Math.max(h - 1, 0))];
  };
  for (const type of ["pointermove", "pointerdown", "pointerup"]) listen(canvas, type, event => {
    const [x, y] = point(event), code = event.button === 0 ? 1 : event.button === 2 ? 2 : 0;
    if (type === "pointerdown") {
      canvas.focus();
      if (event.isTrusted) canvas.setPointerCapture(event.pointerId);
      gesture();
      if (code && inputGate && !inputGate.allowPointerDown(code)) {event.preventDefault(); return;}
    } else if (type === "pointerup") {
      if (code && inputGate && !inputGate.allowPointerUp(code)) {event.preventDefault(); return;}
    } else if (inputGate && !inputGate.allowPointerMove()) {
      event.preventDefault(); return;
    }
    if (type === "pointermove") send([1, x, y, 0, 0]);
    else if (code) {
      if (type === "pointerdown" || !inputGate?.isBusy()) send([1, x, y, 0, 0]);
      send([type === "pointerdown" ? 2 : 3, x, y, code, 0]);
    }
    event.preventDefault();
  });
  listen(canvas, "pointerleave", event => {if (!event.buttons && (!inputGate || inputGate.allowPointerMove())) send([1, -1, -1, 0, 0]);});
  const release = () => {keys.clear(); inputGate?.reset(); send([7, 0, 0, 0, 0]);};
  listen(canvas, "pointercancel", release); listen(window, "blur", release);
  listen(canvas, "contextmenu", event => event.preventDefault());
  listen(canvas, "wheel", event => {
    if (inputGate && !inputGate.allowWheel()) {event.preventDefault(); return;}
    const [x, y] = point(event); send([6, x, y, 0, -Math.sign(event.deltaY)]); event.preventDefault();
  }, {passive: false});
  for (const type of ["keydown", "keyup"]) listen(window, type, event => {
    if (event.isComposing || event.metaKey || !event.keyCode) return;
    const down = type === "keydown";
    if (down) {
      gesture();
      if (inputGate && !inputGate.allowKeyDown(event.keyCode)) {event.preventDefault(); return;}
      keys.add(event.keyCode);
    } else {
      keys.delete(event.keyCode);
      if (inputGate && !inputGate.allowKeyUp(event.keyCode)) {event.preventDefault(); return;}
    }
    send([down ? 4 : 5, 0, 0, event.keyCode, 0]); event.preventDefault();
  });
  const dispose = () => {release(); for (const remove of bindings) remove();};
  dispose.release = release; return dispose;
}
