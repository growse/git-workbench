default:
    @just --list

# Run the TUI (extra args are passed through, e.g. `just run -R owner/repo`)
run *args:
    cargo run -- {{args}}

# Build a release binary
build:
    cargo build --release

# Run tests and clippy
test:
    cargo test
    cargo clippy -- -D warnings
