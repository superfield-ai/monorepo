// Tests for the hidden textarea that opens the iOS virtual keyboard.
// Run with: bun test wham/examples/web
//
// iOS Safari scrolls the page to the focused element. The textarea must sit
// over the place the user touched at the moment it takes focus. It must stay
// over the focused widget in page coordinates afterwards.
import { describe, expect, test } from "bun:test";
import { focusTextareaForTouch, repositionTextarea } from "./textarea.js";

function fakeTextarea() {
  const ta = { style: {}, focusCalls: [] };
  ta.focus = (opts) => {
    ta.focusCalls.push({ opts, left: ta.style.left, top: ta.style.top });
  };
  return ta;
}

describe("hidden textarea placement", () => {
  test("sits over the touch point when it takes focus", () => {
    const ta = fakeTextarea();
    repositionTextarea(ta, null, 2, { x: 0, y: 0 });
    focusTextareaForTouch(ta, 140, 920);
    expect(ta.focusCalls.length).toBe(1);
    expect(ta.focusCalls[0].opts).toEqual({ preventScroll: true });
    expect(ta.focusCalls[0].left).toBe("140px");
    expect(ta.focusCalls[0].top).toBe("920px");
  });

  test("covers the focused widget in page coordinates when the canvas is offset", () => {
    const ta = fakeTextarea();
    // Widget at physical (20, 40) size 200x80 on a dpr-2 canvas whose
    // top-left corner is at page (0, 300).
    repositionTextarea(ta, [20, 40, 200, 80], 2, { x: 0, y: 300 });
    expect(ta.style.left).toBe("10px");
    expect(ta.style.top).toBe("320px");
    expect(ta.style.width).toBe("100px");
    expect(ta.style.height).toBe("40px");
  });

  test("stays put when no widget is focused", () => {
    const ta = fakeTextarea();
    repositionTextarea(ta, [20, 1800, 200, 80], 2, { x: 0, y: 0 });
    repositionTextarea(ta, null, 2, { x: 0, y: 0 });
    expect(ta.style.left).toBe("10px");
    expect(ta.style.top).toBe("900px");
  });
});
