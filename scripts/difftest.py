#!/usr/bin/env python3
"""Differential test against the original Go implementation
(github.com/dbccompany/terragrunt-atlantis-config).

Runs the Go binary and the Rust binary on the same cases and requires the
same exit status and a byte-identical output file.

    scripts/difftest.py <upstream checkout> <go binary> <rust binary> [filter]

ENGINE chooses the engine both binaries run with:
  * library (the default): `--engine library`;
  * cli: `--engine cli`, which needs terragrunt v1 on PATH. The cases of the
    original's cli tests are added, and repositories made for the purpose
    that the engine must refuse to run on;
  * auto: no `--engine` at all, on a sample of the cases, with and without
    terragrunt on PATH, to check that both pick the same engine.
JOBS is the number of cases run at a time (default: the number of CPUs).

Cases come from three places:
  * every `runTest` call in upstream's cmd/generate_test.go,
  * a flag matrix over every directory in upstream's test_examples/ and
    test_examples_issues/,
  * runs that start from an existing output file (the preserve-* flags).
"""
import concurrent.futures
import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

if len(sys.argv) < 4:
    sys.exit(__doc__)

TAC = os.path.abspath(sys.argv[1])
GO = os.path.abspath(sys.argv[2])
RS = os.path.abspath(sys.argv[3])
ONLY = sys.argv[4] if len(sys.argv) > 4 else None
CMD = os.path.join(TAC, "cmd")
ENGINE = os.environ.get("ENGINE", "library")
if ENGINE not in ("library", "cli", "auto"):
    sys.exit(f"ENGINE={ENGINE}: expected library, cli or auto")
JOBS = int(os.environ.get("JOBS", os.cpu_count() or 1))
ALLOW = "--allow-config-command-execution"
# A PATH with git and without terragrunt.
NO_TERRAGRUNT = {"PATH": "/usr/bin:/bin"}

# With --ignore-parent-terragrunt=false the original's answer depends on
# which goroutine first reaches the cache entry of a config that another
# config includes, so two runs on the same input can disagree. One executor
# makes it sequential and repeatable, which gives something to compare with.
SEQUENTIAL = ["--num-executors", "1"]

FLAG_SETS = [
    [],
    ["--autoplan", "--create-project-name"],
    ["--ignore-parent-terragrunt=false", "--create-workspace"] + SEQUENTIAL,
    ["--cascade-dependencies=false"],
    ["--ignore-dependency-blocks"],
    ["--execution-order-groups", "--depends-on", "--create-project-name"],
    [
        "--apply-requirements", "approved,mergeable",
        "--workflow", "wf",
        "--terraform-version", "1.2.3",
        "--parallel=false",
        "--automerge",
    ],
    ["--project-hcl-files", "env.hcl"],
    ["--project-hcl-files", "env.hcl", "--create-hcl-project-childs", "--use-project-markers"],
    ["--project-hcl-files", "env.hcl", "--create-hcl-project-external-childs=false"],
    ["--enable-stacks"],
    [
        "--enable-stacks",
        "--execution-order-groups",
        "--depends-on",
        "--create-project-name",
        "--autoplan",
    ],
]

# Cases on which the original deadlocks (a config that lists itself as a
# dependency), so there is nothing to record.
ORIGINAL_DEADLOCKS = {"matrix/with_original_dir/2"}

# Fixtures on which the original's answer depends on the network: to
# classify a bitbucket.org module source it asks the Bitbucket API, and the
# project is skipped when that request fails. The port never makes the
# request. These are not recorded, and in a live comparison a run in which
# only the original failed is reported, not counted as a mismatch.
NETWORK_DEPENDENT = ("remote_module_source_bitbucket",)


def network_dependent(name, args):
    """True for a run that covers one of those fixtures: by name, or because
    its root is the whole fixtures directory."""
    whole_tree = any(a.rstrip("/") == os.path.join("..", "test_examples") for a in args)
    return whole_tree or any(
        fixture in text for fixture in NETWORK_DEPENDENT for text in [name, *args]
    )

# Features of the original that this port does not implement. Cases that
# need them are left out and counted.
UNSUPPORTED_FLAGS = set()

