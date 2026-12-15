#!/usr/bin/env python3
"""Compare the port with the original on flags that the main differential
suite does not cover: --exclude, stacks, and how a config that fails to
evaluate or that runs a command is handled.

    scripts/check-flags.py <upstream checkout> <original binary> <port binary>

Both run with their library engine. scripts/difftest.py with ENGINE=cli
covers the cli engine.
"""
import os
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
import stack_cases  # noqa: E402

if len(sys.argv) != 4:
    sys.exit(__doc__)

TAC, GO, RS = (os.path.abspath(a) for a in sys.argv[1:])
CMD = os.path.join(TAC, "cmd")
ISSUES = os.path.join("..", "test_examples_issues", "depends_on_duplicate")
LIVE = os.path.join("..", "test_examples", "terragrunt-infrastructure-live-example")
CHAINED = os.path.join("..", "test_examples", "chained_dependencies")
STACKS_ON = ["--enable-stacks"]
STACKS_ORDERED = STACKS_ON + ["--execution-order-groups", "--depends-on", "--create-project-name"]
STACKS_DEFINED = STACKS_ON + ["--stack-definition-file", "atlantis-stacks.yaml"]


def example(name):
    return os.path.join("..", "test_examples", name)


def issue(name):
    return os.path.join("..", "test_examples_issues", name)


# The invocations of upstream's stack tests outside cmd/generate_test.go,
# every stack fixture with stacks enabled, and the stack flags.
STACK_FIXTURES = [
    ("local additions are folded into the stack (stack_local_additions_test.go)",
     STACKS_ON + ["--root", issue("stack_generated_units")]),
    ("a classic module under a nested stack (stack_nested_classic_test.go)",
     STACKS_ON + ["--root", issue("stack_nested_classic")]),
    ("catalog units without the flag (catalog_skip_test.go)",
     ["--root", issue("stack_catalog_units")]),
    ("catalog units with the flag", STACKS_ON + ["--root", issue("stack_catalog_units")]),
    ("no stacks in the repository (stacks_deprecation_test.go)",
     STACKS_ON + ["--root", example("basic_module")]),
    ("generated units, ordered", STACKS_ORDERED + ["--root", issue("stack_generated_units")]),
    ("nested classic, ordered", STACKS_ORDERED + ["--root", issue("stack_nested_classic")]),
    ("catalog units, ordered", STACKS_ORDERED + ["--root", issue("stack_catalog_units")]),
    ("generated units, names and workspaces",
     STACKS_ON + ["--root", issue("stack_generated_units"), "--create-project-name",
                  "--create-workspace", "--autoplan"]),
    ("nested classic, without cascading",
     STACKS_ON + ["--root", issue("stack_nested_classic"), "--cascade-dependencies=false"]),
    ("definition file", STACKS_DEFINED + ["--root", example("stacks_basic")]),
    ("definition file, ordered",
     STACKS_DEFINED + STACKS_ORDERED[1:] + ["--root", example("stacks_basic")]),
    ("definition file, absolute path",
     STACKS_ON + ["--stack-definition-file",
                  os.path.join(TAC, "test_examples", "stacks_basic", "atlantis-stacks.yaml"),
                  "--create-project-name", "--root", example("stacks_basic")]),
    ("definition file that does not exist",
     STACKS_ON + ["--stack-definition-file", "missing.yaml", "--root", example("stacks_basic")]),
    ("definition file without --enable-stacks",
     ["--stack-definition-file", "atlantis-stacks.yaml", "--root", example("stacks_basic")]),
    ("definition file, its workflow over --stack-workflow and --workflow",
     STACKS_DEFINED + ["--stack-workflow", "sw", "--workflow", "w", "--create-workspace",
                       "--root", example("stacks_basic")]),
    ("definition file with patterns", STACKS_DEFINED + ["--root", example("stacks_with_patterns")]),
    ("definition file with patterns, ordered",
     STACKS_DEFINED + STACKS_ORDERED[1:] + ["--root", example("stacks_with_patterns")]),
    ("definition file with patterns, flag defaults",
     STACKS_DEFINED + ["--stack-workflow", "sw", "--autoplan", "--terraform-version", "1.2.3",
                       "--apply-requirements", "approved", "--create-workspace",
                       "--root", example("stacks_with_patterns")]),
    ("--stack-workflow",
     STACKS_ON + ["--stack-workflow", "sw", "--root", example("stacks_hcl_example")]),
    ("--stack-workflow over --workflow",
     STACKS_ON + ["--stack-workflow", "sw", "--workflow", "w",
                  "--root", example("stacks_hcl_example")]),
    ("--workflow alone applies to stacks",
     STACKS_ON + ["--workflow", "w", "--root", example("stacks_hcl_example")]),
    ("--stack-workflow without --enable-stacks",
     ["--stack-workflow", "sw", "--root", example("stacks_hcl_example")]),
    ("--enable-stacks=false", ["--enable-stacks=false", "--root", example("stacks_hcl_example")]),
    ("--enable-stacks=true", ["--enable-stacks=true", "--root", example("stacks_nested")]),
    ("nested stacks, ordered", STACKS_ORDERED + ["--root", example("stacks_nested")]),
    ("local units, ordered", STACKS_ORDERED + ["--root", example("stacks_local_units")]),
    ("local units, filtered to the stack",
     STACKS_ON + ["--filter", os.path.join(example("stacks_local_units"), "stack"),
                  "--root", example("stacks_local_units")]),
    ("an example without stacks, ordered", STACKS_ORDERED + ["--root", CHAINED]),
]

