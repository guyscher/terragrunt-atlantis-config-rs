# terragrunt-atlantis-config (Rust)

A Rust port of
[transcend-io/terragrunt-atlantis-config](https://github.com/transcend-io/terragrunt-atlantis-config):
it reads a repository of [terragrunt](https://terragrunt.gruntwork.io/)
projects and writes the [Atlantis](https://www.runatlantis.io/) repo config
(`atlantis.yaml`) for it, with the dependencies between projects worked out.

It takes the same command line and writes the same file, byte for byte, as
the original at v1.21.1, and is one to two orders of magnitude faster.

```sh
terragrunt-atlantis-config generate --output atlantis.yaml --autoplan --create-project-name
```

## Why

Atlantis runs the generator as a `pre_workflow_hook` before every plan, so
its run time is added to every pull request. On a large repository the
original takes minutes.

| Repository | Projects | Original (Go) | This port | Output |
| --- | ---: | ---: | ---: | --- |
| Synthetic, from `scripts/gen-bench.py` | 5,000 | 29.2 s | 0.41 s | identical |

Measured on an Apple M4 Pro (12 cores), both with the default 15 executors.
Reproduce it with:

```sh
scripts/gen-bench.py /tmp/bench 5000
scripts/compare-repo.sh /tmp/bench <go binary> target/release/terragrunt-atlantis-config /tmp/bench-out \
  --autoplan --create-project-name
```

The gap is wider on a checkout that has been planned, because of the
`.terragrunt-cache` directories it then contains (see below).

### Where the time went

A CPU profile of the original shows that almost none of its time is spent
on work that needs doing:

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
up to `.git`, runs each `run_cmd()` once per directory, and does not
descend into cache directories.

## Install

Download a binary from the
[releases page](https://github.com/guyscher/terragrunt-atlantis-config-rs/releases),
or build from source:

```sh
cargo install --git https://github.com/guyscher/terragrunt-atlantis-config-rs --locked
```

In a container image, build a static binary in a stage of its own and pin
the revision:

```dockerfile
FROM rust:1-bookworm AS tac
ARG TAC_REF=<commit sha>
RUN rustup target add "$(uname -m)-unknown-linux-musl" && \
    git clone https://github.com/guyscher/terragrunt-atlantis-config-rs /src && \
    cd /src && git checkout "$TAC_REF" && \
    cargo build --release --locked --target "$(uname -m)-unknown-linux-musl" && \
    cp "target/$(uname -m)-unknown-linux-musl/release/terragrunt-atlantis-config" /terragrunt-atlantis-config

FROM ghcr.io/runatlantis/atlantis:latest
COPY --from=tac /terragrunt-atlantis-config /usr/local/bin/terragrunt-atlantis-config
```

## Usage

The flags are the original's; see
[its README](https://github.com/transcend-io/terragrunt-atlantis-config#all-flags)
for what each one means, and `terragrunt-atlantis-config generate --help`
for the list. The locals it reads from your terragrunt configs
(`atlantis_workflow`, `atlantis_skip`, `extra_atlantis_dependencies`, and so
on) are the same too.

A typical Atlantis server-side repo config:

```yaml
repos:
  - id: /.*/
    pre_workflow_hooks:
      - run: terragrunt-atlantis-config generate --output atlantis.yaml --autoplan --parallel --create-workspace
```

## How compatibility is checked

Two checks, both runnable from this repository.

**Against the original binary.** `scripts/difftest.py` runs the original and
this port on the same cases and requires the same exit status and a
byte-identical output file. The cases are every test in the original's own
test suite, plus a matrix of ten flag combinations over each of its fixture
directories: 462 cases. CI builds the original from source and runs this on
every change.

```sh
git clone --branch v1.21.1 https://github.com/transcend-io/terragrunt-atlantis-config /tmp/upstream
(cd /tmp/upstream && go build -o /tmp/tac-go .)
cargo build --release
scripts/difftest.py /tmp/upstream /tmp/tac-go target/release/terragrunt-atlantis-config
```

**Against a recording of the original.**
[rust-anything](https://github.com/erkamyaman/rust-anything) recorded what
the original does on 428 of those cases (`rust/app-cases/`), and replays any
build against the recording, with no Go toolchain needed:

```sh
cargo install rust-anything --locked
rust-anything app replay . --build scripts/replay-build.sh
```

`scripts/compare-repo.sh` runs both binaries against a repository of your
own and reports whether the outputs are identical. Do this before switching:
the cases above cover the original's fixtures, not your configs.

## Differences from the original

Output is the same; these are the places where behaviour is not.

- **Logging.** The original logs a line per project to standard error. This
  port prints one line when it starts and one when it finishes (with the
  number of projects and the time taken), the warning about dependency
  cycles, and one `Error: ...` line when it fails. Set
  `TERRAGRUNT_ATLANTIS_CONFIG_QUIET=1` to leave out the start and end lines.
  Without `--output`, the config is printed to standard output (the original
  writes it through its logger).
- **Exit status.** Every failure exits 1. A failure to write the output
  file is reported; the original ignores it.
- **Cache directories.** `.terragrunt-cache` and `.terraform` directories
  are not searched for `root.hcl` files.
- **`--ignore-parent-terragrunt=false` is deterministic.** In the original,
  whether a config that another config includes becomes a project depends
  on which goroutine reaches a shared cache first, so two runs on the same
  input can produce different files, or one of them can fail. With
  `--num-executors 1` the original is repeatable, and this port gives that
  answer for any number of executors. In one case the answers can still
  differ: a config that is only found to be included while following the
  dependencies of a config earlier in directory order.
- **No deadlock.** The original hangs on a config that lists itself among
  its dependencies. This port does not.
- **`run_cmd()`** runs once per directory and argument list, as terragrunt
  documents; the original runs it several times. Commands with side effects
  will notice.
- **`get_repo_root()`** and friends walk up to the nearest `.git` instead
  of running `git`, so `GIT_DIR` and similar overrides are not honoured.
- **Error messages** have different wording, and some configs that the
  original rejects are accepted: a conditional only evaluates the branch it
  selects, and some type mismatches that HCL reports are not checked.
- **Not supported:** `get_aws_account_id()`, `get_aws_account_alias()`,
  `get_aws_caller_identity_arn()`, `get_aws_caller_identity_user_id()`,
  `sops_decrypt_file()` and `read_tfvars_file()` fail with an error, as does
  any Terraform function not in the list below. A config read with
  `read_terragrunt_config()` does not have the outputs of its `dependency`
  blocks, and does not merge the inputs of configs it includes.
- **Windows** is not supported.

### Functions

Terragrunt: `find_in_parent_folders`, `path_relative_to_include`,
`path_relative_from_include`, `get_parent_terragrunt_dir`,
`get_terragrunt_dir`, `get_original_terragrunt_dir`, `get_working_dir`,
`get_repo_root`, `get_path_from_repo_root`, `get_path_to_repo_root`,
`get_env`, `get_platform`, `run_cmd`, `read_terragrunt_config`,
`mark_as_read`, `get_terraform_command`, `get_terraform_cli_args`,
`get_terragrunt_source_cli_flag`, `get_default_retryable_errors` and the
four `get_terraform_commands_that_need_*`.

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
  --fresh test_examples --fresh test_examples_errors \
  --stderr status-only --timeout 120 --no-traps -- scripts/original.sh
```

## License and credits

MIT. This is a port of
[transcend-io/terragrunt-atlantis-config](https://github.com/transcend-io/terragrunt-atlantis-config),
whose fixtures are included; see [NOTICE.md](NOTICE.md). The original is now
maintained at
[dbccompany/terragrunt-atlantis-config](https://github.com/dbccompany/terragrunt-atlantis-config).