OLD_CONFIG = """automerge: false
parallel_apply: true
parallel_plan: true
projects:
- autoplan:
    enabled: false
    when_modified:
    - '*.hcl'
  dir: someDir
  workflow: w
version: 3
workflows:
  terragrunt:
    plan:
      steps:
      - run: terragrunt plan -no-color -out $PLANFILE
      - env:
          name: X
          value: 'true'
    apply:
      steps:
      - run: "echo: hi # there"
  other: {}
  count: 3
"""


def upstream_cases():
    src = open(os.path.join(CMD, "generate_test.go")).read()
    cases = []
    for m in re.finditer(r"func (Test\w+)\(t \*testing\.T\) \{(.*?)\n\}\n", src, re.S):
        name, body = m.group(1), m.group(2)
        calls = re.finditer(r"runTest\(t, [^\n]*?\[\]string\{(.*?)\n\t\}\)", body, re.S)
        for i, call in enumerate(calls):
            args, ok = [], True
            for line in call.group(1).split("\n"):
                line = line.split(" //")[0].strip().rstrip(",")
                if not line:
                    continue
                join = re.match(
                    r"filepath\.Join\((.*?)\)( \+ string\(filepath\.Separator\))?$", line
                )
                if join:
                    parts = [p.strip().strip('"') for p in join.group(1).split(",")]
                    value = os.path.join(*parts)
                    if join.group(2):
                        value += "/"
                    args.append(value)
                elif re.fullmatch(r'"(?:[^"\\]|\\.)*"', line):
                    args.append(json.loads(line))
                elif line == "parent":
                    args.append(os.path.join(TAC, "test_examples", "basic_module"))
                else:
                    ok = False
            if ok:
                if "--ignore-parent-terragrunt=false" in args:
                    args += SEQUENTIAL
                cases.append((f"{name}#{i}", args, None))
    return cases


def matrix_cases():
    cases = []
    for d in sorted(os.listdir(os.path.join(TAC, "test_examples"))):
        for k, flags in enumerate(FLAG_SETS):
            root = os.path.join("..", "test_examples", d)
            cases.append((f"matrix/{d}/{k}", ["--root", root] + flags, None))
    for d in sorted(os.listdir(os.path.join(TAC, "test_examples_errors"))):
        root = os.path.join("..", "test_examples_errors", d)
        cases.append((f"errors/{d}", ["--root", root], None))
    issues = os.path.join(TAC, "test_examples_issues")
    if os.path.isdir(issues):
        for d in sorted(os.listdir(issues)):
            for k, flags in enumerate(FLAG_SETS):
                root = os.path.join("..", "test_examples_issues", d)
                cases.append((f"issues/{d}/{k}", ["--root", root] + flags, None))
    basic = os.path.join("..", "test_examples", "basic_module")
    for k, flags in enumerate(
        [
            [],
            ["--preserve-projects"],
            ["--preserve-workflows=false"],
            ["--preserve-projects", "--preserve-workflows=false", "--autoplan"],
        ]
    ):
        cases.append((f"old/{k}", ["--root", basic] + flags, OLD_CONFIG))
    return cases


def example(name):
    return os.path.join("..", "test_examples", name)


def issue(name):
    return os.path.join("..", "test_examples_issues", name)


