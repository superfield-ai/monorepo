#!/usr/bin/env python3
"""Refuse a compile-time test path in Rust code.

`env!` of CARGO_MANIFEST_DIR, CARGO_BIN_EXE_* or CARGO_TARGET_TMPDIR writes the
worktree path into the program, so two worktrees cannot share it. Test code
reads the variable when it runs. Shipped programs keep `env!`, because Cargo
sets none of these when a person runs them: they are listed in SHIPPED.
"""

import pathlib
import re
import sys
import tempfile

SHIPPED = {
    "crates/cdp-runner/src/pixel_diff.rs",
    "crates/sharp/src/tsserver_bridge_client.rs",
    "studio/chord-server-rs/src/bin/chord-server.rs",
    "studio/chord-server-rs/src/bin/vamp-publish.rs",
    "wham/crates/wham-cdp/src/bundle.rs",
    "wham/crates/wham-cdp/src/demo.rs",
}
USE = re.compile(
    r'\b(?:option_)?env!\s*\(\s*"(?:CARGO_MANIFEST_DIR|CARGO_BIN_EXE_[\w-]+|CARGO_TARGET_TMPDIR)"'
)
# An include macro needs its path at compile time, and writes only the file's text.
INCLUDED = re.compile(r"\binclude(?:_str|_bytes)?!\s*\(\s*(?:concat!\s*\(\s*)?$")
COMMENT = re.compile(r"(?m)^\s*//.*$")


def check(root):
    errors, seen = [], set()
    for path in sorted(root.rglob("*.rs")):
        name = path.relative_to(root).as_posix()
        if path.name == "build.rs" or {"target", "node_modules"} & set(path.relative_to(root).parts):
            continue
        text = COMMENT.sub("", path.read_text(errors="replace"))
        for match in USE.finditer(text):
            if INCLUDED.search(text[: match.start()]):
                continue
            if name in SHIPPED:
                seen.add(name)
                continue
            line = text.count("\n", 0, match.start()) + 1
            errors.append(f"{name}:{line}: read this path with std::env::var at run time, not env!")
    errors += [f"{name}: listed in SHIPPED and has no use" for name in sorted(SHIPPED - seen)
               if (root / name).exists()]
    return errors


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        (root / "a/tests").mkdir(parents=True)
        test = root / "a/tests/t.rs"
        test.write_text(
            '// env!("CARGO_MANIFEST_DIR") in a comment\n'
            'const A: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/x"));\n'
            'fn f() { std::env::var("CARGO_MANIFEST_DIR"); }\n'
        )
        assert check(root) == [], check(root)
        for bad in ('env!("CARGO_MANIFEST_DIR")', 'env!("CARGO_BIN_EXE_sf")',
                    'option_env!("CARGO_TARGET_TMPDIR")'):
            test.write_text(f"fn f() {{ let _ = {bad}; }}\n")
            assert len(check(root)) == 1, f"defeat run: {bad} passed"
    print("check-test-path-env selftest: ok")


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        selftest()
        sys.exit(0)
    found = check(pathlib.Path(__file__).resolve().parent.parent)
    print("\n".join(found) or "check-test-path-env: ok")
    sys.exit(1 if found else 0)
