# `ban_proc_macro_env_read`

In a proc-macro crate, rejects `std::env::{var, var_os, vars, vars_os}` unless
the call names an approved variable with a string literal.

A proc macro runs inside the compiler. rustc does not see its environment
reads, so a compile cache cannot know the output depends on the variable and
may return a wrong result (forge-ci/zccache#1806).

## What is checked

The crate is a proc-macro crate if the compiler session says so; names and
paths do not matter. Functions are matched by definition, so aliases, imports
and function references are caught.

| Read in a proc-macro crate | Result |
|---|---|
| `var("CARGO_PKG_NAME")`, or another approved name | allowed |
| `var("MY_SETTING")`, any name not approved | error |
| `var(NAME)`, `var(format!(..))`, any non-literal name | error |
| `vars()`, `vars_os()` | error |
| `let f = std::env::var;`, `.map(std::env::var_os)` | error |
| `env!`, `option_env!` | allowed: read when the macro crate itself is compiled, and recorded by rustc |

To fix an error, take the value as macro input, or get the name approved.

## Approved names

The only list is [`src/proc_macro_env_approved.txt`](../src/proc_macro_env_approved.txt).
A name must be visible to compiles **and** in zccache's cache key when a macro
may read it untracked. `CARGO_MANIFEST_DIR` is visible but not keyed that way,
so it is rejected.

The guard test `proc_macro_env_approved_guard` in `crates/soldr-cli/tests/guards/`
checks the list against zccache's `is_conservatively_keyed_cargo_env`.

## Where it takes effect

Nowhere yet: no crate that soldr's lints run on is a proc-macro crate. The only
one in this repository, `bench/dylint_fixture/macros`, is in a separate
workspace that does not load these lints. The ban is for macros added to the
soldr workspace, or to vendored zccache, later. Other repositories do not load
soldr's lints, so it does not cover them.

## Known limits

- Downloaded macros are never checked. They have to be covered by hiding
  variables at compile time.
- A helper library called by a macro is not a proc-macro crate, so its reads
  are not caught.
- A macro crate's own `--test` build is an ordinary executable and is not
  checked. Its normal build is.
- Reads that do not go through those four functions are not caught, for example
  `libc::getenv` or `std::env::temp_dir`.
