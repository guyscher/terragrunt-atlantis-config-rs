# Notices

This project is a Rust port of terragrunt-atlantis-config (MIT License,
Copyright © 2020 transcend-io). It was first written against
[transcend-io/terragrunt-atlantis-config](https://github.com/transcend-io/terragrunt-atlantis-config)
v1.21.1 and now follows the maintained continuation,
[dbccompany/terragrunt-atlantis-config](https://github.com/dbccompany/terragrunt-atlantis-config),
at v1.26.5.

The following are copied from that repository, unmodified:

- `test_examples/`
- `test_examples_errors/`
- `test_examples_issues/`

`rust/app-cases/` holds a recording of what the original program does on
those fixtures (its exit status and the file it writes for each case), made
with [rust-anything](https://github.com/erkamyaman/rust-anything). The files
under `rust/app-cases/files/` are a snapshot of the same fixtures.

The semantics of terragrunt configuration that this port reimplements
(include merging, locals evaluation, the built-in functions) follow
[gruntwork-io/terragrunt](https://github.com/gruntwork-io/terragrunt)
(MIT License). No terragrunt source code is included.

`src/hclsyntax.rs` decides what HashiCorp's HCL parser
([hashicorp/hcl](https://github.com/hashicorp/hcl), MPL-2.0) makes of a
file. It is written for this project and checked against that parser's
behaviour; no HCL source code is included.

The tables in `src/hclident.rs` are derived from the Unicode Character
Database, version 9.0 (`DerivedCoreProperties.txt`), Copyright © 2016
Unicode, Inc., used under the
[Unicode License](https://www.unicode.org/license.txt).
