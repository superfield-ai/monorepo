// Hidden textarea proxy for the mobile virtual keyboard.
//
// iOS Safari opens the keyboard only for a focused DOM text field. It also
// scrolls the page to bring the focused field into view. Moving the textarea
// offscreen does not stop that scroll. The textarea must sit where the user is
// looking at the moment it takes focus.
//
// Two rules follow:
//   1. On touch, move the textarea under the finger before calling focus().
//      The canvas has not chosen a focused widget yet at that point.
//   2. Each frame, cover the focused widget in page coordinates. That means
//      adding the canvas's page offset to the widget's canvas rect. When no
//      widget is focused, leave the textarea where it is. Parking it at the
//      page origin makes iOS scroll to the top.
//
// The functions here take plain values so `textarea.test.js` can run them
// under `bun test` with no browser.

/** Line height used for the 1-pixel-wide box placed under a touch point. */
const TOUCH_BOX_HEIGHT_PX = 16;

/**
 * Create the hidden textarea and attach it to `doc.body`.
 * @param {Document} doc
 * @returns {HTMLTextAreaElement}
 */
export function createHiddenTextarea(doc) {
  const ta = doc.createElement("textarea");
  ta.setAttribute("autocapitalize", "off");
  ta.setAttribute("autocomplete", "off");
  ta.setAttribute("autocorrect", "off");
  ta.setAttribute("spellcheck", "false");
  ta.setAttribute("aria-hidden", "true");
  ta.setAttribute("tabindex", "-1");
  Object.assign(ta.style, {
    position: "absolute",
    top: "0px",
    left: "0px",
    width: "1px",
    height: "1px",
    opacity: "0",
    pointerEvents: "none",
    zIndex: "-1",
    padding: "0",
    border: "none",
    outline: "none",
    resize: "none",
    overflow: "hidden",
    // Prevent iOS zoom on focus.
    fontSize: "16px",
  });
  doc.body.appendChild(ta);
  return ta;
}

/**
 * Page coordinates of the canvas's top-left corner.
 * @param {HTMLCanvasElement} canvas
 * @param {Window} win
 * @returns {{x: number, y: number}}
 */
export function canvasPageOrigin(canvas, win) {
  const r = canvas.getBoundingClientRect();
  return { x: r.left + win.scrollX, y: r.top + win.scrollY };
}

/**
 * Cover the focused widget with the textarea.
 *
 * `rectArray` is `[x, y, w, h]` in canvas physical pixels, or null when no
 * widget is focused. `canvasOrigin` is the canvas's page offset in CSS pixels.
 * @param {{style: object}} ta
 * @param {ArrayLike<number>|null} rectArray
 * @param {number} dpr
 * @param {{x: number, y: number}} canvasOrigin
 */
export function repositionTextarea(ta, rectArray, dpr, canvasOrigin) {
  if (!rectArray) {
    return;
  }
  const x = canvasOrigin.x + rectArray[0] / dpr;
  const y = canvasOrigin.y + rectArray[1] / dpr;
  const w = rectArray[2] / dpr;
  const h = rectArray[3] / dpr;
  ta.style.left = `${x}px`;
  ta.style.top = `${y}px`;
  ta.style.width = `${Math.max(w, 1)}px`;
  ta.style.height = `${Math.max(h, 1)}px`;
}

/**
 * Move the textarea under a touch point, then focus it.
 * `pageX` and `pageY` come from the pointer event.
 * @param {{style: object, focus: Function}} ta
 * @param {number} pageX
 * @param {number} pageY
 */
export function focusTextareaForTouch(ta, pageX, pageY) {
  ta.style.left = `${pageX}px`;
  ta.style.top = `${pageY}px`;
  ta.style.width = "1px";
  ta.style.height = `${TOUCH_BOX_HEIGHT_PX}px`;
  ta.focus({ preventScroll: true });
}
