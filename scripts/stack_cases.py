"""Scratch repositories for the stacks checks of check-flags.py.

CASES is a list of (name, files, args, cwd, old config):
  * files maps a path in the repository to its text (None for an empty
    directory); "@ROOT@" in a text or an argument is the repository's
    absolute path,
  * cwd is the directory to run in, relative to the repository,
  * old config, when not None, is written to the output file first.

Every case is a run of the original and of the port that must give the same
output. Where two projects share a directory and there are more than twelve
projects, the original's output depends on the order its goroutines finish
in, so those cases run with one executor (SEQ).
"""
import json

REMOTE = 'terraform {\n  source = "git::git@github.com:example/modules.git//x"\n}\n'
LOCAL = 'terraform {\n  source = "."\n}\n'
ON = ["--enable-stacks"]
ORDERED = ON + ["--execution-order-groups", "--depends-on", "--create-project-name", "--autoplan"]
NO_CASCADE = ON + ["--cascade-dependencies=false"]
DEFINED = ON + ["--stack-definition-file", "stacks.yaml"]
SEQ = ["--num-executors", "1"]

CASES = []


def unit(name, source, path, extra=""):
    """A unit block. `source` and `path` are HCL expressions, or None."""
    text = 'unit "%s" {\n' % name
    if source is not None:
        text += "  source = %s\n" % source
    if path is not None:
        text += "  path = %s\n" % path
    return text + extra + "}\n"


def dep(name, path):
    return 'dependency "%s" {\n  config_path = %s\n}\n' % (name, path)


def inc(name, path):
    return 'include "%s" {\n  path = %s\n}\n' % (name, path)


def add(name, files, variants, cwd=".", old=None):
    for i, args in enumerate(variants):
        CASES.append((f"{name} #{i}", files, args, cwd, old))


# ---------------------------------------------------------------------------
# How the attributes of a stack file are evaluated
# ---------------------------------------------------------------------------

STACK = "live/prod/terragrunt.stack.hcl"
UNITS = {"units/vpc/terragrunt.hcl": REMOTE, "other/terragrunt.hcl": REMOTE}


def one_unit(source):
    return unit("vpc", source, '"vpc"')


for label, text, more in [
    ("a literal source", one_unit('"../../units/vpc"'), {}),
    ("get_repo_root", one_unit('"${get_repo_root()}/units/vpc"'), {}),
    ("get_terragrunt_dir is not the stack's directory",
     one_unit('"${get_terragrunt_dir()}/../../units/vpc"'), {}),
    ("find_in_parent_folders starts at the current directory",
     one_unit('"${dirname(find_in_parent_folders("marker.hcl"))}/units/vpc"'), {"marker.hcl": ""}),
    ("a local makes the whole file literal",
     'locals {\n  u = "../../units/vpc"\n}\n' + one_unit("local.u"), {}),
    ("a locals block that is not used",
     'locals {\n  u = "../../units/vpc"\n}\n' + one_unit('"../../units/vpc"'), {}),
    ("values are not available",
     one_unit("values.u"), {"live/prod/terragrunt.values.hcl": 'u = "../../units/vpc"\n'}),
    ("get_path_from_repo_root",
     one_unit('"../../units/${get_path_from_repo_root() == "live/prod" ? "vpc" : "nope"}"'), {}),
    ("a number as a path",
     unit("vpc", '"../../units/vpc"', "5"), {"live/prod/5/terragrunt.hcl": REMOTE}),
    ("get_env with a default", one_unit('"../../units/${get_env("NOPE_X", "vpc")}"'), {}),
    ("get_original_terragrunt_dir",
     one_unit('"${get_original_terragrunt_dir()}/../../units/vpc"'), {}),
    ("path_relative_to_include",
     one_unit('"../../units/${path_relative_to_include() == "." ? "vpc" : "nope"}"'), {}),
]:
    add(f"stack file: {label}", dict(UNITS, **{STACK: text}, **more), [ON])

add("stack file: find_in_parent_folders from a subdirectory",
    dict(UNITS, **{
        STACK: one_unit('"${dirname(find_in_parent_folders("marker.hcl"))}/units/vpc"'),
        "marker.hcl": "",
        "live/prod/x/y": None,
    }), [ON], cwd="live/prod/x/y")

