#!/usr/bin/env just --justfile

nightly := "nightly-2025-06-20"

# TLS crypto backend to select when *running* tests. Many crates pull in rustls
# via hyperdriver, which needs exactly one backend: with none selected chateau
# fails to compile, and with both (as `--all-features` enables) rustls panics at
# runtime because it cannot pick a CryptoProvider. Override per run, e.g.
# `just tls=tls-aws-lc test`.

tls := env("EMPORIUM_TLS", "tls-ring")

# Run all checks
all: fmt check-all deny clippy examples docs test machete udeps
    @echo "All checks passed 🍻"

# Run formatting and clippy checks
lint: fmt clippy

# Build the workspace in release mode
build:
    cargo build --release

# Check for unused dependencies
udeps:
    #!/usr/bin/env sh
    export CARGO_TARGET_DIR="target/hack/"
    cargo +{{ nightly }} udeps --all --all-features
    cargo +{{ nightly }} hack udeps --all --each-feature

# Use machete to check for unused dependencies
machete:
    cargo machete

alias c := check

# Check compilation
check:
    cargo check --all-targets --all-features

# Check compilation across all features
check-all:
    cargo check --all --all-targets --all-features
    cargo hack check --all --target-dir target/hack/ --no-private --each-feature --no-dev-deps

# Run clippy
clippy:
    cargo clippy --all-targets --all-features -- -D warnings

# Check examples
examples:
    cargo check --examples --all-features

alias d := docs
alias doc := docs

# Build documentation
docs:
    cargo doc --all-features --no-deps

# Build and read documentation
read: docs
    cargo doc --all-features --no-deps --open

alias t := test

# Run the test suite with one TLS backend (see `tls`); args filter by test name.
test *args:
    just test-build {{ args }}
    just test-run {{ args }}

test-run *args:
    cargo test --workspace --features {{ tls }},telemetry/axum {{ args }}

test-build *args:
    cargo test --workspace --features {{ tls }},telemetry/axum --no-run {{ args }}

# Test a single TLS-dependent crate, e.g. `just test-crate octocat`.
test-crate crate *args:
    cargo test -p {{ crate }} --features {{ tls }} {{ args }}

# Run coverage tests (single TLS backend, see `tls`)
coverage:
    cargo tarpaulin -o html --workspace --features {{ tls }}

alias timing := timings

# Compile with timing checks
timings:
    cargo build --all-features --timings

# Run deny checks
deny:
    cargo deny check

# Run fmt checks
fmt:
    cargo fmt --all --check
