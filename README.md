# kaptain

A next-generation Kubernetes node autoscaler and Karpenter alternative.

## Status

Early development. Rust definitions and generated CRDs cover NodePool,
AWSCommitment, and AWSNodeTemplate. The main binary loads controller configuration
and initializes shared Kubernetes and AWS clients. Controllers and resource
resolution are not implemented yet.

## Getting started

Install Rust with [rustup](https://rustup.rs/). The current baseline is Rust
1.100.1 with edition 2024. Local development uses the stable toolchain; CI is
pinned to 1.100.1.

```sh
cargo run --locked --jobs 1 -p kaptain -- --version
```

Expected output:

```text
kaptain 0.1.0
```

Start the client bootstrap with an AWS profile and a kubeconfig, or with the
corresponding in-cluster identities:

```sh
cargo run --locked --jobs 1 -p kaptain -- --config config/samples/kaptain-config.yaml
```

The configuration selects `cloudProvider: aws`. AWS credentials and region use
the SDK's standard configuration chain, including shared profiles, IRSA, and
EKS Pod Identity. The process waits for SIGINT or SIGTERM after initializing
clients; initialization does not verify cloud permissions or CR access.

## Development

```sh
cargo fmt --all -- --check
cargo check --locked --jobs 1 -p kaptain
```

See the [development guide](docs/development.md) for validation and resource
limits, and the [contribution guide](CONTRIBUTING.md) for signed commits.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
