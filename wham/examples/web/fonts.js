// Font declaration for the web host. Wham ships no product fonts: the app or a kit declares its own.
//
// Declare a face once, like a CSS @font-face rule, from a URL or from bytes. TTF, OTF and WOFF2
// load. A variable font declares one face that serves every weight on its axis.
//
//   await declareFontFace(app, { family: "Inter", url: "Inter-Variable.woff2" });
//   await declareFontFace(app, { family: "Inter", url: "Inter-Italic.woff2", style: "italic" });
//   app.set_default_font_family("Inter");
//   app.set_font_fallback("Inter", ["Noto Emoji"]);
//
// `weight` is a number or a [min, max] pair. Leave it out and the font says what it serves.

/**
 * @param {{declare_font_face: Function}} app the WasmApp
 * @param {{family: string, url?: string, bytes?: Uint8Array, weight?: number | [number, number], style?: "normal" | "italic"}} face
 * @param {(url: string) => Promise<{ok: boolean, status: number, arrayBuffer: () => Promise<ArrayBuffer>}>} [fetchFn]
 */
export async function declareFontFace(app, face, fetchFn = globalThis.fetch) {
  let bytes = face.bytes;
  if (!bytes) {
    if (!face.url) throw new Error(`font face ${face.family}: give a url or bytes`);
    const response = await fetchFn(face.url);
    if (!response.ok) throw new Error(`font face ${face.family}: ${face.url} answered ${response.status}`);
    bytes = new Uint8Array(await response.arrayBuffer());
  }
  const [min, max] = Array.isArray(face.weight) ? face.weight : face.weight ? [face.weight, face.weight] : [0, 0];
  app.declare_font_face(face.family, min, max, face.style === "italic", bytes);
}
