// Tests for the Python semantics the tools rely on (tooling/py.ts, tooling/pyyaml.ts). The expected values are
// what Python 3 and PyYAML 6.0 give for the same input.
import { describe, expect, test } from "bun:test";
import { pyFloatRepr, pyJson, pyRepr, PyTuple, sortPathParts, compareStr, wordPattern } from "../tooling/py.ts";
import { PyDate, PyFloat, ruleFieldMarks, safeLoad } from "../tooling/pyyaml.ts";

describe("float repr", () => {
  const cases: [number, string][] = [
    [1, "1.0"], [1.5, "1.5"], [-0.5, "-0.5"], [0.1, "0.1"], [1e-5, "1e-05"], [0.0001, "0.0001"],
    [1e16, "1e+16"], [123456789012345.6, "123456789012345.6"], [1.5e300, "1.5e+300"], [-0, "-0.0"], [Infinity, "inf"],
  ];
  for (const [x, s] of cases) test(s, () => expect(pyFloatRepr(x)).toBe(s));
});

describe("PyYAML's YAML 1.1 types", () => {
  test("scalars resolve as SafeLoader resolves them", () => {
    const d = safeLoad("a: yes\nb: off\nc: y\nd: 1e3\ne: 1.0\nf: 0777\ng: 1:30\nh: 0x1F\ni: ~\nj: 2026-03-13\nk: '2026-03-13'\nl: 999268783193\nm: .inf\nn: 12345678901234567890\n") as Map<string, unknown>;
    expect(d.get("a")).toBe(true);
    expect(d.get("b")).toBe(false);
    expect(d.get("c")).toBe("y");
    expect(d.get("d")).toBe("1e3");
    expect(d.get("e")).toEqual(new PyFloat(1));
    expect(d.get("f")).toBe(511);
    expect(d.get("g")).toBe(90);
    expect(d.get("h")).toBe(31);
    expect(d.get("i")).toBeNull();
    expect(d.get("j")).toEqual(new PyDate(2026, 3, 13));
    expect(d.get("k")).toBe("2026-03-13");
    expect(d.get("l")).toBe(999268783193);
    expect(d.get("m")).toEqual(new PyFloat(Infinity));
    expect(d.get("n")).toBe(12345678901234567890n);
  });

  test("an integer key stays an integer and merge keys merge", () => {
    const d = safeLoad("b: &b {x: 1}\n123: int\n'123': str\nm:\n  <<: *b\n  y: 2\n") as Map<unknown, unknown>;
    expect(d.get(123)).toBe("int");
    expect(d.get("123")).toBe("str");
    expect(d.get("m")).toEqual(new Map<string, unknown>([["x", 1], ["y", 2]]));
  });

  test("a tag SafeLoader cannot construct, a bad date and a plain = are refused", () => {
    expect(() => safeLoad("a: !!python/name:os.system x\n")).toThrow();
    expect(() => safeLoad("a: 2026-02-30\n")).toThrow();
    expect(() => safeLoad("a: =\n")).toThrow();
  });

  test("field marks follow PyYAML: a block scalar ends at the next line that holds a character", () => {
    const text = "rules:\n- name: x\n  description: |\n    one\n    two\n\n  problem: plain\n    more\n";
    const [fields] = ruleFieldMarks(text);
    expect(fields.get("description")).toEqual({ startLine: 2, endLine: 6 });
    expect(fields.get("problem")).toEqual({ startLine: 6, endLine: 7 });
  });
});

describe("json.dumps", () => {
  test("separators, key order, escapes and ensure_ascii", () => {
    const v = new Map<unknown, unknown>([["b", [1, new PyFloat(2), "é\n\u0001"]], ["a", {}]]);
    expect(pyJson(v, { sortKeys: true, ensureAscii: false })).toBe('{"a": {}, "b": [1, 2.0, "é\\n\\u0001"]}');
    expect(pyJson(v, { sortKeys: true })).toBe('{"a": {}, "b": [1, 2.0, "\\u00e9\\n\\u0001"]}');
    expect(pyJson({ a: [1, []] }, { indent: 2 })).toBe('{\n  "a": [\n    1,\n    []\n  ]\n}');
    expect(pyJson("😀")).toBe('"\\ud83d\\ude00"');
  });

  test("a date is refused, as json.dumps raises TypeError", () => {
    expect(() => pyJson(new PyDate(2026, 3, 13))).toThrow("not JSON serializable");
  });
});

describe("other Python behaviour", () => {
  test("repr of strings and tuples", () => {
    expect(pyRepr([new PyTuple("/a/b.yaml", "X-1"), new PyTuple("it's", 5)])).toBe(`[('/a/b.yaml', 'X-1'), ("it's", 5)]`);
  });

  test("code point order and pathlib order", () => {
    expect(compareStr("￿", "\u{10000}")).toBeLessThan(0);
    expect(sortPathParts(["/r/rs-x/a.yaml", "/r/rs/a.yaml"])).toEqual(["/r/rs/a.yaml", "/r/rs-x/a.yaml"]);
  });

  test("the word boundary is Python's Unicode one", () => {
    expect("Axum".match(wordPattern(["axum"]))).toBeTruthy();
    expect("éAxum".match(wordPattern(["axum"]))).toBeNull();
    expect("Axum_x".match(wordPattern(["axum"]))).toBeNull();
    expect("(Axum)".match(wordPattern(["axum"]))).toBeTruthy();
  });
});
