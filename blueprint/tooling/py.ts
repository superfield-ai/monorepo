// Python semantics the retired Python tools relied on, so the bun tools print the same bytes for the same
// rules (blueprint-tooling-to-bun-typescript). Each helper names the Python behaviour it reproduces:
// str() and repr(), json.dumps, sorting by code point, the `re` word boundary, str.splitlines,
// glob.glob, pathlib ordering and fnmatch. Nothing here is a general Python emulation: it covers the
// values YAML rule files load into (see tooling/pyyaml.ts).
import { Glob } from "bun";
import * as fs from "node:fs";
import * as path from "node:path";
import { PyDate, PyDateTime, PyFloat, type Py } from "./pyyaml.ts";

export class PyTypeError extends Error {
  override name = "TypeError";
}

/** Code point order, as Python compares str. JS `<` compares UTF-16 units, which differs past U+FFFF. */
export function compareStr(a: string, b: string): number {
  const n = Math.min(a.length, b.length);
  for (let i = 0; i < n; i++) {
    let x = a.charCodeAt(i);
    let y = b.charCodeAt(i);
    if (x === y) continue;
    // Surrogates (astral code points) sort above every other BMP unit.
    if (x >= 0xd800 && x <= 0xdfff) x += 0x2000;
    else if (x >= 0xe000) x -= 0x800;
    if (y >= 0xd800 && y <= 0xdfff) y += 0x2000;
    else if (y >= 0xe000) y -= 0x800;
    return x - y;
  }
  return a.length - b.length;
}

function isNum(v: unknown): v is number | bigint | PyFloat | boolean {
  return typeof v === "number" || typeof v === "bigint" || typeof v === "boolean" || v instanceof PyFloat;
}

function num(v: number | bigint | PyFloat | boolean): number {
  if (v instanceof PyFloat) return v.value;
  return Number(v);
}

/** Python's `<` for the values the tools sort: str, numbers, and tuples (arrays) of them. Mixed types raise. */
export function pyCompare(a: unknown, b: unknown): number {
  if (typeof a === "string" && typeof b === "string") return compareStr(a, b);
  if (isNum(a) && isNum(b)) {
    if (typeof a === "bigint" && typeof b === "bigint") return a < b ? -1 : a > b ? 1 : 0;
    const x = num(a);
    const y = num(b);
    return x < y ? -1 : x > y ? 1 : 0;
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    const n = Math.min(a.length, b.length);
    for (let i = 0; i < n; i++) {
      if (pyEq(a[i], b[i])) continue;
      return pyCompare(a[i], b[i]);
    }
    return a.length - b.length;
  }
  throw new PyTypeError(`'<' not supported between instances of '${pyTypeName(b)}' and '${pyTypeName(a)}'`);
}

export function pySorted<T>(items: Iterable<T>, key: (item: T) => unknown = (x) => x): T[] {
  // Array.prototype.sort is stable, as Python's sorted is.
  return [...items].sort((a, b) => pyCompare(key(a), key(b)));
}

function pyTypeName(v: unknown): string {
  if (v === null || v === undefined) return "NoneType";
  if (typeof v === "string") return "str";
  if (typeof v === "boolean") return "bool";
  if (typeof v === "number" || typeof v === "bigint") return "int";
  if (v instanceof PyFloat) return "float";
  if (v instanceof PyDate) return "date";
  if (v instanceof PyDateTime) return "datetime";
  if (Array.isArray(v)) return "list";
  if (v instanceof Map) return "dict";
  return typeof v;
}

/** Python `==` for loaded YAML values. 1 == 1.0 == True, as in Python. */
export function pyEq(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (isNum(a) && isNum(b)) {
    if (typeof a === "bigint" || typeof b === "bigint") {
      const big = (x: number | bigint | PyFloat | boolean): bigint | null => {
        if (typeof x === "bigint") return x;
        const n = num(x);
        return Number.isInteger(n) ? BigInt(n) : null;
      };
      const x = big(a);
      return x !== null && x === big(b);
    }
    return num(a) === num(b);
  }
  if (a instanceof PyDate && b instanceof PyDate) return a.toString() === b.toString();
  if (a instanceof PyDateTime && b instanceof PyDateTime) return a.text === b.text;
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((x, i) => pyEq(x, b[i]));
  }
  if (a instanceof Map && b instanceof Map) {
    if (a.size !== b.size) return false;
    for (const [k, v] of a) {
      if (!b.has(k) || !pyEq(v, b.get(k))) return false;
    }
    return true;
  }
  return false;
}

