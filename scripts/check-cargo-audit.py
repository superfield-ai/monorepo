#!/usr/bin/env python3
"""The dependency audit gate: cargo audit on each audited lockfile, offline, against a pinned database.

The docker CI lane has no egress, so this never downloads. ci/Dockerfile installs cargo-audit at
the version ci/cargo-audit.version pins, and checks out the RustSec advisory database at the
revision ci/advisory-db.rev pins. This script refuses, by name:

  - a missing cargo-audit, or one that is not the pinned version
  - a missing advisory database, or one that is not at the pinned revision
  - a pinned revision whose commit is more than MAX_DB_AGE_DAYS old (a stale database)
  - an ignore entry in ci/cargo-audit-ignore.toml with no reason, no crate, or no review date
  - an ignore entry past its review date, or with a review date more than MAX_REVIEW_DAYS away
  - an ignore entry that matches no finding, or names the wrong crate
  - an ignore entry with `versions` when the advisory is found at a version the entry does not list,
    or when a listed version has no finding (cargo audit ignores by id only, so an entry without
    `versions` would also hide the advisory on every other version of the crate)
  - any advisory, or any unmaintained or unsound warning, that no entry ignores
  - a crate below its floor in ci/advisory-floors.toml, which covers the advisories the pinned database cannot see
  - a floor entry with no crate, no patched version, or no advisory, and a missing floor file
  - a floor for a crate that no audited lockfile holds, so a misspelled name cannot pass
  - a committed Cargo.lock (`git ls-files`) that is in neither LOCKS nor EXEMPT

It audits the lockfiles in LOCKS with one ignore list, and reports every lockfile's failures in one run.
It reads only those lockfiles and needs no compile. cargo audit runs with --no-fetch and --no-yanked:
the yanked check needs the live crates.io index, which the lane cannot reach.

The database is found at $CARGO_AUDIT_DB, else /opt/rustsec-advisory-db (the CI image), else
$XDG_CACHE_HOME/superfield/rustsec-advisory-db (default ~/.cache). On a developer host:

  cargo install cargo-audit --version "$(cat ci/cargo-audit.version)" --locked
  db=~/.cache/superfield/rustsec-advisory-db; git init -q "$db"
  git -C "$db" fetch -q --depth 1 https://github.com/rustsec/advisory-db.git "$(cat ci/advisory-db.rev)"
  git -C "$db" checkout -q FETCH_HEAD

Usage: check-cargo-audit.py [--selftest]
"""
import contextlib
import datetime
import io
import json
import os
import subprocess
import sys
import tempfile
import tomllib

VERSION_FILE = "ci/cargo-audit.version"
REV_FILE = "ci/advisory-db.rev"
IGNORE_FILE = "ci/cargo-audit-ignore.toml"
FLOORS_FILE = "ci/advisory-floors.toml"
# Every committed Cargo.lock is in LOCKS or in EXEMPT. LOCKS holds the root lock and the lock of each crate that is its
# own workspace, so cargo resolves it apart from the root lock.
LOCKS = (
    "Cargo.lock",
    "anomaly/tools/gen-otlp-proto/Cargo.lock",
    "melt/crates/melt-etl/no-store-probe/Cargo.lock",
    "melt/crates/melt-ui/wasm-probe/Cargo.lock",
)
# A lockfile the gate does not audit, with the reason. Only a test fixture whose crates never build into a shipped
# binary belongs here.
FOOTPRINT = ("a test fixture of the build-cost measurement (ctl/scripts/rust-footprint.sh, ctl/tests/"
             "rust_footprint_budget.rs). Its crates never build into a shipped binary")
EXEMPT = {
    "ctl/fixtures/rust-footprint/cli/Cargo.lock": FOOTPRINT,
    "ctl/fixtures/rust-footprint/hello/Cargo.lock": FOOTPRINT,
    "ctl/fixtures/rust-footprint/service/Cargo.lock": FOOTPRINT,
    "ctl/fixtures/rust-footprint/workspace/Cargo.lock": FOOTPRINT,
}
IMAGE_DB = "/opt/rustsec-advisory-db"
MAX_DB_AGE_DAYS = 30
MAX_REVIEW_DAYS = 180
FIELDS = ("id", "crate", "reason", "review_by")
OPTIONAL_FIELDS = ("versions",)


