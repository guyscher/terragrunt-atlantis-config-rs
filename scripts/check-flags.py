#!/usr/bin/env python3
"""Compare the port with the original on flags that the main differential
suite does not cover: --exclude, and how a config that fails to evaluate
or that runs a command is handled.

    scripts/check-flags.py <upstream checkout> <original binary> <port binary>

The original runs with its library engine, which is the one this port
reproduces.
"""
import os
import subprocess
import sys
import tempfile

if len(sys.argv) != 4:
    sys.exit(__doc__)

TAC, GO, RS = (os.path.abspath(a) for a in sys.argv[1:])
CMD = os.path.join(TAC, "cmd")
ISSUES = os.path.join("..", "test_examples_issues", "depends_on_duplicate")
LIVE = os.path.join("..", "test_examples", "terragrunt-infrastructure-live-example")
CHAINED = os.path.join("..", "test_examples", "chained_dependencies")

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
]


def run(binary, args, extra_env=None, cwd=CMD):
    tmp = tempfile.mkdtemp()
    out = os.path.join(tmp, "atlantis.yaml")
    env = dict(os.environ, TERRAGRUNT_ATLANTIS_CONFIG_QUIET="1", **(extra_env or {}))
    extra = ["--engine", "library"] if binary == GO else []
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
