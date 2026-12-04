# Development

## Toolchain

Use Rust 1.100.1 or newer. `rust-toolchain.toml` selects the local stable
toolchain with rustfmt and Clippy. CI uses Rust 1.100.1; update the CI image and
the workspace baseline together after validating a toolchain upgrade.

A native C linker is required for executables. On Ubuntu, `build-essential`
provides it. The bootstrap has no third-party crate or native library
dependencies.

## Run and check

```sh
cargo run --locked --jobs 1 -p kaptain
cargo fmt --all -- --check
cargo check --locked --jobs 1 -p kaptain
```

Choose the smallest relevant validation for a change. The initial binary has
no business tests; its smoke check is compiling and running it to print the
version. Add tests for meaningful behavior and regressions as features arrive.

For targeted tests, select the package and test explicitly and keep both build
and test concurrency at one:

```sh
cargo test --locked --jobs 1 -p kaptain <test_filter> -- --test-threads=1
```

Check that a test filter actually runs tests. A command that runs zero tests
does not validate a feature.

## CI and shared hosts

CI runs formatting, Clippy, tests, and documentation sequentially in a container
with 2 GiB memory, no swap, and one CPU. Build and test concurrency are explicitly
set to one, and the workflow verifies the memory limits before validation.

On a shared development host, check available RAM, swap, memory pressure, and
existing build or test processes before a heavy job. Run full suites and other
memory-intensive validation only inside a verified cgroup or container with
aggregate memory and swap limits. Leave at least 4 GiB of available RAM outside
the full job budget; lower the budget or defer when that headroom is unavailable.
Do not overlap heavy jobs. Monitor memory and pressure, stop only the job you
started if headroom is lost or sustained reclaim develops, and retain its logs.
Worker counts alone do not enforce aggregate resource limits.