class GateError(Exception):
    pass


def read_pin(path):
    with open(path, encoding="utf-8") as fh:
        value = fh.read().strip()
    if not value:
        raise GateError(f"{path} is empty")
    return value


def database_path(env):
    if env.get("CARGO_AUDIT_DB"):
        return env["CARGO_AUDIT_DB"]
    if os.path.isdir(IMAGE_DB):
        return IMAGE_DB
    cache = env.get("XDG_CACHE_HOME") or os.path.join(os.path.expanduser("~"), ".cache")
    return os.path.join(cache, "superfield", "rustsec-advisory-db")


def git(db, *args):
    out = subprocess.run(["git", "-C", db, *args], capture_output=True, text=True)
    if out.returncode != 0:
        raise GateError(f"the advisory database at {db} is not a git checkout: {out.stderr.strip()}")
    return out.stdout.strip()


def check_lock_coverage():
    """Refuse a committed Cargo.lock that is neither audited nor exempt."""
    out = subprocess.run(["git", "ls-files", "-z"], capture_output=True, text=True)
    if out.returncode != 0:
        raise GateError(f"git ls-files failed, so the committed lockfiles are unknown: {out.stderr.strip()}")
    committed = [path for path in out.stdout.split("\0") if os.path.basename(path) == "Cargo.lock"]
    if "Cargo.lock" not in committed:
        raise GateError("git ls-files does not list the root Cargo.lock, so the committed lockfiles are unknown")
    stray = sorted(set(committed) - set(LOCKS) - set(EXEMPT))
    if stray:
        raise GateError(
            f"committed but not audited: {', '.join(stray)}. Add each to LOCKS in scripts/check-cargo-audit.py, or to "
            f"EXEMPT there with the reason its crates never build into a shipped binary."
        )


def check_database(db, want_rev, today):
    """Return the database's commit date. Refuse a missing, unpinned, or stale database."""
    if not os.path.isdir(os.path.join(db, "crates")):
        raise GateError(
            f"the advisory database is missing: no {db}/crates. Check out the revision in {REV_FILE} "
            f"there, or set CARGO_AUDIT_DB (see scripts/check-cargo-audit.py). The gate never downloads it."
        )
    have = git(db, "rev-parse", "HEAD")
    if have != want_rev:
        raise GateError(f"the advisory database at {db} is at {have}, but {REV_FILE} pins {want_rev}")
    stamp = git(db, "log", "-1", "--format=%cI", "HEAD")
    committed = datetime.datetime.fromisoformat(stamp).date()
    age = (today - committed).days
    if age > MAX_DB_AGE_DAYS:
        raise GateError(
            f"the advisory database is stale: {REV_FILE} pins a commit of {committed}, {age} days old, "
            f"and the gate allows {MAX_DB_AGE_DAYS}. Move {REV_FILE} to a current advisory-db commit."
        )
    return committed


def load_ignores(text, today):
    """Parse the ignore list. Return {id: (crate, versions or None)}. Refuse an incomplete, expired, or far entry."""
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as err:
        raise GateError(f"{IGNORE_FILE} is not valid TOML: {err}")
    unknown = set(data) - {"ignore"}
    if unknown:
        raise GateError(f"{IGNORE_FILE} has unknown keys: {sorted(unknown)}")
    entries = {}
    for n, entry in enumerate(data.get("ignore", []), 1):
        where = f"{IGNORE_FILE} entry {n}"
        for field in FIELDS:
            if not isinstance(entry.get(field), str) or not entry[field].strip():
                raise GateError(f"{where} has no {field}")
        extra = set(entry) - set(FIELDS) - set(OPTIONAL_FIELDS)
        if extra:
            raise GateError(f"{where} has unknown fields: {sorted(extra)}")
        ident = entry["id"]
        where = f"{IGNORE_FILE} entry {ident}"
        versions = entry.get("versions")
        if versions is not None:
            if (not isinstance(versions, list) or not versions
                    or not all(isinstance(v, str) and v.strip() for v in versions)):
                raise GateError(f"{where} has versions that is not a non-empty list of version strings")
            versions = frozenset(versions)
        if ident in entries:
            raise GateError(f"{where} appears twice")
        try:
            review = datetime.date.fromisoformat(entry["review_by"])
        except ValueError:
            raise GateError(f"{where} has review_by {entry['review_by']!r}, which is not a YYYY-MM-DD date")
        if review < today:
            raise GateError(
                f"{where} expired: its review date {review} has passed. Fix the dependency and delete "
                f"the entry, or review it and write a new reason and date."
            )
        if (review - today).days > MAX_REVIEW_DAYS:
            raise GateError(f"{where} has review date {review}, more than {MAX_REVIEW_DAYS} days away")
        entries[ident] = (entry["crate"], versions)
    return entries


