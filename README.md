# kaptain

A next-generation Kubernetes node autoscaler and Karpenter alternative.

## Status

Early development. The initial Rust workspace provides a runnable binary that
prints its version. Kubernetes controllers and cloud provider integrations are
future work.

## Getting started

Install Rust with [rustup](https://rustup.rs/). The current baseline is Rust
1.100.1 with edition 2024. Local development uses the stable toolchain; CI is
pinned to 1.100.1.

```sh
cargo run --locked --jobs 1 -p kaptain
```

Expected output:

```text
kaptain 0.1.0
```

## Development

```sh
cargo fmt --all -- --check
cargo check --locked --jobs 1 -p kaptain
```

See the [development guide](docs/development.md) for validation and resource
limits, the [architecture notes](docs/architecture.md) for code organization,
and the [contribution guide](CONTRIBUTING.md) for signed commits.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