# (name, args)
SAME_OUTPUT = [
    ("exclude a directory", ["--exclude", "dep", "--root", ISSUES]),
    ("exclude composes with filter", ["--filter", ISSUES, "--exclude", "app", "--root", ISSUES]),
    ("exclude with **", ["--exclude", "**/prod", "--root", LIVE]),
    ("exclude with *", ["--exclude", "non-prod/*/qa", "--root", LIVE]),
    ("exclude a path relative to the current directory",
     ["--exclude", "./" + os.path.join(CHAINED, "dependency"), "--root", CHAINED]),
    ("exclude several", ["--exclude", "prod,non-prod/us-east-1/stage", "--root", LIVE]),
    ("terraform distribution flag",
     ["--terraform-distribution", "tofu", "--root", LIVE]),
    ("terraform distribution local",
     ["--root", os.path.join("..", "test_examples_issues", "terraform_distribution")]),
    ("terraform distribution local over flag",
     ["--terraform-distribution", "terraform",
      "--root", os.path.join("..", "test_examples_issues", "terraform_distribution")]),
    (".terraform-version file",
     ["--root", os.path.join("..", "test_examples_issues", "terraform_version_file")]),
    (".terraform-version file with a flag default",
     ["--terraform-version", "0.9.9",
      "--root", os.path.join("..", "test_examples_issues", "terraform_version_file")]),
    ("delete source branch on merge", ["--delete-source-branch-on-merge", "--root", CHAINED]),
    ("engine library named explicitly", ["--engine", "library", "--root", CHAINED]),
    ("exclude with ordering",
     ["--exclude", "dependency", "--root", CHAINED, "--execution-order-groups",
      "--depends-on", "--create-project-name"]),
] + [("stacks: " + name, args) for name, args in STACK_FIXTURES]


def run(binary, args, extra_env=None, cwd=CMD, old=None):
    tmp = tempfile.mkdtemp()
    out = os.path.join(tmp, "atlantis.yaml")
    if old is not None:
        write(out, old)
    env = dict(os.environ, TERRAGRUNT_ATLANTIS_CONFIG_QUIET="1", **(extra_env or {}))
    # Without it both would pick the cli engine where terragrunt is installed.
    extra = [] if "--engine" in args else ["--engine", "library"]
    proc = subprocess.run([binary, "generate", "--output", out] + args + extra,
                          cwd=cwd, capture_output=True, text=True, env=env, timeout=300)
    content = open(out).read() if os.path.exists(out) else None
    return proc.returncode, content, proc.stderr


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def scratch_repo(leaves):
    """A small repository: {relative dir: terragrunt.hcl text}."""
    root = tempfile.mkdtemp()
    subprocess.run(["git", "init", "-q", root], check=True)
    for rel, text in leaves.items():
        write(os.path.join(root, rel, "terragrunt.hcl"), text)
    return root