def findings(report):
    """Return {advisory id: (crate, {versions})} for every vulnerability and warning in a cargo audit JSON report."""
    found = {}

    def add(item):
        crate, versions = found.get(item["advisory"]["id"], (item["package"]["name"], set()))
        versions.add(item["package"].get("version", ""))
        found[item["advisory"]["id"]] = (crate, versions)

    for item in report.get("vulnerabilities", {}).get("list", []):
        add(item)
    for items in report.get("warnings", {}).values():
        for item in items:
            if item.get("advisory"):
                add(item)
    return found


def check_ignores_match(ignores, found):
    for ident, (crate, versions) in sorted(ignores.items()):
        if ident not in found:
            raise GateError(
                f"{IGNORE_FILE} entry {ident} matches no finding in {', '.join(LOCKS)}. The advisory is fixed or "
                f"withdrawn, so delete the entry."
            )
        have_crate, have_versions = found[ident]
        if have_crate != crate:
            raise GateError(f"{IGNORE_FILE} entry {ident} names crate {crate}, but the finding is in {have_crate}")
        if versions is None:
            continue
        uncovered = sorted(have_versions - versions)
        if uncovered:
            raise GateError(
                f"{ident} is found in {crate} {', '.join(uncovered)}, which {IGNORE_FILE} entry {ident} does "
                f"not list (it covers {', '.join(sorted(versions))}). Upgrade {crate}, or review that version."
            )
        unused = sorted(versions - have_versions)
        if unused:
            raise GateError(
                f"{IGNORE_FILE} entry {ident} lists {crate} {', '.join(unused)}, which no audited lockfile still "
                f"holds with this finding. Delete the version from the entry."
            )


def merge_findings(reports):
    """Union the findings of several lockfiles, so one ignore entry covers each of them."""
    merged = {}
    for found in reports:
        for ident, (crate, versions) in found.items():
            merged.setdefault(ident, (crate, set()))[1].update(versions)
    return merged


def version_key(text):
    """Order crate versions. A pre-release sorts below its release, so 9.0.5-rc1 is below the floor 9.0.5."""
    core, dash, _ = text.split("+", 1)[0].partition("-")
    try:
        numbers = tuple(int(part) for part in core.split("."))
    except ValueError:
        raise GateError(f"{text!r} is not a crate version")
    if len(numbers) != 3:
        raise GateError(f"{text!r} is not a crate version")
    return numbers, 0 if dash else 1


def load_floors(text):
    """Parse the floor list into (crate, patched, advisories). Refuse an incomplete entry."""
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as err:
        raise GateError(f"{FLOORS_FILE} is not valid TOML: {err}")
    if set(data) != {"floor"}:
        raise GateError(f"{FLOORS_FILE} must hold [[floor]] entries and nothing else")
    floors = []
    for n, entry in enumerate(data["floor"], 1):
        where = f"{FLOORS_FILE} entry {n}"
        if set(entry) != {"crate", "patched", "advisories"}:
            raise GateError(f"{where} must have exactly crate, patched, and advisories")
        advisories = entry["advisories"]
        if (not isinstance(entry["crate"], str) or not entry["crate"].strip() or not isinstance(entry["patched"], str)
                or not isinstance(advisories, list) or not advisories
                or not all(isinstance(a, str) and a.strip() for a in advisories)):
            raise GateError(f"{where} needs a crate name, a patched version, and a non-empty list of advisories")
        version_key(entry["patched"])
        floors.append((entry["crate"], entry["patched"], tuple(advisories)))
    return floors


