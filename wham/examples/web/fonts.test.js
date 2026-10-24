// Tests for declaring font faces from a URL or from bytes.
// Run with: bun test wham/examples/web
import { describe, expect, test } from "bun:test";
import { declareFontFace } from "./fonts.js";

function fakeApp() {
  const calls = [];
  return { calls, declare_font_face: (...args) => calls.push(args) };
}

const answer = (bytes, ok = true, status = 200) => async () => ({ ok, status, arrayBuffer: async () => bytes.buffer });

describe("declareFontFace", () => {
  test("fetches a url and declares the bytes", async () => {
    const app = fakeApp();
    await declareFontFace(app, { family: "Inter", url: "Inter.woff2", weight: [100, 900] }, answer(new Uint8Array([1, 2, 3])));
    expect(app.calls).toEqual([["Inter", 100, 900, false, new Uint8Array([1, 2, 3])]]);
  });

  test("takes bytes without fetching and reads the weight from the font when none is given", async () => {
    const app = fakeApp();
    const never = async () => { throw new Error("must not fetch"); };
    await declareFontFace(app, { family: "Inter", bytes: new Uint8Array([9]), style: "italic" }, never);
    expect(app.calls).toEqual([["Inter", 0, 0, true, new Uint8Array([9])]]);
  });

  test("a single weight is a one-weight range", async () => {
    const app = fakeApp();
    await declareFontFace(app, { family: "Inter", bytes: new Uint8Array([9]), weight: 700 });
    expect(app.calls[0].slice(1, 3)).toEqual([700, 700]);
  });

  test("a failed fetch names the face and the status", async () => {
    const app = fakeApp();
    await expect(declareFontFace(app, { family: "Inter", url: "x.woff2" }, answer(new Uint8Array(), false, 404))).rejects.toThrow("Inter");
    expect(app.calls).toEqual([]);
  });

  test("a face with neither url nor bytes is refused", async () => {
    await expect(declareFontFace(fakeApp(), { family: "Inter" })).rejects.toThrow("url or bytes");
  });
});
