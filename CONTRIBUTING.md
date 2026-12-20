# Contributing

Thanks for helping. Bug reports and feature requests go in the issue tracker; for security
problems see [SECURITY.md](SECURITY.md).

## Build and test

See the README for build requirements. The checks CI runs:

```sh
make lint            # cargo fmt --check, cargo clippy -D warnings
make test            # all Rust tests
make web-check       # web UI type check and unit tests (Node 24, npm 11)
make cross-check     # static aarch64 and armv7 builds (needs zig and cargo-zigbuild)
make notices-check   # THIRD-PARTY-NOTICES is up to date (run `make notices` after changing dependencies)
```

Run targeted tests while you work and the full suite before sending a pull request.

## Code style

- Rust: `cargo fmt` (`make fmt`) and no clippy warnings. Stable toolchain from `rust-toolchain.toml`.
- Web UI (`web/`): TypeScript and Svelte, checked by `make web-check`.
- Keep changes small and focused; comment why, not what. Update the matching file in `docs/`
  when behaviour or config changes.

## SPDX headers

Every new source file starts with:

```
// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER
```

(`#` comments in shell, TOML and YAML files.)

## Commits

Short, single-line subject, no body. Example: `Fix MJPEG decoder fallback on 32-bit`.

## Licence of contributions

No DCO or CLA is required. By submitting a contribution you agree that it is licensed under
GPL-3.0-only, like the rest of the project.