CWD_FUNCTIONS = {
    "units/vpc/terragrunt.hcl": REMOTE,
    "x/units/vpc/terragrunt.hcl": REMOTE,
    "x/y/units/vpc/terragrunt.hcl": REMOTE,
    STACK: unit("a", '"${get_terragrunt_dir()}/units/vpc"', '"a"')
    + unit("f", 'file("note.txt")', '"f"'),
    "live/prod/note.txt": "../../x/units/vpc",
    "x/y/z": None,
}
add("stack file: functions and the current directory", CWD_FUNCTIONS, [ON], cwd="x/y")
add("stack file: functions and the current directory, at the root", CWD_FUNCTIONS, [ON])

add("stack file: comments, heredocs and nested values", {
    "live/terragrunt.stack.hcl":
        '# comment\n/* block */\nlocals {\n  a = 1\n}\n'
        'unit "a" {\n  source = <<EOT\n../cat/a\nEOT\n  path = "a" // trailing\n}\n'
        'unit "b" {\n  source = trimspace(<<-EOT\n    ../cat/b\n  EOT\n  )\n  path = "${"b"}"\n'
        '  values = {\n    x = [1, 2]\n  }\n}\n',
    "cat/a/terragrunt.hcl": REMOTE,
    "cat/b/terragrunt.hcl": REMOTE,
}, [ON])

MALFORMED = {
    "one/terragrunt.stack.hcl": 'unit {\n  source = "../cat/a"\n  path = "a"\n}\n',
    "two/terragrunt.stack.hcl": 'unit "a" {\n  source = \n',
    "three/terragrunt.stack.hcl": 'unit "a" "b" {\n  source = "../cat/a"\n  path = "a"\n}\n',
    "four/terragrunt.stack.hcl": unit("a", '["../cat/a"]', '"a"') + unit("b", '"../cat/b"', '"b"'),
    "five/terragrunt.stack.hcl": unit("a", "null", '"a"') + unit("b", '"../cat/b"', "true"),
    "six/terragrunt.stack.hcl": "",
    "seven/terragrunt.stack.hcl":
        'unit "a" {\n  source = "../cat/a"\n  path = "a"\n  inner {\n  }\n}\n'
        'locals {\n  x = 1\n}\nunit "b" {\n  source = local.x\n}\n',
    "cat/a/terragrunt.hcl": REMOTE,
    "cat/b/terragrunt.hcl": REMOTE,
    "five/true/terragrunt.hcl": REMOTE,
}
MALFORMED.update({f"{d}/a/terragrunt.hcl": REMOTE
                  for d in ["one", "two", "three", "four", "five", "six", "seven"]})
add("stack file: malformed and partly evaluable files", MALFORMED, [ON, ORDERED])

add("stack file: empty and dotted paths", {
    "live/terragrunt.stack.hcl":
        unit("a", '""', '"."') + unit("b", '"../cat/./b/"', '"./x/../b/"') + unit("c", '"."', '""'),
    "live/terragrunt.hcl": REMOTE + dep("o", '"../other"'),
    "cat/b/terragrunt.hcl": REMOTE + dep("o", '"../../o2"'),
    "other/terragrunt.hcl": REMOTE,
    "o2/terragrunt.hcl": REMOTE,
}, [ON, ON + ["--execution-order-groups", "--depends-on", "--create-project-name"]])

# ---------------------------------------------------------------------------
# What the units of a stack watch
# ---------------------------------------------------------------------------

add("units: include chain, external dependency, cascade", {
    "cloud.hcl": "locals {}\n",
    "stack/prod/terragrunt.stack.hcl": unit("worker", '"../catalog/worker"', '"worker"'),
    "stack/catalog/worker/terragrunt.hcl":
        inc("cloud", 'find_in_parent_folders("cloud.hcl")') + dep("shared", '"../../../shared"') + REMOTE,
    "shared/terragrunt.hcl": LOCAL + dep("deeper", '"../deeper"'),
    "shared/main.tf": "",
    "deeper/terragrunt.hcl": REMOTE,
    "consumer/terragrunt.hcl": REMOTE + dep("s", '"../shared"'),
}, [ON, ORDERED, NO_CASCADE])