def cli_cases():
    """The invocations of the original's cli engine tests (engine_cli_test.go,
    engine_contract_test.go, filter_nomatch_test.go, exclude_filter_test.go),
    and the flags that only that engine reads."""
    chained = example("chained_dependencies")
    live = example("terragrunt-infrastructure-live-example")
    ordered = ["--execution-order-groups", "--depends-on", "--create-project-name"]
    non_recursive = ["--disable-watch-ancestor-dependencies-recursively"]
    cases = [
        ("basic", ["--root", example("basic_module")]),
        ("chained", ["--root", chained]),
        ("chained-no-cascade", ["--cascade-dependencies=false", "--root", chained]),
        ("stacks-nested", ["--root", example("stacks_nested")]),
        ("includes-reading", ["--root", example("multiple_includes")]),
        ("workspace-and-name", ["--create-workspace", "--create-project-name", "--root", chained]),
        ("ordering", ordered + ["--root", chained]),
        ("ordering-no-cascade", ordered + ["--cascade-dependencies=false", "--root", chained]),
        ("ordering-groups-only", ["--execution-order-groups", "--root", chained]),
        ("ordering-ignore-dependency-blocks", ordered + ["--ignore-dependency-blocks", "--root", chained]),
        ("filter-dirglob", ["--root", chained, "--filter", "depender*"]),
        ("filter-cwd-relative-glob", ["--root", chained, "--filter", os.path.join(chained, "depender*")]),
        ("filter-cwd-relative-dir", ["--root", chained, "--filter", os.path.join(chained, "depender")]),
        ("filter-absolute",
         ["--root", chained, "--filter", os.path.join(TAC, "test_examples", "chained_dependencies", "dependency")]),
        ("filter-several", ["--root", chained, "--filter", "dependency,depender_on_depender/nested"]),
        ("filter-no-match", ["--root", chained, "--filter", "no/such/dir"]),
        ("filter-mid-tree", ["--root", live, "--filter", os.path.join(live, "non-prod", "us-east-1")]),
        ("filter-mid-tree-wildcard", ["--root", live, "--filter", os.path.join(live, "*", "us-east-1")]),
        ("filter-double-star", ["--root", live, "--filter", "**/mysql"]),
        ("live-ordered", ordered + ["--root", live]),
        ("exclude-block", ["--root", example("cli_exclude")]),
        ("exclude-flag", ["--root", chained, "--exclude", "dependency"]),
        ("exclude-flag-with-filter", ["--root", chained, "--filter", "depender*", "--exclude", "depender"]),
        ("exclude-flag-ordered", ordered + ["--root", chained, "--exclude", "dependency"]),
        ("ancestor", ["--cascade-dependencies=false", "--root", issue("ancestor_dependency")]),
        ("ancestor-non-recursive",
         ["--cascade-dependencies=false"] + non_recursive + ["--root", issue("ancestor_dependency")]),
        ("stack-generated-units", ["--enable-stacks", "--root", issue("stack_generated_units")]),
        ("stack-workflow",
         ["--stack-workflow", "sw", "--workflow", "w", "--root", example("stacks_nested")]),
        ("stack-workflow-alone", ["--stack-workflow", "sw", "--root", example("stacks_hcl_example")]),
        ("project-hcl-files-refused", ["--project-hcl-files", "env.hcl", "--root", chained]),
        ("root-missing", ["--root", os.path.join("..", "no-such-directory")]),
        ("terraform-distribution", ["--terraform-distribution", "tofu", "--root", chained]),
        ("delete-source-branch", ["--delete-source-branch-on-merge", "--root", chained]),
    ]
    for fixture in ["ancestor_dependency", "ancestor_dependency_reading",
                    "ancestor_dependency_no_source", "ancestor_dependency_excluded"]:
        for label, flags in [("default", []), ("non-recursive", non_recursive),
                             ("non-recursive-ordered", non_recursive + ordered),
                             ("non-recursive-ignore-blocks", non_recursive + ["--ignore-dependency-blocks"])]:
            cases.append((f"{fixture}-{label}", flags + ["--root", issue(fixture)]))
    out = [(f"cli/{name}", args, None) for name, args in cases]
    out.append(("cli/preserve-projects", ["--root", chained, "--preserve-projects"],
                OLD_CONFIG.replace("dir: someDir", "dir: depender")))
    out.append(("cli/no-terragrunt-on-path", ["--root", chained], None, {"env": NO_TERRAGRUNT}))
    return out


RUNS = 'locals {\n  x = run_cmd("true")\n}\n'
SOURCE = 'terraform {\n  source = "."\n}\n'
CLEAN = 'locals {\n  x = "ok"\n}\n' + SOURCE


