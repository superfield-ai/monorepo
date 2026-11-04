// YAML as PyYAML's safe_load read it, so the bun tools see the same values the retired Python tools saw.
//
// The parser is the `yaml` package (docs/decisions.md, "YAML parser"). PyYAML reads YAML 1.1, so this module
// gives it PyYAML's SafeLoader implicit resolvers, copied from PyYAML 6.0 (resolver.py and constructor.py):
// `yes`, `on` and `off` are booleans, `0777` is octal, `1e3` stays a string, an unquoted date is a date.
// A float keeps its type (PyFloat), so `1.0` prints as 1.0 and an integer hash stays an integer.
// A mapping is a Map, so an integer key stays an integer, as in a Python dict.
//
// Not reproduced: the !!binary, !!set, !!omap, !!pairs and !!python tags (a file that uses one is refused),
// and PyYAML's error messages. A file that fails to parse fails here too, with this parser's message.
import { isAlias, isMap, isScalar, isSeq, parseDocument, type Document, type Node, type Scalar } from "yaml";

/** A Python float. A bare JS number from YAML is a Python int. */
export class PyFloat {
  constructor(readonly value: number) {}
  valueOf(): number {
    return this.value;
  }
}

/** A datetime.date. str() is YYYY-MM-DD. */
export class PyDate {
  constructor(
    readonly year: number,
    readonly month: number,
    readonly day: number,
  ) {}
  toString(): string {
    return `${String(this.year).padStart(4, "0")}-${String(this.month).padStart(2, "0")}-${String(this.day).padStart(2, "0")}`;
  }
}

/** A datetime.datetime, kept as its source text. The tools never print or export one. */
export class PyDateTime {
  constructor(readonly text: string) {}
}

export type Py = null | boolean | number | bigint | string | PyFloat | PyDate | PyDateTime | Py[] | Map<unknown, Py>;

type OnError = (message: string) => void;

const BOOL = /^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$/;
const FLOAT =
  /^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$/;
const INT =
  /^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$/;
const NULL = /^(?:~|null|Null|NULL|)$/;
const TIMESTAMP =
  /^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$/;
const TIMESTAMP_PARTS =
  /^([0-9][0-9][0-9][0-9])-([0-9][0-9]?)-([0-9][0-9]?)(?:(?:[Tt]|[ \t]+)([0-9][0-9]?):([0-9][0-9]):([0-9][0-9])(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9][0-9]?)(?::([0-9][0-9]))?))?)?$/;

/** construct_yaml_int. Large values become bigint so no digit is lost. */
function constructInt(text: string, onError: OnError): number | bigint {
  let value = text.replace(/_/g, "");
  let sign = 1n;
  if (value[0] === "-") sign = -1n;
  if ("+-".includes(value[0] ?? "")) value = value.slice(1);
  let big: bigint;
  try {
    if (value === "0") big = 0n;
    else if (value.startsWith("0b")) big = BigInt("0b" + value.slice(2));
    else if (value.startsWith("0x")) big = BigInt("0x" + value.slice(2));
    else if (value[0] === "0") big = BigInt("0o" + value.slice(1));
    else if (value.includes(":")) {
      const digits = value.split(":").map((d) => BigInt(d)).reverse();
      let base = 1n;
      big = 0n;
      for (const d of digits) {
        big += d * base;
        base *= 60n;
      }
    } else if (/^[0-9]+$/.test(value)) big = BigInt(value);
    else throw new Error();
  } catch {
    onError(`invalid literal for int(): '${text}'`);
    return 0;
  }
  const out = sign * big;
  return out >= BigInt(Number.MIN_SAFE_INTEGER) && out <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(out) : out;
}

