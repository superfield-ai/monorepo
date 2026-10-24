#!/usr/bin/env python3
"""Fail when the committed CI configuration stops asking for the ctl lane.

`ctl-import-ci-lane` gave ctl its own gate in this repository. Three files have
to agree for a ctl change to be tested, and none of them can prove it alone:

  .forgectl.yaml         the `ctl` CI profile, and the registry images ctl's
                         container tests pull through the docker API proxy
  scripts/ci-gates.sh    the `ctl` mode, and the files ctl's tests publish
  ci/select-packages.sh  ctl's packages in the `ci` set, so a diff that touches
                         ctl/** and anything else still runs ctl's tests

This is the guard that they do. It reads files only: no cargo, no network, no
container. It also carries the footprint guard ctl's own
`tests/ci_footprint_config.rs` held over ctl's `.forgectl.yaml`, which this
feature deleted as a duplicate.

Every rule about `.forgectl.yaml` reads the parsed setting, never the file's
text, and the self-test holds that: forgectl re-renders the whole file whenever
it writes a setting (`forge_core::config::update_project`), so the comments, the
quoting and the key order are not stable, and a rule that grepped the layout
would fail on a configuration that is still correct.

Usage: check-ci-config.py [--root DIR] [--selftest]
"""

import os
import re
import shutil
import sys
import tempfile

import yaml

# The images ctl's container tests run. They used to come from a store ctl's own
# CI image baked and an inner dockerd (ctl's retired ci/stock-images.sh); they
# now come from the node registry, by these names.
CTL_IMAGES = ("alpine:3", "docker:27-cli", "curlimages/curl:8.17.0")
# The images melt's test helpers pull (testpg, testmail).
MELT_IMAGES = ("postgres:16", "greenmail/standalone:2.1.3")
# What ctl's tests publish, and where the gate must put each one.
CTL_RECORDS = (
    "FORGE_TEST_SKIP_LOG",
    "CONTEXTCTL_E2E_CASE_RECORD",
    "CONTEXTCTL_CODING_EVAL_RECORD",
)
FILES = (
    ".forgectl.yaml",
    "scripts/ci-gates.sh",
    "ci/select-packages.sh",
    "ci/write-test-report.py",
)


def read(root, rel):
    with open(os.path.join(root, rel), encoding="utf-8") as fh:
        return fh.read()


def code(text):
    """The text's non-comment lines, so a note that names a setting never counts as setting it."""
    return "\n".join(l for l in text.splitlines() if not l.lstrip().startswith("#"))


