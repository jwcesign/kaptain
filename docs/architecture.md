# Architecture

## Current structure

The repository is a virtual Cargo workspace. Its only package is
`crates/kaptain`, which builds the `kaptain` executable. The entry point currently
prints the package version and has no external dependencies.

The root `Cargo.toml` owns shared metadata and lints. `Cargo.lock` is committed
so local development and CI resolve the same dependencies.

## Growing the project

Keep `main.rs` focused on startup, dependency assembly, and process lifecycle.
Add business capabilities as modules when implemented. Introduce a library
target when there is reusable behavior, and split packages when a real
deployment, reuse, or dependency isolation boundary requires it.

Modules and fields are private by default. Prefer `pub(crate)` for internal
sharing and explicit exports for public APIs. External failures use `Result`;
asynchronous work must have explicit ownership, cancellation, and bounded
concurrency.

Kubernetes and provider dependencies will be selected as their first supported
behaviors are implemented. Controller, provisioning, and disruption interfaces
are not defined by this bootstrap.