def scratch_tree(files):
    """A repository from {relative path: text, or None for a directory}."""
    root = os.path.realpath(tempfile.mkdtemp())
    subprocess.run(["git", "init", "-q", root], check=True)
    for rel, text in files.items():
        if text is None:
            os.makedirs(os.path.join(root, rel), exist_ok=True)
        else:
            write(os.path.join(root, rel), text.replace("@ROOT@", root))
    return root


GOOD = 'terraform {\n  source = "git::git@github.com:example/modules.git//x"\n}\n'
BROKEN = GOOD + 'locals {\n  x = file("does-not-exist.txt")\n}\n'


def main():
    fails = 0

    def check(name, ok, detail=""):
        nonlocal fails
        print(("ok   " if ok else "FAIL ") + name + (f": {detail}" if detail and not ok else ""))
        fails += 0 if ok else 1

    for name, args in SAME_OUTPUT:
        go, rs = run(GO, args), run(RS, args)
        same = (go[0] == 0) == (rs[0] == 0) and go[1] == rs[1]
        check(name, same, f"original exit={go[0]} port exit={rs[0]}")

    # Stacks, in repositories made for the purpose (see stack_cases.py).
    for name, files, args, cwd, old in stack_cases.CASES:
        repo = scratch_tree(files)
        args = ["--root", repo] + [a.replace("@ROOT@", repo) for a in args]
        where = os.path.join(repo, cwd)
        go, rs = run(GO, args, cwd=where, old=old), run(RS, args, cwd=where, old=old)
        same = (go[0] == 0) == (rs[0] == 0) and go[1] == rs[1]
        check(f"stacks: {name}", same,
              f"{' '.join(args)}\noriginal exit={go[0]} port exit={rs[0]}\n{go[1]}\n---\n{rs[1]}")

    # --filter-git: only projects whose watched files changed since a ref.
    repo = scratch_repo({"a": GOOD, "b": GOOD, "c/deep": GOOD})
    git = lambda *args: subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
        cwd=repo, check=True, capture_output=True)
    git("add", "-A")
    git("commit", "-q", "-m", "base")
    git("tag", "base")
    write(os.path.join(repo, "b", "extra.tf"), "# changed\n")
    git("add", "-A")
    git("commit", "-q", "-m", "change b")
    write(os.path.join(repo, "c", "deep", "terragrunt.hcl"), GOOD + "# edited, not committed\n")
    for label, args in [
        ("committed and uncommitted changes", ["--filter-git", "base"]),
        ("with project names", ["--filter-git", "base", "--create-project-name"]),
        ("nothing changed since HEAD~0 except the worktree", ["--filter-git", "HEAD"]),
    ]:
        go = run(GO, ["--root", repo] + args, cwd=repo)
        rs = run(RS, ["--root", repo] + args, cwd=repo)
        check(f"filter-git: {label}",
              go[0] == 0 and rs[0] == 0 and go[1] == rs[1],
              f"original exit={go[0]} port exit={rs[0]}\n{go[1]}\n---\n{rs[1]}")
    go = run(GO, ["--root", repo, "--filter-git", "no-such-ref"], cwd=repo)
    rs = run(RS, ["--root", repo, "--filter-git", "no-such-ref"], cwd=repo)
    check("filter-git: an unknown ref is an error", go[0] != 0 and rs[0] != 0,
          f"original exit={go[0]} port exit={rs[0]}")

    # A filter that matches nothing: an error in both, and in the port a
    # warning with --allow-unmatched-filters (which the original lacks).
    repo = scratch_repo({"good": GOOD})
    args = ["--root", repo, "--filter", "no-such-dir", "--filter", "good"]
    go, rs = run(GO, args, cwd=repo), run(RS, args, cwd=repo)
    check("unmatched filter: an error by default", go[0] != 0 and rs[0] != 0
          and "matched no directories" in go[2] and "matched no directories" in rs[2],
          f"original exit={go[0]} port exit={rs[0]}\n{go[2]}\n---\n{rs[2]}")
    allowed = run(RS, args + ["--allow-unmatched-filters"], cwd=repo)
    only = run(RS, ["--root", repo, "--filter", "good"], cwd=repo)
    check("unmatched filter: a warning with --allow-unmatched-filters",
          allowed[0] == 0 and only[0] == 0 and allowed[1] == only[1]
          and "no-such-dir" in allowed[2] and "level=warning" in allowed[2],
          f"exit={allowed[0]}\n{allowed[2]}\n{allowed[1]}\n---\n{only[1]}")

    # One config that cannot be evaluated is skipped; the rest are kept.
    repo = scratch_repo({"good": GOOD, "broken": BROKEN})
    go, rs = run(GO, ["--root", repo], cwd=repo), run(RS, ["--root", repo], cwd=repo)
    check("a failing config is skipped, same output as the original",
          go[0] == 0 and rs[0] == 0 and go[1] == rs[1],
          f"original exit={go[0]} port exit={rs[0]}")
    check("the port warns about the skipped config", "Skipping" in rs[2], rs[2][:200])

    # Every config failing is an error in both.
    repo = scratch_repo({"broken": BROKEN})
    go, rs = run(GO, ["--root", repo], cwd=repo), run(RS, ["--root", repo], cwd=repo)
    check("all configs failing is an error", go[0] != 0 and rs[0] != 0,
          f"original exit={go[0]} port exit={rs[0]}")

    # Commands in configs. Neither binary is ever run here with execution
    # allowed on the original; the command writes a marker file if it runs.
    marker = os.path.join(tempfile.mkdtemp(), "ran")
    cmd_leaf = GOOD + f'locals {{\n  x = run_cmd("touch", "{marker}")\n}}\n'
    repo = scratch_repo({"good": GOOD, "cmd": cmd_leaf})
    go, rs = run(GO, ["--root", repo], cwd=repo), run(RS, ["--root", repo], cwd=repo)
    check("a config that needs run_cmd is skipped, same output as the original",
          go[0] == 0 and rs[0] == 0 and go[1] == rs[1],
          f"original exit={go[0]} port exit={rs[0]}")
    check("run_cmd did not run", not os.path.exists(marker))
    check("the warning names the flag",
          "Skipping" in rs[2] and "--allow-config-command-execution" in rs[2], rs[2][:200])

    # A command in a place the generator does not read (environment
    # variables for the plan) is never reached: the project is generated.
    env_leaf = (
        'terraform {\n  source = "git::git@github.com:example/modules.git//x"\n\n'
        '  extra_arguments "env" {\n    commands = ["plan"]\n'
        f'    env_vars = {{\n      TOKEN = run_cmd("touch", "{marker}")\n    }}\n  }}\n}}\n'
    )
    repo3 = scratch_repo({"env": env_leaf})
    rs = run(RS, ["--root", repo3], cwd=repo3)
    check("run_cmd in env_vars does not block the project",
          rs[0] == 0 and rs[1] is not None and "dir: env" in rs[1] and "Skipping" not in rs[2],
          f"exit={rs[0]} {rs[2][:200]}")
    check("run_cmd in env_vars did not run", not os.path.exists(marker))

    guarded = GOOD + f'locals {{\n  x = try(run_cmd("touch", "{marker}"), "fallback")\n}}\n'
    repo2 = scratch_repo({"guarded": guarded})
    rs = run(RS, ["--root", repo2], cwd=repo2)
    check("try() around run_cmd falls back without running it",
          rs[0] == 0 and not os.path.exists(marker), f"exit={rs[0]}")
    rs = run(RS, ["--root", repo, "--allow-config-command-execution"], cwd=repo)
    check("run_cmd runs with --allow-config-command-execution",
          rs[0] == 0 and os.path.exists(marker) and "dir: cmd" in (rs[1] or ""),
          f"exit={rs[0]} {rs[2][:200]}")

    print(f"{'FAILED' if fails else 'all checks passed'}")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