def check(root):
    errors = []

    def err(message):
        errors.append(message)

    config = yaml.safe_load(read(root, ".forgectl.yaml"))
    ci = config.get("ci") or {}
    gates = code(read(root, "scripts/ci-gates.sh"))
    selector = code(read(root, "ci/select-packages.sh"))
    report = code(read(root, "ci/write-test-report.py"))

    if ci.get("command") != "bash scripts/ci-gates.sh ci":
        err(f"ci.command must be 'bash scripts/ci-gates.sh ci', not {ci.get('command')!r}")

    # ── The ctl profile ──────────────────────────────────────────────────────
    profiles = ci.get("profiles") or []
    names = [p.get("name") for p in profiles]
    if "ctl" not in names:
        err("no ci.profiles entry named 'ctl': a ctl-only branch would run the full `ci` command, "
            "or the `docs` profile for a ctl markdown change, and neither records profile=ctl")
    else:
        ctl = profiles[names.index("ctl")]
        if ctl.get("when_only") != ["ctl/**"]:
            err(f"the ctl profile must apply to 'ctl/**' only, not {ctl.get('when_only')!r}")
        if ctl.get("command") != "bash scripts/ci-gates.sh ctl":
            err(f"the ctl profile must run 'bash scripts/ci-gates.sh ctl', not {ctl.get('command')!r}")
        if names[0] != "ctl":
            # forge_core::ci_profile takes the first profile whose when_only
            # covers the whole diff, and `docs` matches '**/*.md' anywhere, so a
            # later ctl entry would never see a ctl-only markdown change.
            err(f"the ctl profile must be the first ci.profiles entry, not #{names.index('ctl') + 1} "
                f"of {names}: the first profile that covers the diff wins")

    # ── The blueprint profile (`blueprint-import-ci-lane`) ───────────────────
    if "blueprint" not in names:
        err("no ci.profiles entry named 'blueprint': a blueprint-only branch would run the full `ci` "
            "command, or the `docs` profile for a blueprint markdown change, and neither runs "
            "Blueprint's rule validation as its own lane")
    else:
        bp = profiles[names.index("blueprint")]
        if bp.get("when_only") != ["blueprint/**"]:
            err(f"the blueprint profile must apply to 'blueprint/**' only, not {bp.get('when_only')!r}")
        if bp.get("command") != "bash scripts/ci-gates.sh blueprint":
            err(f"the blueprint profile must run 'bash scripts/ci-gates.sh blueprint', not {bp.get('command')!r}")
        if "docs" in names and names.index("blueprint") > names.index("docs"):
            err("the blueprint profile must come before docs: the first profile that covers the diff wins, "
                "and `docs` matches '**/*.md' anywhere")
    if not re.search(r"^bash blueprint/ci/gates\.sh ", gates, re.M):
        err("scripts/ci-gates.sh does not run blueprint/ci/gates.sh in every mode: a blueprint change "
            "mixed with another product's would skip Blueprint's rule validation")

    # ── The backstop for package-scoped merge runs (`ci-merge-runs-select-by-package-graph`) ──
    if "nightly-full" not in names:
        err("no ci.profiles entry named 'nightly-full': a merge run tests only the packages its change reaches, "
            "so nothing would ever run every package again to catch what the selector missed")
    else:
        nightly = profiles[names.index("nightly-full")]
        if not re.fullmatch(r"daily \d\d:\d\d|every \d+m", str(nightly.get("schedule") or "")):
            err(f"the nightly-full profile must run on a daily or every-N-minutes schedule, not {nightly.get('schedule')!r}")
        if nightly.get("when_only"):
            err("the nightly-full profile must not set when_only: a profile runs by a diff or by a trigger, not both")
        cmd = str(nightly.get("command") or "")
        if "CI_FULL=1" not in cmd or "scripts/ci-gates.sh ci" not in cmd:
            err(f"the nightly-full profile must run every package: 'CI_FULL=1 ... scripts/ci-gates.sh ci', not {cmd!r}")
    if "CI_FULL" not in selector or "git show" not in selector:
        err("ci/select-packages.sh must take the selector and the document list from trunk (`git show`) and honour "
            "CI_FULL=1; a branch's own copy could otherwise choose what its own change is tested by")

    # ── The platform profile (`platform-ci-on-flowd`) ────────────────────────
    if "platform" not in names:
        err("no ci.profiles entry named 'platform': a Platform-only branch would run the full `ci` "
            "command and the result would not record profile=platform")
    else:
        plat = profiles[names.index("platform")]
        if plat.get("when_only") != ["platform/**"]:
            err(f"the platform profile must apply to 'platform/**' only, not {plat.get('when_only')!r}")
        if plat.get("command") != "bash scripts/ci-gates.sh platform":
            err(f"the platform profile must run 'bash scripts/ci-gates.sh platform', not {plat.get('command')!r}")
        if "docs" in names and names.index("platform") < names.index("docs"):
            err("the platform profile must come after docs: the first profile that covers the diff wins, "
                "and a Platform document-only change takes the cheaper docs profile")
    if "list_ci_packages platform" not in gates:
        err("scripts/ci-gates.sh does not ask ci/select-packages.sh for Platform's packages")
    if 'if [ "$mode" = "ci" ] || [ "$mode" = "ctl" ] || [ "$mode" = "platform" ]; then' not in gates:
        err("scripts/ci-gates.sh does not run its test lane for the 'platform' mode")
    if not re.search(r'git_roundtrip\.sh', gates) or 'if [ "$mode" = "ci" ] || [ "$mode" = "platform" ]; then' not in gates:
        err("scripts/ci-gates.sh does not run Platform's git round trip in the 'platform' mode")

    # ── The images ctl's container tests pull ────────────────────────────────
    images = ((ci.get("oci_registry") or {}).get("images")) or []
    for image in CTL_IMAGES + MELT_IMAGES:
        if image not in images:
            err(f"ci.oci_registry.images does not list {image!r}: the lane has no egress, so a test "
                f"that needs it would skip or fail instead of pulling it from the node registry")

    # ── The lane itself stays unprivileged ───────────────────────────────────
    capabilities = ci.get("capabilities") or []
    if "docker_api" not in capabilities:
        err("ci.capabilities must request 'docker_api': ctl's container tests reach Docker "
            "through forgectl's per-run proxy, not a daemon of their own")
    if "nested_containers" in capabilities:
        err("ci.capabilities must not request 'nested_containers' (owner decision 22 October 2026, "
            "option b): no privileged CI, no nested containers")

    # ── The gate answers for the profile ─────────────────────────────────────
    if not re.search(r"case \"\$mode\" in fast \| docs \| ctl \| blueprint \| platform \| ci \| full\)", gates):
        err("scripts/ci-gates.sh does not accept the 'ctl' mode the profile runs")
    if 'if [ "$mode" = "ci" ] || [ "$mode" = "ctl" ]; then' not in gates:
        err("scripts/ci-gates.sh does not run its test lane for the 'ctl' mode")
    if "list_ci_packages ctl" not in gates:
        err("scripts/ci-gates.sh does not ask ci/select-packages.sh for ctl's packages")

    # ── A mixed diff still runs ctl's tests ──────────────────────────────────
    if not re.search(r'"platform", "melt", "ccsd", "anomaly", "ctl"', selector):
        err("ci/select-packages.sh does not put ctl's packages in the `ci` set: a diff that touches "
            "ctl/** and anything else matches no profile, runs `ci`, and would skip ctl's tests")
    if 'only and top != only' not in selector:
        err("ci/select-packages.sh takes no directory filter, so the ctl lane cannot select ctl alone")

    # ── What ctl's tests publish, and where ──────────────────────────────────
    for name in CTL_RECORDS:
        exported = re.search(r'export %s="\$dir/[\w.-]+"' % name, gates)
        if not exported:
            err(f"scripts/ci-gates.sh does not export {name} under the build directory: ctl's tests "
                f"would write it into the checkout and dirty the worktree before a merge")
    if 'local dir=${CARGO_TARGET_DIR:-}' not in gates:
        err("scripts/ci-gates.sh must take the build directory from CARGO_TARGET_DIR, which "
            "`.forgectl.yaml` sets to /workspace/target, never from the checkout")
    for name in CTL_RECORDS[1:]:
        if name not in report:
            err(f"ci/write-test-report.py does not print the {name} record into the run log: the "
                f"build directory is per-run, so a green run would keep no copy")
    if "ci/skips.sh" not in gates:
        err("scripts/ci-gates.sh does not run ci/skips.sh, the gate on a test that skipped at run time")

    # ── Footprint, from ctl's deleted tests/ci_footprint_config.rs ───────────
    if ci.get("rustc_cache") is not True:
        err("ci.rustc_cache must be true: the content-addressed compile store is what makes a "
            "cold per-checkout build affordable")
    mounts = [m.get("name") for m in (ci.get("cache") or [])]
    if "rustc-store" in mounts:
        err("a project-declared 'rustc-store' cache mount would sit at a path the wrapper forgectl "
            "provides never writes")
    for built_per_run in ("forge-rustc-cache", "RUSTC_WRAPPER", "FORGE_RUSTC_CACHE_DIR"):
        if built_per_run in (ci.get("command") or ""):
            err(f"ci.command names {built_per_run}: forgectl supplies the wrapper, the project only "
                f"asks for it with ci.rustc_cache")
    return errors