/** Python truthiness. */
export function pyTruthy(v: unknown): boolean {
  if (v === null || v === undefined || v === false) return false;
  if (typeof v === "number") return v !== 0;
  if (typeof v === "bigint") return v !== 0n;
  if (v instanceof PyFloat) return v.value !== 0;
  if (typeof v === "string" || Array.isArray(v)) return v.length > 0;
  if (v instanceof Map) return v.size > 0;
  return true;
}

/** `a or b`. */
export function pyOr(a: Py, b: Py): Py {
  return pyTruthy(a) ? a : b;
}

/** `d.get(key, default)` on a loaded mapping. A non-mapping raises, as `.get` on a list or str does. */
export function pyGet(d: unknown, key: string, dflt: Py | undefined = null): Py {
  if (!(d instanceof Map)) throw new PyTypeError(`'${pyTypeName(d)}' object has no attribute 'get'`);
  return d.has(key) ? (d.get(key) as Py) : (dflt as Py);
}

/** `for x in value`: a list's items. Anything else a rule file could hold here is refused, as Python's next step would raise. */
export function pyList(v: unknown): Py[] {
  if (Array.isArray(v)) return v;
  throw new PyTypeError(`expected a list, got '${pyTypeName(v)}'`);
}

/** float.__repr__: the shortest round-trip digits, in scientific form below 1e-4 or from 1e16. */
export function pyFloatRepr(x: number): string {
  if (Number.isNaN(x)) return "nan";
  if (x === Infinity) return "inf";
  if (x === -Infinity) return "-inf";
  if (x === 0) return Object.is(x, -0) ? "-0.0" : "0.0";
  const [mant, expText] = x.toExponential().split("e");
  const exp = Number(expText);
  const neg = mant.startsWith("-");
  const digits = mant.replace("-", "").replace(".", "");
  const sign = neg ? "-" : "";
  if (exp < -4 || exp >= 16) {
    const m = digits.length > 1 ? `${digits[0]}.${digits.slice(1)}` : digits;
    const e = Math.abs(exp).toString().padStart(2, "0");
    return `${sign}${m}e${exp < 0 ? "-" : "+"}${e}`;
  }
  if (exp < 0) return `${sign}0.${"0".repeat(-exp - 1)}${digits}`;
  const intPart = digits.slice(0, exp + 1).padEnd(exp + 1, "0");
  const frac = digits.slice(exp + 1) || "0";
  return `${sign}${intPart}.${frac}`;
}

/** str(value) for loaded YAML values. */
export function pyStr(v: unknown): string {
  if (typeof v === "string") return v;
  if (v === null || v === undefined) return "None";
  if (v === true) return "True";
  if (v === false) return "False";
  if (typeof v === "number" || typeof v === "bigint") return v.toString();
  if (v instanceof PyFloat) return pyFloatRepr(v.value);
  if (v instanceof PyDate) return v.toString();
  if (v instanceof PyDateTime) return v.text;
  return pyRepr(v);
}

const NON_PRINTABLE = /[\p{Cc}\p{Cf}\p{Cs}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]/u;

/** repr(value) for loaded YAML values and the tuples the tools print. */
export function pyRepr(v: unknown): string {
  if (typeof v === "string") {
    const quote = v.includes("'") && !v.includes('"') ? '"' : "'";
    let out = quote;
    for (const ch of v) {
      const cp = ch.codePointAt(0)!;
      if (ch === quote || ch === "\\") out += "\\" + ch;
      else if (ch === "\t") out += "\\t";
      else if (ch === "\n") out += "\\n";
      else if (ch === "\r") out += "\\r";
      else if (cp < 0x20 || cp === 0x7f) out += "\\x" + cp.toString(16).padStart(2, "0");
      else if (cp < 0x7f) out += ch;
      else if (ch !== " " && NON_PRINTABLE.test(ch)) {
        if (cp <= 0xff) out += "\\x" + cp.toString(16).padStart(2, "0");
        else if (cp <= 0xffff) out += "\\u" + cp.toString(16).padStart(4, "0");
        else out += "\\U" + cp.toString(16).padStart(8, "0");
      } else out += ch;
    }
    return out + quote;
  }
  if (Array.isArray(v)) return `[${v.map(pyRepr).join(", ")}]`;
  if (v instanceof PyTuple) {
    return v.items.length === 1 ? `(${pyRepr(v.items[0])},)` : `(${v.items.map(pyRepr).join(", ")})`;
  }
  if (v instanceof Map) return `{${[...v].map(([k, x]) => `${pyRepr(k)}: ${pyRepr(x)}`).join(", ")}}`;
  if (v instanceof PyDate) return `datetime.date(${v.year}, ${v.month}, ${v.day})`;
  return pyStr(v);
}

