# Generate man page from CLI definition
man:
    cargo run --locked --example man-gen

# Run all tests (default and all features)
test:
    cargo test --locked
    cargo test --locked --all-features

# Run clippy (default and all features)
lint:
    cargo clippy --locked --all-targets -- -D warnings
    cargo clippy --locked --all-targets --all-features -- -D warnings

# Check everything before commit
check: lint test
    cargo fmt --check

# Format code
fmt:
    cargo fmt

# Build release
release:
    cargo build --locked --release

# Compile benchmarks
bench:
    cargo bench --locked --no-run

# Clean build artifacts
clean:
    cargo clean
