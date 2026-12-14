# Contributing to Vimora

Bug reports from real classrooms, translations, documentation and code are all welcome. Issues and
pull requests can be in English, Uzbek or Russian.

## Where to start

- **Report a bug:** include the version, the operating system of the teacher and student computers,
  and what the network looks like (cable, Wi-Fi, mixed).
- **Test on hardware:** other Windows editions, Linux distributions and network setups.
- **Translate:** interface strings are in `apps/vimora-teacher/src/i18n_table.rs`.
- **Code:** read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first.

## Before a pull request

```bash
cargo fmt --all --check
cargo clippy --workspace -- -D warnings
cargo test --workspace
```

`VIMORA_DEMO=14 cargo run -p vimora-teacher` runs the teacher program with fake computers.
Use `XDG_CONFIG_HOME=<dir>` so your own settings stay untouched.

## Rules that keep old and new versions working together

- The wire format is positional: only **append** enum variants and struct fields in
  `crates/vimora-core/src/protocol.rs` and the service IPC types. Never insert or reorder.
- There are two programs, **teacher** and **student**; use those names in code and interface.
- Every interface string needs a translation row (a test checks this).

Only contribute code you have the right to publish under the MIT license.
