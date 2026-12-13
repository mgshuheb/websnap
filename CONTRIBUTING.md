# Contributing

Bug reports, fixes and improvements are welcome. For larger changes, open an
issue first to agree on the approach.

## Development setup

Requirements: Rust (the toolchain in `rust-toolchain.toml`, minimum 1.89),
Node.js 20 or later and npm.

```sh
cargo build --workspace
cargo test --workspace            # unit, integration and format-vector tests
tests/acceptance.sh target/debug/websnap

# Seeded fault-injection simulation of a publisher and receivers sharing a
# failing bucket; a failure prints the seed to replay with WEBSNAP_SIM_SEED.
WEBSNAP_SIM_SEEDS=200 WEBSNAP_SIM_STEPS=120 cargo test --release -p websnap-core --test simulation

npm ci
npm run build -w @websnap/core    # native Node.js binding
npm test -w @websnap/core
npm run e2e                       # example apps in Chromium; needs Playwright
```

Before submitting:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check                  # advisories and licenses
```

Fuzz targets live in `fuzz/` and need a nightly toolchain and `cargo-fuzz`:

```sh
cargo +nightly fuzz run manifest
```

## Repository layout

| Path | Contents |
|---|---|
| `crates/websnap-core` | Engine: formats, store, packing, reconstruction, transfer |
| `crates/websnap-cli` | `websnap` command-line interface |
| `crates/websnap-node` | Node.js binding (NAPI-RS) |
| `packages/core`, `packages/vite`, `packages/nextjs`, `packages/webpack`, `packages/frameworks` | npm packages |
| `action/` | GitHub Action |
| `spec/` | Snapshot and transfer format specifications and test vectors |
| `benchmarks/` | Benchmark harness and methodology |
| `examples/`, `e2e/` | Example applications and end-to-end tests |

## Guidelines

- Formats are specified in `spec/`. A change to an encoding, identity or wire
  message must update the specification and the test vectors
  (`WEBSNAP_UPDATE_VECTORS=1 cargo test --test vectors`), and must not break
  reading data written by released versions.
- Treat all input as untrusted. New parsers need limits, tests with malformed
  input and, where practical, a fuzz target.
- Performance changes need before-and-after measurements with the benchmark
  harness; describe the workload and environment in the pull request.
- Keep dependencies few. Explain why a new dependency is needed.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/).

By contributing you agree that your contributions are licensed under the
Apache License 2.0.