def below_floor(lock_text, floors):
    """Return one line for every package in a lockfile that is below its floor."""
    packages = tomllib.loads(lock_text).get("package", [])
    lines = []
    for crate, patched, advisories in floors:
        for package in packages:
            if package["name"] == crate and version_key(package["version"]) < version_key(patched):
                lines.append(f"{crate} {package['version']} is below {patched} ({', '.join(advisories)})")
    return lines


def check_floors_match(floors, lock_texts):
    names = {p["name"] for text in lock_texts for p in tomllib.loads(text).get("package", [])}
    for crate, _, _ in floors:
        if crate not in names:
            raise GateError(
                f"{FLOORS_FILE} names crate {crate}, which no audited lockfile holds. Correct the name, or delete the "
                f"floor of a removed crate."
            )


def check_cargo_audit(want, audit):
    try:
        out = audit(["cargo", "audit", "--version"], capture_output=True, text=True)
    except FileNotFoundError:
        raise GateError("cargo is not on PATH")
    if out.returncode != 0:
        raise GateError(f"cargo-audit is not installed. Install cargo-audit {want} ({VERSION_FILE}).")
    have = out.stdout.split()[-1] if out.stdout.split() else ""
    if have != want:
        raise GateError(f"cargo-audit on PATH is {have}, but {VERSION_FILE} pins {want}")


def audit_args(db, lock):
    return ["cargo", "audit", "--db", db, "--no-fetch", "--no-yanked", "--deny", "warnings", "--file", lock]


def run(env, today, audit=subprocess.run):
    """Run the gate in the current directory. `audit` runs the cargo commands, so the selftest can stand in for them."""
    check_lock_coverage()
    check_cargo_audit(read_pin(VERSION_FILE), audit)
    db = database_path(env)
    committed = check_database(db, read_pin(REV_FILE), today)
    with open(IGNORE_FILE, encoding="utf-8") as fh:
        ignores = load_ignores(fh.read(), today)
    with open(FLOORS_FILE, encoding="utf-8") as fh:
        floors = load_floors(fh.read())
    lock_texts = {}
    for lock in LOCKS:
        with open(lock, encoding="utf-8") as fh:
            lock_texts[lock] = fh.read()
    check_floors_match(floors, lock_texts.values())
    reports = []
    for lock in LOCKS:
        out = audit(audit_args(db, lock) + ["--json"], capture_output=True, text=True)
        try:
            reports.append(findings(json.loads(out.stdout)))
        except json.JSONDecodeError:
            raise GateError(f"cargo audit gave no JSON report for {lock} (exit {out.returncode}): {out.stderr.strip()}")
    check_ignores_match(ignores, merge_findings(reports))
    print(f"advisory database {read_pin(REV_FILE)[:12]} of {committed}, {len(ignores)} reviewed ignore entries, "
          f"{len(floors)} version floors", flush=True)
    failures = []
    for lock in LOCKS:
        failures += [f"{lock}: {line}" for line in below_floor(lock_texts[lock], floors)]
        args = audit_args(db, lock)
        for ident in sorted(ignores):
            args += ["--ignore", ident]
        if audit(args).returncode != 0:
            failures.append(
                f"{lock}: cargo audit found an advisory that no reviewed entry ignores. Upgrade the crate, or add an "
                f"entry to {IGNORE_FILE} with a reason and a review date."
            )
    if failures:
        raise GateError("\n  ".join(failures))


