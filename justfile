# rexdesk justfile

_default:
    @just --list

# The gate: format, lints as errors, tests, the hook's tests.
check:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    hooks/rexcua-open/test.sh

build:
    cargo build --release

# Frame throughput in this pane; --record also counts frames that reached the
# screen (the pane must be visible on the main display).
bench *ARGS: build
    ./target/release/rexdesk bench {{ARGS}}

# Shows and logs what mouse and keyboard events reach this pane.
probe: build
    ./target/release/rexdesk probe-input

# Copies rexdesk and rexcua into ~/.local/bin (or DIR). Copies, so nothing reads this tree at
# run time.
install DIR=(home_directory() / ".local/bin"): build
    mkdir -p {{DIR}}
    install -m 0755 target/release/rexdesk {{DIR}}/rexdesk
    install -m 0755 scripts/rexcua {{DIR}}/rexcua

# Copies the Rex module to where init.lua can require it.
install-rex:
    mkdir -p ~/.config/rex
    install -m 0644 rex/rexdesk.lua ~/.config/rex/rexdesk.lua

# Builds, signs and (re)installs rexdesk-agent on a Mac reached through Rex.
install-agent HOST:
    scripts/install-agent.sh {{HOST}}
