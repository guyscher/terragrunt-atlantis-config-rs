# terragrunt-atlantis-config (Rust)

A Rust port of
[terragrunt-atlantis-config](https://github.com/dbccompany/terragrunt-atlantis-config):
it reads a repository of [terragrunt](https://terragrunt.gruntwork.io/)
projects and writes the [Atlantis](https://www.runatlantis.io/) repo config
(`atlantis.yaml`) for it, with the dependencies between projects worked out.

It takes the original's command line and writes the same file byte for
byte as the original at v1.26.5, with both of its engines. Its library
engine is one to two orders of magnitude faster than the original's, and
it does not run commands from the repository's configs.

```sh
terragrunt-atlantis-config generate --output atlantis.yaml --autoplan --create-project-name
```

## Why

Atlantis runs the generator as a `pre_workflow_hook` before every plan, so
its run time is added to every pull request. On a large repository the
original takes minutes.

| Tool | 5,000 projects | Output |
| --- | ---: | --- |
| Original v1.21.1 | 29.2 s | reference |
| Original v1.26.5, library engine | 16.2 s | identical |
| Original v1.26.5, CLI engine | 5.5 s | different by design |
| This port | 0.41 s | identical |

Measured on an Apple M4 Pro (12 cores) with the default 15 executors, on
the synthetic repository that `scripts/gen-bench.py` generates:

```sh
scripts/gen-bench.py /tmp/bench 5000
scripts/compare-repo.sh /tmp/bench <go binary> target/release/terragrunt-atlantis-config /tmp/bench-out \
  --autoplan --create-project-name
```

### Where the time went

A CPU profile of the original at v1.21.1 shows that almost none of its
time is spent on work that needs doing:

- **The same files are parsed again and again.** Each project's config is
  evaluated three times, every evaluation re-parses the configs it
  includes, and every `read_terragrunt_config()` call re-parses its target.
  About half of the CPU time is the allocator clearing memory for parse
  trees that are then thrown away.
- **Caches that never hit.** Terragrunt caches `run_cmd()` results and the
  repository root per run, but looks the caches up in a context the tool
  never sets, so each `get_repo_root()` starts a `git` process and each
  `run_cmd()` runs its command again, several times per project.
- **Walking download caches.** The search for `root.hcl` files descends
  into every `.terragrunt-cache` and `.terraform` directory.

This port parses each file once into a compiled form, evaluates each
(file, including config) pair once, finds the repository root by walking
up to `.git`, and does not descend into cache directories.

The binaries use the mimalloc allocator. The Linux binaries are static musl
builds, and with musl's own allocator fifteen threads ran many times slower
than one, because every allocation takes the same lock.

## Commands in configs are not run

The generator runs on a pull request before anyone has reviewed it. A
config that calls `run_cmd()` where the generator evaluates it would run
that command with the credentials of the Atlantis server
([GHSA-gwjr-g2cg-6f48](https://github.com/dbccompany/terragrunt-atlantis-config/security/advisories/GHSA-gwjr-g2cg-6f48)).

- The generator only evaluates what it reads: `include` and `locals`
  blocks, `dependency.config_path` and `enabled`, `dependencies.paths`,
  `terraform.source`, and the `arguments` and var-file lists of
  `extra_arguments`. `env_vars`, hooks, mock outputs and `inputs` are not
  evaluated, so a `run_cmd()` there (the usual place for fetching
  credentials for the plan) is never run and does not affect the project.
- Where the generator does have to evaluate one of `run_cmd()`,
  `sops_decrypt_file()` or `get_working_dir()`, it does not run it. That
  config is skipped with a warning that names the flag below, and the run
  carries on, as the original does. `try(run_cmd(...), fallback)` takes the
  fallback.
- `--allow-config-command-execution` restores execution for repositories
  whose reviewers and authors are trusted to the same degree.

## Install

Download a binary from the
[releases page](https://github.com/guyscher/terragrunt-atlantis-config-rs/releases),
or build from source:

```sh
cargo install --git https://github.com/guyscher/terragrunt-atlantis-config-rs --locked
```

In a container image, download the release binary and check it against a
checksum you pin:

```dockerfile
ARG TAC_RS_VERSION=<version>
ARG TAC_RS_SHA256=<sha256 of the linux_amd64 binary, from the release's SHA256SUMS>
RUN curl -fsSL -o /usr/local/bin/terragrunt-atlantis-config \
      "https://github.com/guyscher/terragrunt-atlantis-config-rs/releases/download/v${TAC_RS_VERSION}/terragrunt-atlantis-config_${TAC_RS_VERSION}_linux_amd64" && \
    echo "${TAC_RS_SHA256}  /usr/local/bin/terragrunt-atlantis-config" | sha256sum -c - && \
    chmod +x /usr/local/bin/terragrunt-atlantis-config
```

The Linux binaries are static (musl) and need nothing from the image.

## Usage

The flags are the original's; see
[its README](https://github.com/dbccompany/terragrunt-atlantis-config#all-flags)
for what each one means, and `terragrunt-atlantis-config generate --help`
for the ones this port has. The locals it reads from your terragrunt
configs (`atlantis_workflow`, `atlantis_skip`,
`extra_atlantis_dependencies`, and so on) are the same too.

A typical Atlantis server-side repo config:

```yaml
repos:
  - id: /.*/
    pre_workflow_hooks:
      - run: terragrunt-atlantis-config generate --output atlantis.yaml --autoplan --parallel --create-workspace
```

## Engines

Like the original, the tool has two engines, selected with `--engine`.

- **`library`** evaluates the terragrunt configs itself. This is the fast
  one: the timings above are for it. It needs no terragrunt binary.
- **`cli`** runs `terragrunt find` and builds the config from what
  terragrunt reports. It watches every file a config reads, so it follows
  whatever terragrunt you have installed, and it takes as long as
  terragrunt does. It needs terragrunt v1 or later on `PATH`, and refuses
  to start when any config in the checkout calls `run_cmd()` or
  `sops_decrypt_file()` unless `--allow-config-command-execution` is given.
- **`auto`** (the default) is `cli` when terragrunt v1 or later is on
  `PATH` and `library` otherwise, as in the original.

The two engines write different watch lists for the same repository, by
design. **Name the engine in your Atlantis hook**: with `auto`, the same
command gives a different file, at a very different speed, depending on
whether terragrunt is installed where it runs.

## How compatibility is checked

**Against the original binary.** `scripts/difftest.py` runs the original
and this port on the same cases and requires the same exit status and a
byte-identical output file. The cases are every test in the original's main
test file, plus a matrix of twelve flag combinations over each of its
fixture directories.

| Run | Cases |
| --- | ---: |
| `scripts/difftest.py` (library engine) | 828 |
| `ENGINE=cli scripts/difftest.py` (needs terragrunt v1 on `PATH`) | 909 |
| `ENGINE=auto scripts/difftest.py` (both pick the same engine) | 338 |
| `scripts/check-flags.py` (flags and behaviours the matrix does not reach) | 180 checks |

CI builds the original from source and runs all four on every change.

```sh
git clone --branch v1.26.5 https://github.com/dbccompany/terragrunt-atlantis-config /tmp/upstream
(cd /tmp/upstream && go build -o /tmp/tac-go .)
cargo build --release
scripts/difftest.py /tmp/upstream /tmp/tac-go target/release/terragrunt-atlantis-config
ENGINE=cli scripts/difftest.py /tmp/upstream /tmp/tac-go target/release/terragrunt-atlantis-config
scripts/check-flags.py /tmp/upstream /tmp/tac-go target/release/terragrunt-atlantis-config
```

**Against a recording of the original.**
[rust-anything](https://github.com/erkamyaman/rust-anything) recorded what
the original's library engine does on those cases (`rust/app-cases/`), and
replays any build against the recording, with no Go toolchain needed:

```sh
cargo install rust-anything --locked
rust-anything app replay . --build scripts/replay-build.sh
```

`scripts/compare-repo.sh` runs both binaries against a repository of your
own and reports whether the outputs are identical. Do this before switching:
the cases above cover the original's fixtures, not your configs.

## Differences from the original

### Not implemented

- `get_aws_account_id()`, `get_aws_account_alias()`,
  `get_aws_caller_identity_arn()`, `get_aws_caller_identity_user_id()`,
  `sops_decrypt_file()` and `read_tfvars_file()` fail with an error in the
  library engine, as does any Terraform function not in the list below.
- In the library engine, a config read with `read_terragrunt_config()` does
  not have the outputs of its `dependency` blocks, and does not merge the
  inputs of configs it includes.
- Stacks, in corners the checks do not reach: a unit config that includes a
  `.json` config is not read into, and a stack definition file is read as
  YAML 1.2, so a quoted `'yes'` is a string where the original reads a
  boolean and reports an error.
- Windows.

### Different on purpose

- **What is evaluated.** The original evaluates whole `terraform` and
  `dependency` blocks; this port evaluates only the attributes it reads.
  A project whose `env_vars`, hooks or mock outputs call `run_cmd()`, or
  fail to evaluate, is skipped by the original and generated by this port.
- **Where the original crashes.** With stacks and
  `--execution-order-groups`, two projects that share a directory make the
  original abort; this port reports an error.
- **Logging.** The original logs a line per project. This port prints one
  line when it starts and one when it finishes (with the number of projects
  and the time taken), warnings, and one `Error: ...` line when it fails.
  Set `TERRAGRUNT_ATLANTIS_CONFIG_QUIET=1` to leave out the start and end
  lines.
- **Exit status.** Every failure exits 1. A failure to write the output
  file is reported.
- **Cache directories.** `.terragrunt-cache` and `.terraform` directories
  are never searched, for `root.hcl` either.
- **No deadlock.** The original hangs on a config that lists itself among
  its dependencies. This port does not.
- **No network.** To classify a `bitbucket.org/...` module source, the
  original's library engine asks the Bitbucket API, and skips the project
  when the request fails. This port treats such a source as remote without
  asking.
- **`get_repo_root()`** and friends walk up to the nearest `.git` instead
  of running `git`, so `GIT_DIR` and similar overrides are not honoured.
- **Error messages** have different wording, and some configs that the
  original rejects are accepted: a conditional only evaluates the branch it
  selects, and some type mismatches that HCL reports are not checked.

### What changed in the original since v1.21.1, all reproduced

- A config that cannot be evaluated is skipped with a warning; the run
  fails only when every config fails.
- `--exclude` subtracts directories from the generated config.
- `workflows`, and every top-level key the tool does not manage, are
  carried over from an existing output file as written.
- A `terragrunt.values.hcl` next to a config provides its `values`.
- `depends_on` lists each project once.
- Stacks: `--enable-stacks`, `--stack-definition-file`, `--stack-workflow`.
- `--filter-git`, `--terraform-distribution` and the
  `atlantis_terraform_distribution` local, `.terraform-version` files,
  `--delete-source-branch-on-merge`.
- A `--filter` that matches no directory is an error. `--allow-unmatched-filters`,
  which the original does not have, makes it a warning: use it when one
  filter list runs on branches that predate some of its directories.
- An included config is followed like any other dependency.

### Functions

Terragrunt: `find_in_parent_folders`, `path_relative_to_include`,
`path_relative_from_include`, `get_parent_terragrunt_dir`,
`get_terragrunt_dir`, `get_original_terragrunt_dir`, `get_repo_root`,
`get_path_from_repo_root`, `get_path_to_repo_root`, `get_env`,
`get_platform`, `read_terragrunt_config`, `mark_as_read`,
`get_terraform_command`, `get_terraform_cli_args`,
`get_terragrunt_source_cli_flag`, `get_default_retryable_errors` and the
four `get_terraform_commands_that_need_*`. With
`--allow-config-command-execution`: `run_cmd` and `get_working_dir`.

Terraform: `abs`, `abspath`, `alltrue`, `anytrue`, `base64decode`,
`base64encode`, `basename`, `can`, `ceil`, `chomp`, `chunklist`, `cidrhost`,
`cidrnetmask`, `cidrsubnet`, `coalesce`, `coalescelist`, `compact`,
`concat`, `contains`, `dirname`, `distinct`, `element`, `endswith`, `file`,
`filebase64`, `fileexists`, `fileset`, `flatten`, `floor`, `format`,
`formatlist`, `indent`, `index`, `join`, `jsondecode`, `jsonencode`, `keys`,
`length`, `lookup`, `lower`, `max`, `md5`, `merge`, `min`, `one`,
`parseint`, `pathexpand`, `pow`, `range`, `regex`, `regexall`, `replace`,
`reverse`, `setintersection`, `setsubtract`, `setunion`, `sha1`, `sha256`,
`sha512`, `signum`, `slice`, `sort`, `split`, `startswith`, `strcontains`,
`strrev`, `substr`, `sum`, `templatefile`, `title`, `tobool`, `tolist`,
`tomap`, `tonumber`, `toset`, `tostring`, `trim`, `trimprefix`, `trimspace`,
`trimsuffix`, `try`, `upper`, `urlencode`, `values`, `yamldecode`, `zipmap`.

## Development

```sh
cargo test                       # unit tests
cargo clippy --all-targets -- -D warnings
scripts/difftest.py ...          # see above
```

To record the original again after changing the cases (needs the original
binary):

```sh
EMIT_INPUTS=rust/cases.jsonl scripts/difftest.py /tmp/upstream x x
ORIGINAL_BIN=/tmp/tac-go rust-anything app record . --inputs rust/cases.jsonl \
  --fresh test_examples --fresh test_examples_errors --fresh test_examples_issues \
  --stderr status-only --timeout 120 --no-traps -- scripts/original.sh
```

## License and credits

MIT. This is a port of terragrunt-atlantis-config, written by
[transcend-io](https://github.com/transcend-io/terragrunt-atlantis-config)
and now maintained at
[dbccompany/terragrunt-atlantis-config](https://github.com/dbccompany/terragrunt-atlantis-config),
whose fixtures are included; see [NOTICE.md](NOTICE.md).
