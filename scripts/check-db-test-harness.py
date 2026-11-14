#!/usr/bin/env python3
"""Fail when a test in nexum gets its database outside melt testpg, or skips.

nexum's database tests get Postgres from melt testpg through nexum::testdb, and no
test skips (docs/architecture.md, "How a test gets a database"). This gate reads their test code
and refuses what the old harness did:

- `DATABASE_URL`, or any other `..._URL` read from the environment: a test that takes its
  database from outside the harness, and skips when it is unset.
- `#[ignore]`: a test that `cargo test` never runs.
- a raw `docker` command (`Command::new("docker")`, `docker run`, `docker port`).
- a host 127.0.0.1 port published for a container (`-p 127.0.0.1::5432`, `127.0.0.1::`).

Test code is every file under `crates/<crate>/tests/`, and every line of a file under
`crates/<crate>/src/` from its first `#[cfg(test)]` on.

Usage: check-db-test-harness.py [--root DIR] [--selftest]
"""
import os
import re
import sys
import tempfile

# No gate mode runs this script (owner decision, 14 November 2026: nexum is outside every gate). Run it by hand with
# `python3 scripts/check-db-test-harness.py` and `--selftest` when nexum's tests change.
CRATES = ("crates/nexum",)

RULES = [
    ("reads DATABASE_URL", re.compile(r"DATABASE_URL")),
    ("reads the database URL through DbConfig::from_env", re.compile(r"DbConfig::from_env\b")),
    ("reads a database URL from the environment", re.compile(r'env::var(?:_os)?\("[A-Z_]*URL"\)')),
    ("is #[ignore]d", re.compile(r"#\[ignore\b")),
    ("runs the docker CLI", re.compile(r'Command::new\("docker"\)|\bdocker (?:run|port|exec)\b')),
    ("publishes a host 127.0.0.1 port", re.compile(r'127\.0\.0\.1::|"-p",?\s*"127\.0\.0\.1|-p 127\.0\.0\.1')),
]


def test_lines(path, in_src):
    """Yield (line number, text) of the test code in one Rust file."""
    with open(path, encoding="utf-8") as fh:
        lines = fh.read().split("\n")
    started = not in_src
    for n, line in enumerate(lines, 1):
        if not started and line.strip().startswith("#[cfg(test)]"):
            started = True
        if started:
            yield n, line


def rust_files(base):
    for d, dirs, files in os.walk(base):
        dirs[:] = sorted(x for x in dirs if x != "target")
        for f in sorted(files):
            if f.endswith(".rs"):
                yield os.path.join(d, f)


def violations(root):
    found = []
    for crate in CRATES:
        for sub, in_src in (("tests", False), ("src", True)):
            base = os.path.join(root, crate, sub)
            if not os.path.isdir(base):
                continue
            for path in rust_files(base):
                rel = os.path.relpath(path, root)
                for n, line in test_lines(path, in_src):
                    for what, rule in RULES:
                        if rule.search(line):
                            found.append(f"{rel}:{n}: a test {what}: {line.strip()}")
    return found


def check(root):
    for crate in CRATES:
        if not os.path.isdir(os.path.join(root, crate)):
            print(f"check-db-test-harness: {crate} is missing under {root}", file=sys.stderr)
            return 1
    found = violations(root)
    if found:
        print(
            "nexum's tests must get Postgres from melt testpg (nexum::testdb) and never "
            "skip (docs/architecture.md, \"How a test gets a database\"):",
            file=sys.stderr,
        )
        for v in found:
            print(f"  {v}", file=sys.stderr)
        return 1
    print("check-db-test-harness: nexum tests use melt testpg and skip nothing")
    return 0


CLEAN_SRC = """pub fn add(a: u8, b: u8) -> u8 { a + b }

// DATABASE_URL in production code above the tests is not test code.
pub fn url() -> Option<String> { std::env::var("DATABASE_URL").ok() }

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn uses_the_harness() {
        let db = nexum::testdb::seeded();
        let _pool = db.pool().await;
    }
}
"""

CLEAN_TEST = """use nexum::testdb;

#[tokio::test]
async fn seeded() {
    let db = testdb::seeded();
    let _pool = db.pool().await;
}
"""

DEFEATS = [
    ("database-url", "tests/it.rs", '    let url = std::env::var("DATABASE_URL").ok();\n'),
    ("env-url", "tests/it.rs", '    let url = std::env::var("PRIMARY_URL").ok();\n'),
    ("ignore", "src/lib.rs", '    #[ignore = "needs a database"]\n'),
    ("docker-command", "tests/it.rs", '    let _ = std::process::Command::new("docker");\n'),
    ("docker-run", "tests/it.rs", "    // docker run -d pgvector\n"),
    ("host-port", "tests/it.rs", '    let args = ["-p", "127.0.0.1::5432"];\n'),
]


def plant(root, crate, rel, line):
    path = os.path.join(root, crate, rel)
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    # Inside the last test body, so it is test code in src/ as well.
    cut = text.rstrip().rfind("}")
    if rel.startswith("src/"):
        cut = text.rstrip()[:cut].rstrip().rfind("}")
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(text[:cut] + line + text[cut:])


def selftest():
    failures = 0

    def tree(tmp):
        for crate in CRATES:
            os.makedirs(os.path.join(tmp, crate, "src"))
            os.makedirs(os.path.join(tmp, crate, "tests"))
            with open(os.path.join(tmp, crate, "src", "lib.rs"), "w") as fh:
                fh.write(CLEAN_SRC)
            with open(os.path.join(tmp, crate, "tests", "it.rs"), "w") as fh:
                fh.write(CLEAN_TEST)

    with tempfile.TemporaryDirectory() as tmp:
        tree(tmp)
        if violations(tmp):
            print(f"selftest FAIL: the clean tree is refused: {violations(tmp)}", file=sys.stderr)
            failures += 1
    for crate in CRATES:
        for name, rel, line in DEFEATS:
            with tempfile.TemporaryDirectory() as tmp:
                tree(tmp)
                plant(tmp, crate, rel, line)
                if not violations(tmp):
                    print(f"selftest FAIL: {crate} {name} was not caught", file=sys.stderr)
                    failures += 1
    if failures:
        return 1
    print(f"check-db-test-harness selftest: the clean tree passes, {len(DEFEATS) * len(CRATES)} defeats caught")
    return 0


def main(argv):
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    args = list(argv)
    if "--selftest" in args:
        return selftest()
    if "--root" in args:
        root = args[args.index("--root") + 1]
    return check(root)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
