# Notices

This project is a Rust port of
[transcend-io/terragrunt-atlantis-config](https://github.com/transcend-io/terragrunt-atlantis-config)
(MIT License, Copyright © 2020 transcend-io), at release v1.21.1.

The following are copied from that repository, unmodified:

- `test_examples/`
- `test_examples_errors/`

`rust/app-cases/` holds a recording of what the original program does on
those fixtures (its exit status and the file it writes for each case), made
with [rust-anything](https://github.com/erkamyaman/rust-anything). The files
under `rust/app-cases/files/` are a snapshot of the same fixtures.

The semantics of terragrunt configuration that this port reimplements
(include merging, locals evaluation, the built-in functions) follow
[gruntwork-io/terragrunt](https://github.com/gruntwork-io/terragrunt) v0.72.5
(MIT License), the version the original links against. No terragrunt source
code is included.
