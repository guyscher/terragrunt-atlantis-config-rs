#!/usr/bin/env python3
"""Differential test against the original Go implementation
(github.com/dbccompany/terragrunt-atlantis-config, library engine).

Runs the Go binary and the Rust binary on the same cases and requires the
same exit status and a byte-identical output file.

    scripts/difftest.py <upstream checkout> <go binary> <rust binary> [filter]

Cases come from three places:
  * every `runTest` call in upstream's cmd/generate_test.go,
  * a flag matrix over every directory in upstream's test_examples/ and
    test_examples_issues/,
  * runs that start from an existing output file (the preserve-* flags).
"""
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


CASE_TIMEOUT = 60
HUNG = "<no answer within the time limit>"


def run(binary, args, old):
    tmp = tempfile.mkdtemp()
    out = os.path.join(tmp, "atlantis.yaml")
    if old is not None:
        with open(out, "w") as f:
            f.write(old)
    # The original runs with its library engine, which is the one this port
    # reproduces. ORIGINAL_ARGS overrides the extra flags given to it.
    extra = os.environ.get("ORIGINAL_ARGS", "--engine library").split() if binary == GO else []
    # A case takes well under a second. The original hangs on some inputs:
    # where the Go runtime notices, it aborts with a deadlock message; where
    # it does not (seen on Linux), only a timeout ends the run.
    try:
        proc = subprocess.run(
            [binary, "generate", "--output", out] + args + extra,
            cwd=CMD,
            capture_output=True,
            text=True,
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
        for name, args, old in cases:
            if any(os.path.isabs(a) or a == "." for a in args):
                continue
            if name in ORIGINAL_DEADLOCKS:
                continue
            fixed = [a[3:] if a.startswith("../test_examples") else a for a in args]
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
    if ONLY:
        cases = [c for c in cases if ONLY in c[0]]
    if os.environ.get("EMIT_INPUTS"):
        emit_inputs(cases, os.environ["EMIT_INPUTS"])
        return
    fails = 0
    crashed = []
    for name, args, old in cases:
        go = run(GO, args, old)
        rs = run(RS, args, old)
        if go[0] == rs[0] and go[1] == rs[1]:
            continue
        # The original deadlocks on some inputs; there is nothing to compare
        # the port against in that case.
        hung = go[2] == HUNG or "all goroutines are asleep - deadlock!" in go[2]
        if hung and rs[0] == 0 and rs[2] != HUNG:
            crashed.append(name)
            continue
        fails += 1
        print(f"FAIL {name}: {' '.join(args)}")
        print(f"  go exit={go[0]} rust exit={rs[0]}")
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
    compared = len(cases) - len(crashed)
    print(f"{compared - fails}/{compared} cases match ({len(crashed)} skipped: the original deadlocks)")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