def selftest():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    assert check(root) == [], check(root)
    with tempfile.TemporaryDirectory() as tmp:
        def copy():
            for rel in FILES:
                os.makedirs(os.path.join(tmp, os.path.dirname(rel)), exist_ok=True)
                shutil.copy(os.path.join(root, rel), os.path.join(tmp, rel))

        def refused(name, found):
            assert found, f"{name}: a regressed copy passed the check"
            print(f"  [selftest, regressed copy] {name}: {found[0]}")

        def regress(name, rel, replace):
            """Regress a copy of a hand-written file by editing its text."""
            copy()
            path = os.path.join(tmp, rel)
            with open(path, encoding="utf-8") as fh:
                text = fh.read()
            new = replace(text)
            assert new != text, f"{name}: the regression changed nothing"
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(new)
            refused(name, check(tmp))

        def regress_config(name, mutate):
            """Regress a copy of `.forgectl.yaml` through its parsed settings.

            Not its text. forgectl rewrites the whole file whenever it writes a
            setting — `set-default-branch`, `bootstrap-ci`, anything through
            `forge_core::config::update_project` — and re-renders it from the
            parsed value, so the comments, the quoting and the key order are
            gone by that function's own documented design. A text replacement
            here would then match nothing in a file whose settings are all
            still right, and fail as "the regression changed nothing": a red
            gate in every mode for a correct configuration. That happened in
            this worktree on 22 October 2026. Mutating the data instead means
            any rendering of the same settings regresses the same way.
            """
            copy()
            path = os.path.join(tmp, ".forgectl.yaml")
            config = yaml.safe_load(read(tmp, ".forgectl.yaml"))
            before = yaml.safe_dump(config, sort_keys=False)
            mutate(config)
            after = yaml.safe_dump(config, sort_keys=False)
            assert after != before, f"{name}: the regression changed nothing"
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(after)
            refused(name, check(tmp))

        # Defeat runs: each is a way the ctl lane could be taken away.
        def drop_ctl_profile(c):
            c["ci"]["profiles"] = [p for p in c["ci"]["profiles"] if p.get("name") != "ctl"]

        def move_ctl_profile_after_docs(c):
            entries = c["ci"]["profiles"]
            c["ci"]["profiles"] = [p for p in entries if p.get("name") != "ctl"] + [
                p for p in entries if p.get("name") == "ctl"
            ]

        def drop_blueprint_profile(c):
            c["ci"]["profiles"] = [p for p in c["ci"]["profiles"] if p.get("name") != "blueprint"]

        def drop_platform_profile(c):
            c["ci"]["profiles"] = [p for p in c["ci"]["profiles"] if p.get("name") != "platform"]

        def move_platform_profile_before_docs(c):
            entries = c["ci"]["profiles"]
            plat = [p for p in entries if p.get("name") == "platform"]
            rest = [p for p in entries if p.get("name") != "platform"]
            c["ci"]["profiles"] = plat + rest

        def drop_an_image(c):
            c["ci"]["oci_registry"]["images"].remove("docker:27-cli")

        def weaken_the_command(c):
            # What a stray `forgectl bootstrap-ci 'cargo test'` leaves behind.
            c["ci"]["command"] = "cargo test"

        def ask_for_nested_containers(c):
            c["ci"]["capabilities"].append("nested_containers")

        def drop_the_docker_api_capability(c):
            c["ci"]["capabilities"].remove("docker_api")

        regress_config("the ctl profile is gone", drop_ctl_profile)
        regress_config("the ctl profile sits after docs", move_ctl_profile_after_docs)
        regress_config("the blueprint profile is gone", drop_blueprint_profile)
        regress_config("the platform profile is gone", drop_platform_profile)
        regress_config("the platform profile sits before docs", move_platform_profile_before_docs)
        regress(
            "the platform lane stopped running the git round trip", "scripts/ci-gates.sh",
            lambda t: t.replace('if [ "$mode" = "ci" ] || [ "$mode" = "platform" ]; then',
                                'if [ "$mode" = "ci" ]; then'),
        )
        regress(
            "the blueprint gate left the shared steps", "scripts/ci-gates.sh",
            lambda t: t.replace("bash blueprint/ci/gates.sh ", "true "),
        )
        regress_config("an image ctl's container tests need is gone", drop_an_image)
        regress_config("the `ci` command no longer runs the gates", weaken_the_command)
        regress_config("the lane asks for a privileged capability", ask_for_nested_containers)
        regress_config("the lane stopped asking for the docker API proxy", drop_the_docker_api_capability)
        def drop_nightly(c):
            c["ci"]["profiles"] = [p for p in c["ci"]["profiles"] if p.get("name") != "nightly-full"]

        def nightly_not_full(c):
            for p in c["ci"]["profiles"]:
                if p.get("name") == "nightly-full":
                    p["command"] = "bash scripts/ci-gates.sh ci"

        regress_config("the nightly full run is gone", drop_nightly)
        regress_config("the nightly run is scoped like a merge run", nightly_not_full)
        regress(
            "the selector comes from the branch", "ci/select-packages.sh",
            lambda t: t.replace("git show", "cat"),
        )
        regress(
            "ctl left the `ci` package set", "ci/select-packages.sh",
            lambda t: t.replace('"platform", "melt", "ccsd", "anomaly", "ctl"',
                                '"platform", "melt", "ccsd", "anomaly"'),
        )
        regress(
            "the gate stopped accepting the ctl mode", "scripts/ci-gates.sh",
            lambda t: t.replace("fast | docs | ctl | blueprint | platform | ci | full)", "fast | docs | ctl | blueprint | ci | full)"),
        )
        regress(
            "the gate stopped gating a run-time skip", "scripts/ci-gates.sh",
            lambda t: t.replace("  ci/skips.sh\n", "\n"),
        )
        regress(
            "a record would land in the checkout", "scripts/ci-gates.sh",
            lambda t: t.replace('export CONTEXTCTL_E2E_CASE_RECORD="$dir/continuation-e2e-cases.md"',
                                'export CONTEXTCTL_E2E_CASE_RECORD="continuation-e2e-cases.md"'),
        )

        # And the other way round: the re-rendering itself is not a regression.
        # The same settings with no comments and forgectl's own key order still
        # pass, because every rule above reads the parsed value.
        copy()
        config = yaml.safe_load(read(tmp, ".forgectl.yaml"))
        with open(os.path.join(tmp, ".forgectl.yaml"), "w", encoding="utf-8") as fh:
            yaml.safe_dump(config, fh, sort_keys=True, default_flow_style=False)
        assert check(tmp) == [], check(tmp)
        print("  [selftest, re-rendered copy] a comment-free rewrite still passes")
    print("check-ci-config selftest: OK")
    return 0


def main():
    args = sys.argv[1:]
    if args[:1] == ["--selftest"]:
        return selftest()
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if args[:1] == ["--root"]:
        root = args[1]
    errors = check(root)
    for e in errors:
        print(f"FAIL  {e}", file=sys.stderr)
    if errors:
        print(f"check-ci-config: {len(errors)} violation(s)", file=sys.stderr)
        return 1
    print("check-ci-config: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
