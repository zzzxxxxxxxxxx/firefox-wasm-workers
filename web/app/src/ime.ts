// IME support for Chinese and other composition-based input methods.
//
// Gecko receives keyboard events from the canvas, but a canvas is not an
// editable element, so browsers do not expose their native IME candidate UI.
// Keep a tiny native input focused as the composition target, then paste the
// committed text into the engine through the existing clipboard shortcut.

export function attachImeSupport(canvas: HTMLCanvasElement): void {
  if (document.querySelector("[data-ime-layer]")) return;

  const debug = (...args: unknown[]) => console.log("[ime]", ...args);

  const ime = document.createElement("input");
  ime.setAttribute("data-ime-layer", "1");
  ime.setAttribute("autocomplete", "off");
  ime.setAttribute("autocorrect", "off");
  ime.setAttribute("spellcheck", "false");
  ime.style.cssText = [
    "position:fixed",
    "left:0",
    "top:0",
    "width:1px",
    "height:1px",
    "padding:0",
    "border:0",
    "opacity:0",
    "outline:none",
    "background:transparent",
    "z-index:2147483647",
    "font-size:16px",
    "pointer-events:none",
  ].join(";");
  document.body.appendChild(ime);

  let composing = false;

  const focusIme = () => {
    ime.focus({ preventScroll: true });
    debug("focus -> ime input");
  };
  canvas.addEventListener("mousedown", () => setTimeout(focusIme, 0), true);
  canvas.addEventListener("focus", focusIme);
  canvas.addEventListener("click", focusIme);
  setTimeout(focusIme, 400);

  const dispatchToCanvas = (event: KeyboardEvent, type: "keydown" | "keyup") => {
    const forwarded = new KeyboardEvent(type, {
      key: event.key,
      code: event.code,
      keyCode: event.keyCode,
      which: event.which,
      charCode: event.key.length === 1 ? event.key.codePointAt(0)! : 0,
      ctrlKey: event.ctrlKey,
      metaKey: event.metaKey,
      altKey: event.altKey,
      shiftKey: event.shiftKey,
      bubbles: true,
      cancelable: true,
    });
    debug("forward", type, event.key, "code=" + event.code);
    canvas.dispatchEvent(forwarded);
  };

  const onKey = (event: KeyboardEvent, type: "keydown" | "keyup") => {
    if (composing || event.key === "Process" || event.isComposing) {
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    // Synthetic events are the ones we forwarded above; let them reach the
    // engine listener instead of forwarding recursively.
    if (!event.isTrusted) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    dispatchToCanvas(event, type);
  };

  document.addEventListener("keydown", (event) => onKey(event, "keydown"), true);
  document.addEventListener("keyup", (event) => onKey(event, "keyup"), true);

  ime.addEventListener("compositionstart", () => {
    composing = true;
    ime.value = "";
    debug("compositionstart");
  });
  ime.addEventListener("compositionupdate", () => {
    debug("compositionupdate", ime.value);
  });
  ime.addEventListener("compositionend", (event: CompositionEvent) => {
    composing = false;
    const text = event.data ?? "";
    ime.value = "";
    debug("compositionend", JSON.stringify(text));
    if (text) void pasteToEngine(text);
  });

  ime.addEventListener("beforeinput", (event) => {
    if (!composing) event.preventDefault();
  });
  ime.addEventListener("input", () => {
    if (!composing) ime.value = "";
  });

  async function pasteToEngine(text: string): Promise<void> {
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
      }
      const paste = (type: "keydown" | "keyup") =>
        canvas.dispatchEvent(
          new KeyboardEvent(type, {
            key: "v",
            code: "KeyV",
            keyCode: 86,
            which: 86,
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      paste("keydown");
      paste("keyup");
    } catch (error) {
      console.warn("[ime] paste failed:", error);
    }
  }
}