def selftest_run(today, floor, lock, refused):
    """Run the whole gate on a scratch repository with a stand-in for cargo audit, so each check stays wired into it."""
    holds = {}  # lockfile -> the advisory ids the stand-in finds in it

    def audit(args, **_):
        if "--version" in args:
            return subprocess.CompletedProcess(args, 0, "cargo-audit 1.0.0", "")
        ids = holds.get(args[args.index("--file") + 1], [])
        if "--json" in args:
            found = [{"advisory": {"id": i}, "package": {"name": "zip", "version": "9.8.2"}} for i in ids]
            report = json.dumps({"vulnerabilities": {"list": found}, "warnings": {}})
            return subprocess.CompletedProcess(args, 1 if ids else 0, report, "")
        ignored = {value for flag, value in zip(args, args[1:]) if flag == "--ignore"}
        return subprocess.CompletedProcess(args, 1 if set(ids) - ignored else 0, "", "")

    here = os.getcwd()
    with tempfile.TemporaryDirectory() as tree:
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
                   GIT_COMMITTER_EMAIL="t@t", GIT_COMMITTER_DATE=f"{today}T00:00:00+00:00",
                   GIT_AUTHOR_DATE=f"{today}T00:00:00+00:00", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")
        db = os.path.join(tree, "db")
        os.makedirs(os.path.join(db, "crates"))
        for cmd in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", "db"]):
            subprocess.run(["git", "-C", db, *cmd], check=True, env=env)
        rev = git(db, "rev-parse", "HEAD")
        subprocess.run(["git", "-C", tree, "init", "-q"], check=True, env=env)

        def write(path, text):
            full = os.path.join(tree, path)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as fh:
                fh.write(text)

        def commit(path, text):
            write(path, text)
            subprocess.run(["git", "-C", tree, "add", "--", path], check=True, env=env)

        def gate():
            with contextlib.redirect_stdout(io.StringIO()):
                run({"CARGO_AUDIT_DB": db}, today, audit)

        write(VERSION_FILE, "1.0.0\n")
        write(REV_FILE, rev + "\n")
        write(IGNORE_FILE, "")
        write(FLOORS_FILE, floor)
        for path in LOCKS:
            commit(path, lock("9.8.2"))
        os.chdir(tree)
        try:
            for old in LOCKS:
                for path in LOCKS:
                    write(path, lock("7.2.0" if path == old else "9.8.2"))
                refused(gate, f"{old}: zip 7.2.0 is below 9.0.5")
            for path in LOCKS:
                write(path, lock("9.8.2"))
            gate()
            write(FLOORS_FILE, floor.replace('"zip"', '"zpi"'))
            refused(gate, "names crate zpi, which no")
            write(FLOORS_FILE, floor)

            # The ignore match is wired in: an entry that matches no finding in any lockfile is refused.
            write(IGNORE_FILE, f'[[ignore]]\nid = "RUSTSEC-1"\ncrate = "zip"\nreason = "r"\nreview_by = "{today}"\n')
            refused(gate, "entry RUSTSEC-1 matches no finding")
            # The --ignore flags are wired in: a reviewed finding in every lockfile passes.
            holds.update({path: ["RUSTSEC-1"] for path in LOCKS})
            try:
                gate()
            except GateError as err:
                raise AssertionError(f"a reviewed finding was refused, so --ignore did not reach cargo audit: {err}")
            # The audit exit check is wired in: an unreviewed finding in any one lockfile is refused.
            for bad in LOCKS:
                holds.update({path: ["RUSTSEC-1"] for path in LOCKS})
                holds[bad] = ["RUSTSEC-1", "RUSTSEC-2"]
                refused(gate, f"{bad}: cargo audit found an advisory")
            holds.clear()
            write(IGNORE_FILE, "")

            # Coverage: an exempt lockfile is not audited, and a committed lockfile in neither list is refused by name.
            for path in EXEMPT:
                commit(path, lock("7.2.0"))
                holds[path] = ["RUSTSEC-2"]
            gate()
            commit("new/dir/Cargo.lock", lock("9.8.2"))
            refused(gate, "committed but not audited: new/dir/Cargo.lock.")
        finally:
            os.chdir(here)