/** construct_yaml_float. */
function constructFloat(text: string, onError: OnError): PyFloat {
  let value = text.replace(/_/g, "").toLowerCase();
  let sign = 1;
  if (value[0] === "-") sign = -1;
  if ("+-".includes(value[0] ?? "")) value = value.slice(1);
  if (value === ".inf") return new PyFloat(sign * Infinity);
  if (value === ".nan") return new PyFloat(NaN);
  if (value.includes(":")) {
    const digits = value.split(":").map(Number).reverse();
    let base = 1;
    let out = 0;
    for (const d of digits) {
      out += d * base;
      base *= 60;
    }
    return new PyFloat(sign * out);
  }
  // Python's float() accepts what the resolver let through, such as "1." and ".5".
  if (!/^(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:e[-+]?[0-9]+)?$/.test(value)) {
    onError(`could not convert string to float: '${text}'`);
    return new PyFloat(NaN);
  }
  return new PyFloat(sign * Number(value));
}

function daysIn(year: number, month: number): number {
  return new Date(Date.UTC(year, month, 0)).getUTCDate();
}

/** construct_yaml_timestamp: a date for YYYY-MM-DD, otherwise a datetime. */
function constructTimestamp(text: string, onError: OnError): PyDate | PyDateTime {
  const m = TIMESTAMP_PARTS.exec(text);
  if (!m) {
    onError(`invalid timestamp '${text}'`);
    return new PyDateTime(text);
  }
  const [year, month, day] = [Number(m[1]), Number(m[2]), Number(m[3])];
  if (month < 1 || month > 12 || day < 1 || day > daysIn(year, month) || year < 1) {
    onError(`day is out of range for month: '${text}'`);
    return new PyDateTime(text);
  }
  if (m[4] === undefined) return new PyDate(year, month, day);
  return new PyDateTime(text);
}

const tag = (name: string) => `tag:yaml.org,2002:${name}`;

// Implicit resolvers (default: true) apply to plain scalars. Every tag also resolves an explicit `!!name`.
const TAGS = [
  {
    tag: tag("bool"),
    default: true,
    test: BOOL,
    resolve: (s: string, onError: OnError) => {
      const v = s.toLowerCase();
      if (["yes", "true", "on"].includes(v)) return true;
      if (["no", "false", "off"].includes(v)) return false;
      onError(`invalid boolean '${s}'`);
      return false;
    },
  },
  { tag: tag("float"), default: true, test: FLOAT, resolve: constructFloat },
  { tag: tag("int"), default: true, test: INT, resolve: constructInt },
  { tag: tag("null"), default: true, test: NULL, resolve: () => null },
  { tag: tag("timestamp"), default: true, test: TIMESTAMP, resolve: constructTimestamp },
  {
    // PyYAML resolves a plain `=` to the value tag and SafeLoader has no constructor for it.
    tag: tag("value"),
    default: true,
    test: /^=$/,
    resolve: (_s: string, onError: OnError) => {
      onError("could not determine a constructor for the tag 'tag:yaml.org,2002:value'");
      return null;
    },
  },
];

export class YamlError extends Error {
  override name = "YAMLError";
}

// One parse per distinct text per process. validate_rules.ts reads every rule file four times (its own load,
// retired_terms.ts's safeLoad and ruleFieldMarks, rule_paths.ts), and `bun test` runs those checks on the same
// catalog in one process many times over. Parsing is most of their CPU, so under a loaded host the repeats
// pushed tests past bun's 5 s timeout (blueprint-evaluate-baselines-timeout-under-load). The parsed Document is
// never handed out: safeLoad copies it with toJS and ruleFieldMarks only reads it, so a cached one is never
// changed. A text that fails to parse throws before it is stored. The cache holds at most PARSE_CACHE_BYTES of
// text (the whole catalog is about 2 MB), dropping the oldest entries first.
const PARSE_CACHE_BYTES = 16 * 1024 * 1024;
const parsed = new Map<string, Document.Parsed>();
let parsedBytes = 0;

