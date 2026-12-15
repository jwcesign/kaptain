# kaptain

A next-generation Kubernetes node autoscaler and Karpenter alternative.

## Status

Early development. Rust definitions and generated CRDs cover NodePool,
AWSCommitment, and AWSNodeTemplate. The AWSNodeTemplate controller resolves
subnets and security groups.

Run `kubectl get np` to check the `READY` column. A NodePool is ready when
its referenced template reports `Ready=True` for its current generation.
Missing, deleting, unsupported, or unready templates produce `False`. A failed
lookup or a missing, stale, or unknown readiness condition produces `Unknown`.

Use `kubectl get np -o yaml` to check `TemplateRefResolved` separately.
Changes to a template trigger a refresh of all pools that reference it.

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

Start the controllers with an AWS profile and a kubeconfig, or with the
corresponding in-cluster identities:

```sh
cargo run --locked --jobs 1 -p kaptain -- --config config/samples/kaptain-config.yaml
```

The configuration selects `cloudProvider: aws`. AWS credentials and region use
the SDK's standard configuration chain, including shared profiles, IRSA, and
EKS Pod Identity. The NodePool controller needs permission to list and watch
`nodepools`, get, list and watch `awsnodetemplates`, and update `nodepools/status`.

## Development

```sh
cargo fmt --all -- --check
cargo check --locked --jobs 1 -p kaptain
```

See the [development guide](docs/development.md) for validation and resource
limits, and the [contribution guide](CONTRIBUTING.md) for signed commits.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