def selftest():
    today = datetime.date(2026, 10, 18)

    def refused(fn, needle):
        try:
            fn()
        except GateError as err:
            assert needle in str(err), f"wanted {needle!r}, got {err}"
            return
        raise AssertionError(f"was not refused: wanted {needle!r}")

    good = '[[ignore]]\nid = "RUSTSEC-1"\ncrate = "zip"\nreason = "candle never calls extract"\nreview_by = "2026-11-18"\n'
    assert load_ignores(good, today) == {"RUSTSEC-1": ("zip", None)}
    assert load_ignores("", today) == {}
    assert load_ignores(good.replace("2026-11-18", "2026-10-18"), today) == {"RUSTSEC-1": ("zip", None)}, "due today still holds"
    pinned = good + 'versions = ["7.2.0"]\n'
    assert load_ignores(pinned, today) == {"RUSTSEC-1": ("zip", frozenset({"7.2.0"}))}
    refused(lambda: load_ignores(good + "versions = []\n", today), "not a non-empty list")
    refused(lambda: load_ignores(good + 'versions = "7.2.0"\n', today), "not a non-empty list")
    refused(lambda: load_ignores(good.replace("2026-11-18", "2026-10-17"), today), "expired")
    refused(lambda: load_ignores(good.replace("2026-11-18", "2027-06-01"), today), "more than 180 days")
    refused(lambda: load_ignores(good.replace("2026-11-18", "soon"), today), "not a YYYY-MM-DD")
    refused(lambda: load_ignores(good.replace('reason = "candle never calls extract"\n', ""), today), "no reason")
    refused(lambda: load_ignores(good.replace('reason = "candle never calls extract"', 'reason = " "'), today), "no reason")
    refused(lambda: load_ignores(good.replace('crate = "zip"\n', ""), today), "no crate")
    refused(lambda: load_ignores(good.replace('review_by = "2026-11-18"\n', ""), today), "no review_by")
    refused(lambda: load_ignores(good + 'note = "x"\n', today), "unknown fields")
    refused(lambda: load_ignores(good + good, today), "appears twice")
    refused(lambda: load_ignores("ignore = 1\n[x]\n", today), "unknown keys")

    report = {
        "vulnerabilities": {"list": [
            {"advisory": {"id": "RUSTSEC-1"}, "package": {"name": "zip", "version": "7.2.0"}},
            {"advisory": {"id": "RUSTSEC-3"}, "package": {"name": "crypto-bigint", "version": "0.5.5"}},
            {"advisory": {"id": "RUSTSEC-3"}, "package": {"name": "crypto-bigint", "version": "0.7.5"}},
        ]},
        "warnings": {"unmaintained": [{"advisory": {"id": "RUSTSEC-2"}, "package": {"name": "paste", "version": "1.0.15"}}],
                     "yanked": [{"advisory": None, "package": {"name": "spin"}}]},
    }
    assert findings(report) == {"RUSTSEC-1": ("zip", {"7.2.0"}), "RUSTSEC-2": ("paste", {"1.0.15"}),
                                "RUSTSEC-3": ("crypto-bigint", {"0.5.5", "0.7.5"})}
    check_ignores_match({"RUSTSEC-1": ("zip", None)}, findings(report))
    check_ignores_match({"RUSTSEC-1": ("zip", frozenset({"7.2.0"}))}, findings(report))
    check_ignores_match({"RUSTSEC-3": ("crypto-bigint", frozenset({"0.5.5", "0.7.5"}))}, findings(report))
    refused(lambda: check_ignores_match({"RUSTSEC-9": ("zip", None)}, findings(report)), "matches no finding")
    refused(lambda: check_ignores_match({"RUSTSEC-1": ("rsa", None)}, findings(report)), "names crate rsa")
    refused(lambda: check_ignores_match({"RUSTSEC-3": ("crypto-bigint", frozenset({"0.5.5"}))}, findings(report)),
            "found in crypto-bigint 0.7.5, which")
    refused(lambda: check_ignores_match({"RUSTSEC-1": ("zip", frozenset({"7.2.0", "8.0.0"}))}, findings(report)),
            "lists zip 8.0.0, which no audited lockfile still holds")

    assert merge_findings([findings(report), {"RUSTSEC-1": ("zip", {"8.0.0"})}])["RUSTSEC-1"] == ("zip", {"7.2.0", "8.0.0"})

    floor = '[[floor]]\ncrate = "zip"\npatched = "9.0.5"\nadvisories = ["GHSA-a"]\n'
    floors = load_floors(floor)
    assert floors == [("zip", "9.0.5", ("GHSA-a",))]

    def lock(*versions, name="zip"):
        return "".join(f'[[package]]\nname = "{name}"\nversion = "{v}"\n' for v in versions)

    assert below_floor(lock("9.0.5", "9.8.2", "10.0.0"), floors) == []
    assert below_floor(lock("7.2.0", name="zip-other"), floors) == []
    assert below_floor(lock("9.8.2", "7.2.0"), floors) == ["zip 7.2.0 is below 9.0.5 (GHSA-a)"]
    assert below_floor(lock("9.0.4"), floors) and below_floor(lock("9.0.5-rc1"), floors)
    refused(lambda: load_floors(""), "must hold [[floor]] entries")
    refused(lambda: load_floors(floor.replace('patched = "9.0.5"\n', "")), "exactly crate, patched, and advisories")
    refused(lambda: load_floors(floor.replace('["GHSA-a"]', "[]")), "non-empty list of advisories")
    refused(lambda: load_floors(floor.replace('"9.0.5"', '"9"')), "is not a crate version")

    with tempfile.TemporaryDirectory() as tmp:
        refused(lambda: check_database(os.path.join(tmp, "absent"), "0" * 40, today), "is missing")
        db = os.path.join(tmp, "db")
        os.makedirs(os.path.join(db, "crates"))
        env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t",
                   GIT_COMMITTER_EMAIL="t@t", GIT_COMMITTER_DATE="2026-10-01T12:00:00+00:00",
                   GIT_AUTHOR_DATE="2026-10-01T12:00:00+00:00", GIT_CONFIG_GLOBAL="/dev/null",
                   GIT_CONFIG_NOSYSTEM="1")
        for cmd in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", "db"]):
            subprocess.run(["git", "-C", db, *cmd], check=True, env=env)
        rev = subprocess.run(["git", "-C", db, "rev-parse", "HEAD"], capture_output=True, text=True,
                             check=True).stdout.strip()
        assert check_database(db, rev, today) == datetime.date(2026, 10, 1)
        assert check_database(db, rev, datetime.date(2026, 10, 31)) == datetime.date(2026, 10, 1)
        refused(lambda: check_database(db, rev, datetime.date(2026, 11, 1)), "is stale")
        refused(lambda: check_database(db, "f" * 40, today), "but ci/advisory-db.rev pins")

    refused(lambda: check_floors_match([("zpi", "9.0.5", ("GHSA-a",))], [lock("9.8.2")]), "names crate zpi, which no")
    check_floors_match(floors, [lock("1.0.0", name="other"), lock("9.8.2")])
    selftest_run(today, floor, lock, refused)

    assert all(reason.strip() for reason in EXEMPT.values()) and not set(EXEMPT) & set(LOCKS)
    assert database_path({"CARGO_AUDIT_DB": "/x"}) == "/x"
    assert "--no-fetch" in audit_args("/x", "l") and "warnings" in audit_args("/x", "l")
    assert audit_args("/x", "some.lock")[-2:] == ["--file", "some.lock"]
    print("SELFTEST PASS  the audit gate refuses an expired, incomplete, unused, or far ignore entry, a finding "
          "at a version its entry does not list, a crate below its floor in any audited lockfile, a floor for a "
          "crate no lockfile holds, an unreviewed finding in any audited lockfile, a committed lockfile that is neither "
          "audited nor exempt, and a missing, unpinned, or stale advisory database.")


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        selftest()
        sys.exit(0)
    os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
    try:
        run(os.environ, datetime.date.today())
    except GateError as err:
        print(f"FAIL  cargo audit gate: {err}", file=sys.stderr)
        sys.exit(1)
    print(f"PASS  cargo audit: no unreviewed advisory and no crate below its floor in {', '.join(LOCKS)}.")
