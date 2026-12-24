# yrust-sync-files — share an append-only journal between devices, no server

default:
    @just --list

# Build the library
build:
    cargo build

# Every test (chaos with its default seeds); ARGS go to cargo test: just test mirror::
test *ARGS:
    cargo test {{ARGS}}

# One test file: just t remote (files, lock, folder, error, mirror, remote, journal, pack, head, chaos)
t FILE *ARGS:
    cargo test --test {{FILE}} {{ARGS}}

# Long random scenarios, in release: just chaos [SEEDS] [STEPS]
chaos SEEDS="200" STEPS="300":
    CHAOS_SEEDS={{SEEDS}} CHAOS_STEPS={{STEPS}} cargo test --release --test chaos --test head

# Replay the chaos seed a failure named: just chaos-seed 17 [STEPS]
chaos-seed SEED STEPS="100":
    CHAOS_SEED={{SEED}} CHAOS_STEPS={{STEPS}} cargo test --test chaos -- --nocapture

# Clippy, warnings as errors
lint:
    cargo clippy --all-targets -- -D warnings

# Format the code
fmt:
    cargo fmt

# API documentation, opened in the browser
doc:
    cargo doc --no-deps --open

# What CI runs: format, lint, tests, docs
ci:
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked
    RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps

# The apps built on the crate still pass (sibling checkouts)
apps:
    cd ../yvino.git && cargo test -q
    cd ../ykanban.git && cargo test -q --workspace

# docs/sync-spec.md is the same file in yvino and ykanban: copy it there
spec-sync:
    cp docs/sync-spec.md ../yvino.git/docs/sync-spec.md
    cp docs/sync-spec.md ../ykanban.git/docs/sync-spec.md

# Fail when an app's copy of the spec differs
spec-check:
    cmp docs/sync-spec.md ../yvino.git/docs/sync-spec.md
    cmp docs/sync-spec.md ../ykanban.git/docs/sync-spec.md

# Set the version, test, commit and tag (push the tag yourself: the release workflow does the rest)
release VERSION:
    @test -z "$(git status --porcelain)" || (echo "uncommitted changes" && exit 1)
    sed -i.bak 's/^version = ".*"/version = "{{VERSION}}"/' Cargo.toml && rm Cargo.toml.bak
    cargo test --quiet
    git commit -am "chore: release v{{VERSION}}"
    git tag -a "v{{VERSION}}" -m "v{{VERSION}}"
    @echo "Now: git push && git push origin v{{VERSION}}"