function parse(text: string): Document.Parsed {
  const hit = parsed.get(text);
  if (hit) return hit;
  const doc = parseUncached(text);
  if (text.length <= PARSE_CACHE_BYTES) {
    parsed.set(text, doc);
    parsedBytes += text.length;
    for (const [old] of parsed) {
      if (parsedBytes <= PARSE_CACHE_BYTES) break;
      parsed.delete(old);
      parsedBytes -= old.length;
    }
  }
  return doc;
}

function parseUncached(text: string): Document.Parsed {
  const doc = parseDocument(text, {
    schema: "failsafe",
    customTags: TAGS as never,
    version: "1.1",
    merge: true,
    uniqueKeys: false,
    keepSourceTokens: true,
    prettyErrors: true,
  });
  // PyYAML refuses what this parser only warns about, such as a tag it cannot construct.
  const problems = [...doc.errors, ...doc.warnings];
  if (problems.length) throw new YamlError(problems.map((e) => e.message).join("\n"));
  return doc;
}

/** yaml.safe_load(text). */
export function safeLoad(text: string): Py {
  return parse(text).toJS({ mapAsMap: true, maxAliasCount: -1 }) as Py;
}

/** Where a node starts and ends, as PyYAML's start_mark.line and end_mark.line (0-based). */
export interface Marks {
  startLine: number;
  endLine: number;
}

/** PyYAML's line breaks: \n, \x85, \u2028, \u2029, and a \r not followed by \n. Offsets just after each break. */
function lineStarts(text: string): number[] {
  const out: number[] = [];
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "\n" || c === "\x85" || c === "\u2028" || c === "\u2029" || (c === "\r" && text[i + 1] !== "\n")) out.push(i + 1);
  }
  return out;
}

/** The 0-based line of an offset: how many breaks come before it. */
function lineAt(starts: number[], offset: number): number {
  let lo = 0;
  let hi = starts.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (starts[mid] <= offset) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

function marks(text: string, starts: number[], node: Node): Marks {
  const [start, valueEnd] = node.range!;
  const startLine = lineAt(starts, start);
  // The last character of the value: PyYAML's end mark sits just after it.
  let last = valueEnd - 1;
  while (last > start && /\s/.test(text[last])) last--;
  let endLine = lineAt(starts, last);
  const type = isScalar(node) ? (node as Scalar).type : undefined;
  if (type === "BLOCK_FOLDED" || type === "BLOCK_LITERAL") {
    // PyYAML's block scalar ends after the blank lines that follow it: at the start of the next line that
    // holds a character, or at the end of the text.
    let i = text.indexOf("\n", last);
    endLine = i < 0 ? endLine : starts.length;
    while (i >= 0) {
      const next = text.indexOf("\n", i + 1);
      const lineText = text.slice(i + 1, next < 0 ? text.length : next);
      if (/[^ \t]/.test(lineText)) {
        endLine = lineAt(starts, i + 1);
        break;
      }
      i = next;
    }
  }
  return { startLine, endLine };
}

/**
 * The nodes of each rule's fields, in rule order, as retired_terms.py's _field_nodes built them from yaml.compose:
 * one entry per item of every top-level `rules` sequence, keyed by the field's key as written.
 */
export function ruleFieldMarks(text: string): Map<string, Marks>[] {
  const doc = parse(text);
  const out: Map<string, Marks>[] = [];
  const starts = lineStarts(text);
  const root = doc.contents;
  if (!isMap(root)) return out;
  const resolve = (n: unknown): unknown => (isAlias(n) ? n.resolve(doc) : n);
  for (const pair of root.items) {
    const key = resolve(pair.key);
    const value = resolve(pair.value);
    if (!isScalar(key) || key.source !== "rules" || !isSeq(value)) continue;
    for (const raw of value.items) {
      const item = resolve(raw);
      const fields = new Map<string, Marks>();
      if (isMap(item)) {
        for (const p of item.items) {
          const k = resolve(p.key);
          const v = resolve(p.value) as Node | null;
          if (isScalar(k) && v && v.range) fields.set(String(k.source ?? k.value), marks(text, starts, v));
        }
      }
      out.push(fields);
    }
  }
  return out;
}