def guard_cases(scratch):
    """Repositories the cli engine's scan must refuse, or must not refuse,
    exactly as the original does (config_guard_test.go). The command in
    them is `true`. Nothing here is ever run with execution allowed."""
    def tree(name, files, links=None, git=False):
        root = os.path.join(scratch, name)
        for rel, data in files.items():
            path = os.path.join(root, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "wb") as f:
                f.write(data if isinstance(data, bytes) else data.encode())
        for rel, target in (links or {}).items():
            os.symlink(target, os.path.join(root, rel))
        if git:
            os.makedirs(os.path.join(root, ".git"))
        return root

    include = 'include "common" {\n  path = "${get_terragrunt_dir()}/../../%s"\n}\n\n' + SOURCE
    app = "live/app/terragrunt.hcl"
    outside = tree("outside", {"common.hcl": RUNS})
    trees = [
        ("clean", tree("clean", {app: CLEAN})),
        ("run-cmd", tree("run-cmd", {app: RUNS + SOURCE})),
        ("sops-in-nested-block", tree("sops", {app: 'terraform {\n  source = "."\n  extra_arguments "x" {\n'
                                               '    commands = ["plan"]\n    arguments = [sops_decrypt_file("s.yaml")]\n  }\n}\n'})),
        ("hidden-dir", tree("hidden", {".tg/common.hcl": RUNS, app: include % ".tg/common.hcl"})),
        ("other-extension", tree("ext", {"common.tgconf": RUNS, app: include % "common.tgconf"})),
        ("terragrunt-cache", tree("cache", {".terragrunt-cache/common.hcl": RUNS, app: CLEAN})),
        ("uppercase-json-is-hcl", tree("upper", {"common.JSON": RUNS, app: CLEAN})),
        ("json", tree("json", {"live/app/terragrunt.hcl.json":
                               '{"locals": {"x": "${run_cmd(\\"true\\")}"}, "terraform": {"source": "."}}\n'})),
        ("json-escape", tree("json-escape", {"x.json": '{"a": "${\\u0072un_cmd(\\"true\\")}"}\n', app: CLEAN})),
        ("json-key", tree("json-key", {"x.json": '{"a": {"${run_cmd(\\"true\\")}": 1e400}}\n', app: CLEAN})),
        ("json-space-and-comment",
         tree("json-space", {"x.json": '["${run_cmd /**/ (\\"true\\")}"]\n', app: CLEAN})),
        ("json-undecodable", tree("json-bad", {"x.json": '{"locals": ', app: CLEAN})),
        ("json-empty", tree("json-empty", {"x.json": "", app: CLEAN})),
        ("json-clean", tree("json-clean", {"x.json": '{"a": "run_cmd() $${run_cmd()}", "n": [1, null]}\n', app: CLEAN})),
        ("json-trailing-text", tree("json-trail", {"x.json": '{} "${run_cmd()}"\n', app: CLEAN})),
        ("json-repeated-key", tree("json-dup", {"x.json": '{"a": "${run_cmd()}", "a": "ok"}\n', app: CLEAN})),
        ("json-after-carriage-return",
         tree("json-cr", {"x.json": '{"a": "x\\r${run_cmd()}"}\n', app: CLEAN})),
        ("docs-mention-it", tree("docs", {"README.md": "See run_cmd and sops_decrypt_file.\n", app: CLEAN})),
        ("not-hcl", tree("not-hcl", {"notes.txt": "x = run_cmd(\n", app: CLEAN})),
        ("in-a-string", tree("string", {"x.hcl": 'x = "run_cmd()"\ny = "$${run_cmd()}"\n# run_cmd()\n', app: CLEAN})),
        ("in-a-heredoc", tree("heredoc", {"x.hcl": 'x = <<EOT\n  ${run_cmd ("true")}\nEOT\n', app: CLEAN})),
        ("namespaced", tree("namespaced", {"x.hcl": "x = other::run_cmd()\n", app: CLEAN})),
        ("bytes-that-are-no-character",
         tree("bytes", {"x.hcl": b'\xc3\xff = 1\nx = run_cmd("true")\n', app: CLEAN})),
        ("broken-utf8", tree("utf8", {"x.hcl": b'y = "\xff"\nx = run_cmd("true")\n', app: CLEAN})),
        ("attribute-set-twice", tree("twice", {"x.hcl": 'x = 1\nx = run_cmd("true")\n', app: CLEAN})),
        ("symlink-out", tree("link-out", {app: CLEAN}, links={"lib": outside})),
        ("symlink-inside", tree("link-in", {app: CLEAN, "shared/x.hcl": "a = 1\n"}, links={"live/s": "../shared"})),
        ("symlink-broken", tree("link-broken", {app: CLEAN}, links={"gone": "no-such-file"})),
    ]
    # What both must do, so that a case cannot pass by both doing the wrong
    # thing: these generate, the others are refused.
    passes = {"clean", "json-clean", "json-trailing-text", "json-repeated-key",
              "json-after-carriage-return", "docs-mention-it", "not-hcl", "in-a-string",
              "namespaced", "broken-utf8", "attribute-set-twice", "symlink-inside"}
    cases = [(f"guard/{name}", ["--root", root], None, {"expect": 0 if name in passes else 1})
             for name, root in trees]
    # The scan covers the whole git working tree, not only --root.
    repo = tree("git", {"evil.hcl": RUNS, app: CLEAN}, git=True)
    cases.append(("guard/outside-root-inside-git", ["--root", os.path.join(repo, "live")], None,
                  {"expect": 1}))
    return cases


