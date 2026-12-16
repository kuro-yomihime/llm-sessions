# Developer task runner mirroring `.gitlab-ci.yml` checks.
# Run `just` to list recipes, or `just ci` before pushing.

set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Check rustfmt formatting across all targets.
fmt:
    cargo fmt --all --check

# Apply rustfmt formatting across all targets.
fmt-fix:
    cargo fmt --all

# Run clippy with CI's pedantic -D warnings gate (default features).
lint:
    cargo clippy --all-targets --locked -- -D warnings

# Run clippy against the lean (--no-default-features) build.
lint-lean:
    cargo clippy --all-targets --no-default-features --locked -- -D warnings

# Build rustdoc with intra-doc link warnings denied.
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --document-private-items --locked

# Run the full test suite (prefers cargo-nextest when installed).
[positional-arguments]
test *args:
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --all-targets --locked "$@"; \
    else \
        cargo test --all-targets --locked "$@"; \
    fi

# Run the lean (--no-default-features) test suite.
[positional-arguments]
test-lean *args:
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --all-targets --no-default-features --locked "$@"; \
    else \
        cargo test --all-targets --no-default-features --locked "$@"; \
    fi

# Assert the lean build pulls none of tokio, axum, or tower as normal deps.
lean-deps:
    tree="$(cargo tree --locked -e normal --no-default-features)" && ! grep -qE 'tokio|axum|tower' <<< "$tree"

# Run all lean-build gates (clippy, tests, normal-dependency guard).
lean: lint-lean test-lean lean-deps

# Check Cargo.lock against RustSec advisories (requires cargo-audit).
audit:
    cargo audit

# Run every blocking CI gate locally (fmt, lint, doc, test, lean).
ci: fmt lint doc test lean