/** A tuple, for repr() only. */
export class PyTuple {
  readonly items: unknown[];
  constructor(...items: unknown[]) {
    this.items = items;
  }
}

function jsonString(s: string, ensureAscii: boolean): string {
  let out = '"';
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    const ch = s[i];
    if (ch === '"') out += '\\"';
    else if (ch === "\\") out += "\\\\";
    else if (ch === "\n") out += "\\n";
    else if (ch === "\r") out += "\\r";
    else if (ch === "\t") out += "\\t";
    else if (ch === "\b") out += "\\b";
    else if (ch === "\f") out += "\\f";
    else if (c < 0x20 || (ensureAscii && c > 0x7e)) out += "\\u" + c.toString(16).padStart(4, "0");
    else out += ch;
  }
  return out + '"';
}

function jsonKey(k: unknown): string {
  if (typeof k === "string") return k;
  if (k === null) return "null";
  if (k === true) return "true";
  if (k === false) return "false";
  if (typeof k === "number" || typeof k === "bigint") return k.toString();
  if (k instanceof PyFloat) return jsonFloat(k.value);
  throw new PyTypeError(`keys must be str, int, float, bool or None, not ${pyTypeName(k)}`);
}

function jsonFloat(x: number): string {
  if (Number.isNaN(x)) return "NaN";
  if (x === Infinity) return "Infinity";
  if (x === -Infinity) return "-Infinity";
  return pyFloatRepr(x);
}

export interface JsonOptions {
  /** json.dumps(indent=N). Without it, the separators are ", " and ": ". */
  indent?: number;
  sortKeys?: boolean;
  /** json.dumps defaults to True. */
  ensureAscii?: boolean;
}

/** json.dumps(value, ...) byte for byte, for loaded YAML values, plain objects, and the tools' own records. */
export function pyJson(value: unknown, opts: JsonOptions = {}): string {
  const ensureAscii = opts.ensureAscii ?? true;
  const indent = opts.indent;
  const itemSep = indent === undefined ? ", " : ",";
  const enc = (v: unknown, level: number): string => {
    if (v === null || v === undefined) return "null";
    if (v === true) return "true";
    if (v === false) return "false";
    if (typeof v === "string") return jsonString(v, ensureAscii);
    if (typeof v === "bigint") return v.toString();
    if (typeof v === "number") return Number.isInteger(v) ? v.toString() : jsonFloat(v);
    if (v instanceof PyFloat) return jsonFloat(v.value);
    if (v instanceof PyDate || v instanceof PyDateTime) {
      throw new PyTypeError(`Object of type ${pyTypeName(v)} is not JSON serializable`);
    }
    let entries: [unknown, unknown][] | null = null;
    let items: unknown[] | null = null;
    if (Array.isArray(v)) items = v;
    else if (v instanceof Map) entries = [...v];
    else if (typeof v === "object") entries = Object.entries(v as object);
    else throw new PyTypeError(`Object of type ${typeof v} is not JSON serializable`);
    const open = items ? "[" : "{";
    const close = items ? "]" : "}";
    const parts: string[] = [];
    if (items) {
      for (const x of items) parts.push(enc(x, level + 1));
    } else {
      let list = entries!;
      if (opts.sortKeys) {
        const keys = list.map(([k]) => k);
        const allStr = keys.every((k) => typeof k === "string");
        const allNum = keys.every((k) => isNum(k));
        if (!allStr && !allNum) throw new PyTypeError("'<' not supported between keys of different types");
        list = [...list].sort((a, b) => pyCompare(a[0], b[0]));
      }
      for (const [k, x] of list) parts.push(jsonString(jsonKey(k), ensureAscii) + ": " + enc(x, level + 1));
    }
    if (parts.length === 0) return open + close;
    if (indent === undefined) return open + parts.join(itemSep) + close;
    const inner = "\n" + " ".repeat(indent * (level + 1));
    return open + inner + parts.join(itemSep + inner) + "\n" + " ".repeat(indent * level) + close;
  };
  return enc(value, 0);
}

