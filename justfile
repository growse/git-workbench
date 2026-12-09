default:
    @just --list

# Run the TUI (extra args are passed through, e.g. `just run -R owner/repo`)
[group('dev')]
run *args:
    cargo run -- {{args}}

# Build a release binary
[group('build')]
build:
    cargo build --release

# Run tests and clippy
[group('test')]
test:
    cargo test
    cargo clippy -- -D warnings

# Report test coverage (pass --html to write an HTML report, or --open to view it)
[group('test')]
coverage *args:
    cargo llvm-cov {{args}}