def allowed_execution_checks(scratch):
    """--allow-config-command-execution, on the port alone: the original is
    never run with it. The command creates an empty file in the scratch
    directory."""
    marker = os.path.join(scratch, "ran")
    root = os.path.join(scratch, "allowed")
    os.makedirs(os.path.join(root, "app"))
    with open(os.path.join(root, "app", "terragrunt.hcl"), "w") as f:
        f.write(f'locals {{\n  x = run_cmd("touch", "{marker}")\n}}\n' + SOURCE)
    refused = run(RS, ["--root", root], None)
    results = [("the port refuses without the flag", refused[0] != 0 and "refuses to run" in refused[2]),
               ("the command did not run", not os.path.exists(marker))]
    allowed = run(RS, ["--root", root, ALLOW], None)
    results.append(("the port generates with the flag", allowed[0] == 0 and "dir: app" in (allowed[1] or "")))
    results.append(("the port warns with the flag", "use only on trusted repositories" in allowed[2]))
    results.append(("terragrunt ran the command", os.path.exists(marker)))
    return results


CASE_TIMEOUT = 60
HUNG = "<no answer within the time limit>"


def engine_flags(binary, args):
    """The case's arguments with the engine under test chosen. A case that
    names an engine itself keeps it only in the auto mode."""
    if ENGINE == "auto":
        return args
    kept, skip = [], False
    for a in args:
        if skip:
            skip = False
        elif a == "--engine":
            skip = True
        elif not a.startswith("--engine="):
            kept.append(a)
    # ORIGINAL_ARGS overrides the extra flags given to the original.
    if binary == GO and "ORIGINAL_ARGS" in os.environ:
        return kept + os.environ["ORIGINAL_ARGS"].split()
    return kept + ["--engine", ENGINE]