add("units: evaluated where they will be generated", {
    "stack/cloud.hcl": "locals {}\n",
    "stack/prod/terragrunt.stack.hcl":
        unit("peering", '"../../catalog/peering"', '"peering"')
        + unit("main", '"../../catalog/main"', '"main"'),
    "catalog/peering/terragrunt.hcl":
        inc("cloud", 'find_in_parent_folders("cloud.hcl")') + dep("vpc", '"../main"')
        + dep("other", '"../../outside/resolver"')
        + 'locals {}\nterraform {\n  source = "${get_repo_root()}/modules/routing"\n}\n',
    "catalog/main/terragrunt.hcl": REMOTE,
    "modules/routing/main.tf": "",
    "stack/outside/resolver/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

add("units: a terraform block with nested blocks, an unlabelled include", {
    "root.hcl": "locals {}\n",
    "live/terragrunt.stack.hcl":
        unit("a", '"../cat/a"', '"a"') + unit("b", '"../cat/b"', '"b"') + unit("c", '"../cat/c"', '"c"'),
    "cat/a/terragrunt.hcl":
        'terraform {\n  source = "../../modules/m"\n  extra_arguments "x" {\n    commands = ["plan"]\n  }\n}\n'
        + dep("ext", '"../../ext"'),
    "cat/b/terragrunt.hcl":
        'include {\n  path = find_in_parent_folders("root.hcl")\n}\n' + dep("ext2", '"../../ext2"')
        + 'terraform {\n  source = "../../modules/m"\n}\n',
    "cat/c/terragrunt.hcl":
        inc("root", 'find_in_parent_folders("root.hcl")') + 'terraform {\n  source = "../../modules/m"\n}\n',
    "modules/m/main.tf": "",
    "ext/terragrunt.hcl": REMOTE,
    "ext2/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

add("units: includes are followed, in block order", {
    "root.hcl":
        inc("more", '"${get_repo_root()}/more.hcl"') + dep("x", '"${get_repo_root()}/x"')
        + 'terraform {\n  source = "${get_repo_root()}/modules/m"\n}\n',
    "more.hcl": dep("y", '"../../y"'),
    "live/prod/terragrunt.stack.hcl": unit("a", '"../../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl":
        dep("first", '"../../../first"') + inc("root", 'find_in_parent_folders("root.hcl")')
        + dep("last", '"../../../last"'),
    "modules/m/main.tf": "",
    "x/terragrunt.hcl": REMOTE,
    "y/terragrunt.hcl": REMOTE,
    "first/terragrunt.hcl": REMOTE,
    "last/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

add("units: which attributes can be evaluated", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl":
        'locals {\n  base = "../.."\n}\n' + dep("l", '"${local.base}/viaLocal"')
        + dep("lit", '"../../lit"') + dep("num", "5") + dep("fn", 'format("../../%s", "viaFn")')
        + dep("abs", '"${get_terragrunt_dir()}/../../viaTgDir"')
        + dep("pfr", '"../../${get_path_from_repo_root()}"') + REMOTE,
    "viaLocal/terragrunt.hcl": REMOTE,
    "lit/terragrunt.hcl": REMOTE,
    "viaFn/terragrunt.hcl": REMOTE,
    "viaTgDir/terragrunt.hcl": REMOTE,
    "live/a/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

add("units: read where generated if present, else from the source", {
    "live/terragrunt.stack.hcl":
        unit("a", '"../cat/a"', '"a"') + unit("b", '"../cat/b"', '"b"')
        + unit("nosrc", None, '"nosrc"') + unit("nopath", '"../cat/a"', None),
    "cat/a/terragrunt.hcl": dep("x", '"../../fromcatalog"') + REMOTE,
    "live/a/terragrunt.hcl": dep("x", '"../../fromlive"') + REMOTE,
    "cat/b/terragrunt.hcl": dep("x", '"../a"') + dep("y", '"../../fromb"') + REMOTE,
    "live/nosrc/terragrunt.hcl": dep("x", '"../../fromnosrc"') + REMOTE,
    "fromcatalog/terragrunt.hcl": REMOTE,
    "fromlive/terragrunt.hcl": REMOTE,
    "fromb/terragrunt.hcl": REMOTE,
    "fromnosrc/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

CLASSIC = {
    "root.hcl": 'locals {\n  extra_atlantis_dependencies = ["common.yaml"]\n}\n',
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl": REMOTE,
    "live/classic/terragrunt.hcl":
        inc("root", 'find_in_parent_folders("root.hcl")') + dep("d", '"../../shared"')
        + 'terraform {\n  source = "../../modules/m"\n}\n',
    "live/deep/er/terragrunt.hcl":
        dep("d", '"../../../shared2"') + dep("sib", '"../../classic"') + REMOTE,
    "shared/terragrunt.hcl":
        inc("root", 'find_in_parent_folders("root.hcl")') + REMOTE + dep("deeper", '"../deeper"'),
    "shared2/terragrunt.hcl":
        inc("root", 'find_in_parent_folders("root.hcl")') + 'terraform {\n  source = "../modules/m"\n}\n',
    "deeper/terragrunt.hcl": REMOTE,
    "modules/m/main.tf": 'module "n" {\n  source = "../n"\n}\n',
    "modules/n/main.tf": "",
    "outside/terragrunt.hcl": REMOTE + dep("in", '"../live/classic"'),
}
add("units: classic modules in the stack's directory", CLASSIC, [
    ON, ORDERED, NO_CASCADE, ON + ["--ignore-dependency-blocks"],
    ORDERED + ["--ignore-dependency-blocks"],
])

add("units: values of the generated directory", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl": dep("v", "values.where") + REMOTE,
    "live/a/terragrunt.values.hcl": 'where = "../../target"\n',
    "cat/a/terragrunt.values.hcl": 'where = "../../wrong"\n',
    "target/terragrunt.hcl": REMOTE,
    "wrong/terragrunt.hcl": REMOTE,
}, [ON, ORDERED])

add("units: dependencies without a config, on a file, on an absolute path", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl":
        REMOTE + dep("nofile", '"../../empty"') + dep("js", '"../../js"')
        + dep("ab", '"${get_repo_root()}/absdep"') + dep("file", '"../../other/terragrunt.hcl"'),
    "empty/readme": "",
    "js/terragrunt.hcl.json":
        json.dumps({"terraform": {"source": "git::git@github.com:example/modules.git//x"}}),
    "absdep/terragrunt.hcl": REMOTE + dep("o", '"../other"'),
    "other/terragrunt.hcl": REMOTE,
}, [ON, ON + ["--execution-order-groups", "--depends-on", "--create-project-name"]])

add("units: a dependency that cannot be evaluated, and a parent", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl": REMOTE + dep("b", '"../../broken"') + dep("p", '"../../parent"'),
    "broken/terragrunt.hcl": REMOTE + 'locals {\n  x = file("nope.txt")\n}\n',
    "parent/terragrunt.hcl": "locals {\n  y = 1\n}\n",
}, [ON])

add("units: configs in JSON syntax are not units", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "cat/a/terragrunt.hcl.json":
        json.dumps({"terraform": {"source": "git::git@github.com:example/modules.git//x"}}),
    "live/b/terragrunt.hcl.json":
        json.dumps({"terraform": {"source": "git::git@github.com:example/modules.git//x"}}),
}, [ON])

# ---------------------------------------------------------------------------
# Which configs a stack owns
# ---------------------------------------------------------------------------

add("ownership: a stack file at the root owns the root alone", {
    "terragrunt.stack.hcl": unit("a", '"./cat/a"', '"a"'),
    "terragrunt.hcl": REMOTE,
    "cat/a/terragrunt.hcl": REMOTE,
    "a/terragrunt.hcl": REMOTE + dep("o", '"../other"'),
    "other/terragrunt.hcl": REMOTE,
    "third/terragrunt.hcl": REMOTE + dep("o", '"../a"'),
}, [ON, ORDERED, NO_CASCADE])

add("ownership: nested stacks, reusable stacks, units outside the stack", {
    "live/terragrunt.stack.hcl":
        unit("a", '"../cat/a"', '"../elsewhere/a"')
        + 'stack "n" {\n  source = "../cat/stk"\n  path = "n"\n}\n'
        + unit("abs", '"@ROOT@/cat/z"', '"/absunit"'),
    "cat/stk/terragrunt.stack.hcl": unit("z", '"../z"', '"z"'),
    "cat/z/terragrunt.hcl": REMOTE,
    "cat/a/terragrunt.hcl": REMOTE + dep("x", '"../x"'),
    "elsewhere/a/terragrunt.hcl": REMOTE,
    "elsewhere/x/terragrunt.hcl": REMOTE,
    "live/inner/terragrunt.stack.hcl": unit("i", '"../../cat/a"', '"i"'),
    "live/inner/i/terragrunt.hcl": REMOTE,
    "live/absunit/terragrunt.hcl": REMOTE,
    "live/n/z/terragrunt.hcl": REMOTE + dep("far", '"../../../far"'),
    "far/terragrunt.hcl": REMOTE,
}, [ON, ORDERED, NO_CASCADE])

add("ownership: generated directories, filters, project files", {
    "live/terragrunt.stack.hcl": unit("a", '"../cat/a"', '"a"'),
    "live/.terragrunt-stack/a/terragrunt.hcl": REMOTE + dep("x", '"../../../x"'),
    "cat/a/terragrunt.hcl": REMOTE,
    "x/terragrunt.hcl": REMOTE,
    "plain/.terragrunt-stack/u/terragrunt.hcl": REMOTE,
    "plain/.terragrunt-stack/root.hcl": "",
    "plain/root.hcl": "",
    "plain/m/terragrunt.hcl": inc("root", 'find_in_parent_folders("root.hcl")') + REMOTE,
}, [
    ON,
    [],
    ON + ["--filter", "@ROOT@/plain"],
    ON + ["--filter", "@ROOT@/plain/.terragrunt-stack"],
    ON + ["--filter", "@ROOT@/live"],
    ON + ["--project-hcl-files", "root.hcl"],
    ON + ["--project-hcl-files", "root.hcl", "--create-hcl-project-childs"],
])

add("ownership: two stacks, one catalog, names that need cleaning", {
    "live/prod-1/terragrunt.stack.hcl": unit("a", '"../../cat/a"', '"a"'),
    "live/prod.2/terragrunt.stack.hcl":
        unit("a", '"../../cat/a"', '"a"') + unit("x", '"../prod-1/extra"', '"x"'),
    "live/prod-1/extra/terragrunt.hcl": REMOTE,
    "cat/a/terragrunt.hcl": REMOTE + dep("s", '"../../prod-1/extra"'),
}, [
    ON + ["--create-project-name", "--create-workspace"],
    ON + ["--execution-order-groups", "--depends-on", "--create-project-name"],
])

# ---------------------------------------------------------------------------
# Flags and stack projects
# ---------------------------------------------------------------------------

FLAGS = {
    "live/prod/terragrunt.stack.hcl": unit("a", '"../../cat/a"', '"a"'),
    "live/.terraform-version": "1.9.8\n",
    "cat/a/terragrunt.hcl": REMOTE,
    "m/terragrunt.hcl": REMOTE,
}
add("flags: versions, workflows, names", FLAGS, [
    ON + ["--terraform-version", "1.0.0", "--workflow", "wf", "--create-project-name",
          "--create-workspace", "--apply-requirements", "approved",
          "--terraform-distribution", "tofu"],
    ON + ["--workflow", "wf", "--stack-workflow", "swf", "--autoplan"],
    ON + ["--stack-workflow", "swf", "--parallel=false", "--automerge"],
    ["--stack-workflow", "swf", "--stack-definition-file", "nope.yaml"],
])

OLD_CONFIG = """automerge: false
parallel_apply: true
parallel_plan: true
projects:
- autoplan:
    enabled: false
    when_modified:
    - old
  dir: live/prod
  workflow: old
- autoplan:
    enabled: false
    when_modified:
    - old
  dir: gone
version: 3
"""
add("flags: an old config with the stack's project", FLAGS,
    [ON + ["--preserve-projects"], ON], old=OLD_CONFIG)

add("flags: ordering between stacks and projects", {
    "live/prod/terragrunt.stack.hcl": unit("a", '"../../cat/a"', '"a"'),
    "live/prod/terragrunt.hcl":
        REMOTE + 'locals {\n  b = "../.."\n}\n' + dep("viaLocal", '"${local.b}/hidden"')
        + dep("vis", '"../../visible"'),
    "cat/a/terragrunt.hcl": REMOTE + dep("ext", '"../../../ext"'),
    "ext/terragrunt.hcl": REMOTE,
    "hidden/terragrunt.hcl": REMOTE,
    "visible/terragrunt.hcl": REMOTE,
    "user/terragrunt.hcl": REMOTE + dep("s", '"../live/prod"'),
    "user2/terragrunt.hcl": REMOTE + dep("s", '"../user"'),
}, [
    ORDERED,
    ON,
    ORDERED + ["--cascade-dependencies=false"],
    ON + ["--depends-on", "--create-project-name"],
    ON + ["--execution-order-groups"],
])

# ---------------------------------------------------------------------------
# The definition file
# ---------------------------------------------------------------------------

TREE = {
    "environments/production/app/terragrunt.hcl": REMOTE + dep("v", '"../../../shared/vpc"'),
    "environments/production/db/terragrunt.hcl": REMOTE,
    "environments/staging/app/terragrunt.hcl": REMOTE,
    "environments/dev/app/terragrunt.hcl": REMOTE,
    "shared/vpc/terragrunt.hcl": REMOTE,
    "shared/dns/terragrunt.hcl": REMOTE,
    "shared/root.hcl": "",
    "apps/a/terragrunt.hcl": REMOTE,
    "apps/a/nested/terragrunt.hcl": REMOTE,
    "apps/b/terragrunt.hcl": REMOTE + dep("a", '"../a"'),
    "lone/terragrunt.hcl": REMOTE,
    "terragrunt.hcl": REMOTE,
    "environments/.terraform-version": "1.2.3\n",
}


def defined(name, definition, variants, files=TREE):
    add(f"definition file: {name}", dict(files, **{"stacks.yaml": definition}), variants)


defined("patterns and atlantis settings", """version: 1
stacks:
  - name: prod
    description: production
    include: ["environments/production/**"]
    atlantis:
      workflow: prodwf
      autoplan: true
      apply_requirements: [approved, mergeable]
      execution_order_group: 2
      workspace: prodws
      terraform_version: 1.5.7
  - name: non prod/all
    include: ["environments/**"]
    exclude: ["environments/production/**", "environments/dev/*"]
    depends_on: [shared]
  - name: shared
    modules: [shared/vpc, shared/dns]
    atlantis:
      autoplan: false
""", [
    DEFINED,
    DEFINED + ORDERED[1:],
    DEFINED + ["--workflow", "wf", "--stack-workflow", "swf", "--create-workspace",
               "--create-project-name", "--terraform-version", "0.1.2",
               "--apply-requirements", "approved"],
    DEFINED + ["--workflow", "wf"],
    DEFINED + ["--autoplan"],
])

defined("how modules are written", """version: 1
stacks:
  - name: a
    modules: [./apps/a]
  - name: b
    modules: [apps/b/, apps/a/terragrunt.hcl]
  - name: c
    modules: ["@ROOT@/lone", shared]
  - name: d
    modules: ["."]
  - name: e
    include: ["*"]
  - name: f
    include: ["apps/?", "shared/[u-w]*", "[", "environments/*/app"]
    exclude: ["apps/[^a]"]
""", [DEFINED + SEQ, DEFINED + ["--create-project-name", "--depends-on"] + SEQ])

defined("double stars", """version: 1
stacks:
  - name: s1
    include: ["**/app"]
  - name: s2
    include: ["apps/**/nested"]
  - name: s3
    include: ["**"]
    exclude: ["**/db", "shared/**", "environments/**/app"]
  - name: s4
    include: ["environments/**/production/**"]
  - name: s5
    exclude: ["**"]
    modules: [lone]
""", [DEFINED + SEQ])

defined("dependencies between stacks", """version: 1
stacks:
  - name: base
    modules: [shared/vpc]
  - name: mid
    modules: [apps/a]
    depends_on: [base, missing]
  - name: top
    modules: [environments/production/app]
    depends_on: [mid, base]
    atlantis:
      execution_order_group: 7
""", [
    DEFINED,
    DEFINED + ORDERED[1:],
    DEFINED + ["--create-project-name"],
    DEFINED + ["--depends-on", "--create-project-name"],
    DEFINED + ["--execution-order-groups"],
])

# Two projects in one directory. With --execution-order-groups the original
# crashes while sorting them, and the port reports an error.
defined("stacks that share a directory", """version: 1
stacks:
  - name: one
    modules: [apps/a, apps/b]
  - name: two
    include: ["apps/*"]
  - name: rootish
    modules: [lone, shared/vpc]
""", [
    DEFINED + SEQ,
    DEFINED + ORDERED[1:] + SEQ,
    DEFINED + ["--execution-order-groups"] + SEQ,
    DEFINED + ["--preserve-projects"] + SEQ,
    DEFINED + ["--create-project-name", "--depends-on"] + SEQ,
])

for label, text in [
    ("version 2", "version: 2\nstacks:\n- name: a\n  modules: [lone]\n"),
    ("no stacks", "version: 1\n"),
    ("a stack without a name", "version: 1\nstacks:\n- modules: [lone]\n"),
    ("a name used twice",
     "version: 1\nstacks:\n- name: a\n  modules: [lone]\n- name: a\n  modules: [apps/a]\n"),
    ("a stack without members", "version: 1\nstacks:\n- name: a\n"),
    ("an empty include pattern", "version: 1\nstacks:\n- name: a\n  include: ['']\n"),
    ("a string for a list", "version: 1\nstacks:\n- name: a\n  modules: lone\n"),
    ("broken YAML", "version: 1\nstacks: [\n"),
    ("an empty file", ""),
    ("a list at the top", "- a\n"),
    ("the version as a string", "version: '1'\nstacks:\n- name: a\n  modules: [lone]\n"),
    ("the version as a float", "version: 1.0\nstacks:\n- name: a\n  modules: [lone]\n"),
    ("numbers and bools for strings",
     "version: 1\nstacks:\n- name: 12\n  modules: [lone]\n  atlantis:\n    workflow: true\n"
     "    terraform_version: 1.10\n    workspace: 3\n"),
    ("keys in other cases",
     "Version: 1\nStacks:\n- NAME: a\n  Modules: [lone]\n  Atlantis:\n    AutoPlan: true\n"),
    ("nulls",
     "version: 1\nstacks:\n- name: a\n  modules: [lone, ~]\n  include: ~\n  atlantis: ~\n"),
    ("a string for a bool",
     "version: 1\nstacks:\n- name: a\n  modules: [lone]\n  atlantis:\n    autoplan: 'true'\n"),
    ("yes for a bool",
     "version: 1\nstacks:\n- name: a\n  modules: [lone]\n  atlantis:\n    autoplan: yes\n"),
    ("off for a bool",
     "version: 1\nstacks:\n- name: a\n  modules: [lone]\n  atlantis:\n    autoplan: off\n"),
    ("floats",
     "version: 1\nstacks:\n- name: a\n  modules: [lone]\n  atlantis:\n    terraform_version: 1.5\n"
     "    execution_order_group: 2.0\n"),
    ("unknown keys", "version: 1\nextra: 1\nstacks:\n- name: a\n  modules: [lone]\n  other: [1]\n"),
    ("only an exclude", "version: 1\nstacks:\n- name: a\n  exclude: [lone]\n"),
    ("anchors", "version: 1\nx: &m [lone]\nstacks:\n- name: a\n  modules: *m\n"),
    ("JSON", json.dumps({"version": 1, "stacks": [
        {"name": "j", "modules": ["lone"],
         "atlantis": {"autoplan": True, "execution_order_group": 1}}]})),
]:
    defined(label, text, [DEFINED])

defined("stacks that match nothing",
        "version: 1\nstacks:\n- name: a\n  modules: [does/not/exist]\n- name: b/c/d\n  include: [zzz]\n",
        [DEFINED + SEQ])

WITH_STACK_FILE = dict(TREE, **{
    "apps/terragrunt.stack.hcl": unit("a", '"../shared/vpc"', '"a"'),
})
defined("together with a stack file", """version: 1
stacks:
  - name: apps
    modules: [lone]
    depends_on: [envs]
  - name: envs
    include: ["environments/**", "apps/**"]
    depends_on: [apps]
""", [
    DEFINED + SEQ,
    DEFINED + ORDERED[1:] + SEQ,
    ON,
    ON + ["--stack-definition-file", "missing.yaml"],
    ON + ["--stack-definition-file", "@ROOT@/stacks.yaml", "--create-project-name"] + SEQ,
], files=WITH_STACK_FILE)
defined("an invalid one discards the stack files too", "version: 3\n", [DEFINED],
        files=WITH_STACK_FILE)
