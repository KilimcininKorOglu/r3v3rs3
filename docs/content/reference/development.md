+++
title = "Development"
aliases = ["/development/"]
description = "Development"
weight = 13
+++

The source code of r3v3rs3 is on [GitHub](https://github.com/KilimcininKorOglu/r3v3rs3).

# Prerequisites

Install these before you build:

- Rust toolchain: install [rustup](https://rustup.rs/). `rust-toolchain.toml` pins the compiler, clippy, rustfmt and the `wasm32-unknown-unknown` target, and rustup installs them at the first build.
- [Trunk](https://trunkrs.dev/): Visit the website for installation instructions

# Development Setup

```bash
# Clone the repository
git clone https://github.com/KilimcininKorOglu/r3v3rs3
cd r3v3rs3

# Create an admin account
cargo run --bin r3-server -- add-user admin

# Start the server
make run

# In a separate terminal, start `trunk serve` for the WebUI
cd r3v3rs3-webui
trunk serve
```

`trunk serve` sends the requests under `/api/` to the server on `localhost:46492`.

# Tests and Checks

- `make test` runs the tests of the server and the API types. CI runs `cargo nextest run --all-features --no-fail-fast`.
- `make lint` runs clippy with `-D warnings`, and `make fmt-check` checks the formatting.
- CI also checks that every function stays at or below a cyclomatic complexity of 10 with `make complexity`, which runs `lizard -l rust -C 10 -w` over the source of every crate and the integration tests.
- `make test-runtime-docker`, `make test-acme-pebble` and `make test-discovery-e2e` run the ignored tests against a Docker Engine, Pebble and etcd.
- `make check` runs the format check, clippy, the tests and the WebUI build.

# Building for Release

```bash
make release

# Start the server
target/release/r3-server start
```

`make release` builds the WebUI into `r3v3rs3/dist/webui` and then the server. The server embeds that directory at compile time, so the WebUI is built first.