def run(binary, args, old, opts=None):
    opts = opts or {}
    args = engine_flags(binary, args)
    if binary == GO and any(a.startswith(ALLOW) for a in args):
        raise RuntimeError("the original is never run with " + ALLOW)
    tmp = tempfile.mkdtemp()
    out = os.path.join(tmp, "atlantis.yaml")
    if old is not None:
        with open(out, "w") as f:
            f.write(old)
    env = dict(os.environ, TERRAGRUNT_ATLANTIS_CONFIG_QUIET="1", **opts.get("env", {}))
    # A case takes well under a second. The original hangs on some inputs:
    # where the Go runtime notices, it aborts with a deadlock message; where
    # it does not (seen on Linux), only a timeout ends the run.
    try:
        proc = subprocess.run(
            [binary, "generate", "--output", out] + args,
            cwd=CMD,
            capture_output=True,
            text=True,
            errors="replace",
            env=env,
            timeout=CASE_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        shutil.rmtree(tmp, ignore_errors=True)
        return 1, None, HUNG
    content = open(out).read() if os.path.exists(out) else None
    shutil.rmtree(tmp)
    return (0 if proc.returncode == 0 else 1), content, proc.stderr


def emit_inputs(cases, path):
    """Write the cases as a rust-anything `app record --inputs` file.

    Each case runs in a fresh copy of the fixtures, so roots are rewritten
    from `../test_examples/x` (relative to upstream's cmd/) to
    `test_examples/x`.
    """
    seen = set()
    with open(path, "w") as out:
        for name, args, old, *_ in cases:
            if any(os.path.isabs(a) or a == "." for a in args):
                continue
            if name in ORIGINAL_DEADLOCKS or network_dependent(name, args):
                continue
            fixed =[a[3:] if a.startswith("../test_examples") else a for a in args]
            key = json.dumps([fixed, old])
            if key in seen:
                continue
            seen.add(key)
            case = {
                "name": re.sub(r"[^A-Za-z0-9_-]+", "-", name).strip("-"),
                "args": ["generate", "--output", "atlantis.yaml"] + fixed,
            }
            if old is not None:
                case["files"] = {"atlantis.yaml": old}
            out.write(json.dumps(case) + "\n")
    print(f"wrote {len(seen)} cases to {path}")


def main():
    cases = upstream_cases() + matrix_cases()
    unsupported = [c for c in cases if any(a in UNSUPPORTED_FLAGS for a in c[1])]
    cases = [c for c in cases if c not in unsupported]
    if unsupported:
        print(f"not compared: {len(unsupported)} cases use {', '.join(sorted(UNSUPPORTED_FLAGS))}")
    if os.environ.get("EMIT_INPUTS"):
        if ONLY:
            cases = [c for c in cases if ONLY in c[0]]
        emit_inputs(cases, os.environ["EMIT_INPUTS"])
        return
    scratch = os.path.realpath(tempfile.mkdtemp())
    if ENGINE == "cli":
        cases += cli_cases() + guard_cases(scratch)
    elif ENGINE == "auto":
        # A sample: every seventh case, and the cli engine's own, each with
        # terragrunt on PATH and without it.
        sample = cases[::7] + [c for c in cli_cases() if len(c) == 3]
        cases = sample + [(name + "/no-terragrunt", args, old, {"env": NO_TERRAGRUNT})
                          for name, args, old in sample]
    if ONLY:
        cases = [c for c in cases if ONLY in c[0]]
    fails = 0
    crashed = []
    offline = []

    def both(case):
        name, args, old, *opts = case
        return run(GO, args, old, *opts), run(RS, args, old, *opts)

    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        results = list(pool.map(both, cases))
    for (name, args, old, *opts), (go, rs) in zip(cases, results):
        expect = opts[0].get("expect") if opts else None
        if go[0] == rs[0] and go[1] == rs[1] and expect in (None, go[0]):
            continue
        # The original deadlocks on some inputs; there is nothing to compare
        # the port against in that case.
        hung = go[2] == HUNG or "all goroutines are asleep - deadlock!" in go[2]
        if hung and rs[0] == 0 and rs[2] != HUNG:
            crashed.append(name)
            continue
        # The original either fails outright or, when other projects remain,
        # succeeds with the Bitbucket project skipped. Both are the request
        # failing; the port's run must have succeeded.
        if network_dependent(name, args) and rs[0] == 0 and (go[0] != 0 or "Skipping" in go[2]):
            offline.append(name)
            continue
        fails += 1
        print(f"FAIL {name}: {' '.join(args)}")
        print(f"  go exit={go[0]} rust exit={rs[0]}" + ("" if expect is None else f" expected exit={expect}"))
        if go[1] != rs[1]:
            diff = difflib.unified_diff(
                (go[1] or "<no file>").splitlines(),
                (rs[1] or "<no file>").splitlines(),
                "go",
                "rust",
                lineterm="",
                n=1,
            )
            print("\n".join("  " + line for line in list(diff)[:24]))
        if rs[0] != 0:
            print("  rust stderr:", rs[2].strip()[:400])
        if go[0] != 0 and go[2].strip():
            print("  go stderr:", go[2].strip().splitlines()[-1][:300])
    for name in crashed:
        print(f"SKIP {name}: the original deadlocks")
    for name in offline:
        print(f"NOTE {name}: the original could not reach bitbucket.org; not compared")
    if ENGINE == "cli" and not ONLY:
        for label, ok in allowed_execution_checks(scratch):
            print(("ok   " if ok else "FAIL ") + ALLOW + ": " + label)
            fails += 0 if ok else 1
    shutil.rmtree(scratch, ignore_errors=True)
    compared = len(cases) - len(crashed) - len(offline)
    if ENGINE != "library":
        print(f"engine: {ENGINE}")
    print(f"{compared - fails}/{compared} cases match ({len(crashed)} skipped: the original deadlocks)")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