// Python's `\w` on str: Unicode letters and numbers (str.isalnum) and the underscore.
const W = "[\\p{L}\\p{N}_]";
/** Python's `\b` on str. */
export const PY_WORD_BOUNDARY = `(?:(?<=${W})(?!${W})|(?<!${W})(?=${W}))`;

/** re.escape for a literal inside a JS `u` regex. */
export function reEscape(s: string): string {
  return s.replace(/[\\^$.*+?()[\]{}|/]/g, "\\$&");
}

/** re.compile(r"\b(t1|t2|...)\b", re.I). */
export function wordPattern(terms: readonly string[], flags = "giu"): RegExp {
  return new RegExp(`${PY_WORD_BOUNDARY}(${terms.map(reEscape).join("|")})${PY_WORD_BOUNDARY}`, flags);
}

/** str.split(sep, 1)[0]. */
export function beforeFirst(text: string, sep: string): string {
  const i = text.indexOf(sep);
  return i < 0 ? text : text.slice(0, i);
}

/** str.splitlines(): every Unicode line boundary Python knows, and no trailing empty line. */
export function splitlines(text: string): string[] {
  const lines = text.split(/\r\n|[\n\r\v\f\x1c\x1d\x1e\x85\u2028\u2029]/);
  if (lines.length && lines[lines.length - 1] === "") lines.pop();
  return lines;
}

/** Python's `\s` on str: the characters str.isspace() accepts. JS `\s` differs (it adds U+FEFF, drops U+001C to U+001F and U+0085). */
export const PY_SPACE = "[\\t\\n\\v\\f\\r\\x1c-\\x20\\x85\\xa0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]";

/** str.split() with no argument: split on runs of whitespace. */
export function pySplitWhitespace(text: string): string[] {
  return text.split(new RegExp(`${PY_SPACE}+`, "u")).filter((x) => x !== "");
}

/** open(path).read(): UTF-8, with universal newlines (\r\n and \r become \n). */
export function readText(file: string): string {
  return fs.readFileSync(file, "utf8").replace(/\r\n?/g, "\n");
}

/**
 * glob.glob(pattern) on a pattern under `root`, as absolute paths in Python's own spelling
 * (os.path.join(root, pattern)). `recursive` is glob's recursive flag: without it `**` is `*`.
 * Like glob, names that start with a dot match only a pattern that starts with one.
 */
export function pyGlob(root: string, pattern: string, recursive = false): string[] {
  const pat = recursive ? pattern : pattern.replace(/\*\*+/g, "*");
  const base = root;
  const out: string[] = [];
  const glob = new Glob(pat);
  try {
    for (const rel of glob.scanSync({ cwd: base, onlyFiles: false, dot: false, followSymlinks: true })) {
      out.push(pyJoin(root, rel));
    }
  } catch (e) {
    // glob.glob returns nothing for a root that does not exist.
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw e;
  }
  return out;
}

/** os.path.join(a, b) for a relative b. */
export function pyJoin(a: string, ...rest: string[]): string {
  let out = a;
  for (const b of rest) {
    if (b.startsWith("/")) out = b;
    else if (out === "" || out.endsWith("/")) out += b;
    else out += "/" + b;
  }
  return out;
}

/** os.path.relpath(p, start). */
export function relpath(p: string, start: string): string {
  return path.relative(path.resolve(start), path.resolve(p)) || ".";
}

/** sorted(paths) for pathlib paths: part by part, not character by character. */
export function sortPathParts(paths: string[]): string[] {
  return [...paths].sort((a, b) => pyCompare(a.split("/"), b.split("/")));
}

/** fnmatch.fnmatch on POSIX: `*` and `?` also match `/`. */
export function fnmatch(name: string, pattern: string): boolean {
  let re = "";
  for (let i = 0; i < pattern.length; i++) {
    const c = pattern[i];
    if (c === "*") {
      re += ".*";
      while (pattern[i + 1] === "*") i++;
    } else if (c === "?") re += ".";
    else if (c === "[") {
      const j = pattern.indexOf("]", i + 2);
      if (j < 0) re += "\\[";
      else {
        let cls = pattern.slice(i + 1, j).replace(/\\/g, "\\\\");
        if (cls.startsWith("!")) cls = "^" + cls.slice(1);
        else if (cls.startsWith("^")) cls = "\\" + cls;
        re += `[${cls}]`;
        i = j;
      }
    } else re += reEscape(c);
  }
  return new RegExp(`^(?:${re})$`, "su").test(name);
}
