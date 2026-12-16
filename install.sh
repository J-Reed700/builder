#!/bin/sh
# Install a downloaded release or build this source checkout. Never requires sudo.
set -eu
builder_source=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
builder_destination=${BUILDER_INSTALL_DIR:-"$HOME/.local/bin"}

install_builder() {
    mkdir -p "$builder_destination"
    builder_destination=$(CDPATH= cd -- "$builder_destination" && pwd)
    if [ ! "$1" -ef "$builder_destination/builder" ]; then
        install -m 755 "$1" "$builder_destination/builder"
    fi
    printf 'Installed Builder to %s/builder\n' "$builder_destination"
}

if [ -f "$builder_source/builder" ]; then
    install_builder "$builder_source/builder"
elif command -v cargo >/dev/null 2>&1; then
    # Build, then install like a release so both land in the same directory.
    builder_built=$(cargo build --release --locked --bin builder \
        --manifest-path "$builder_source/Cargo.toml" --message-format=json-render-diagnostics |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
    [ -n "$builder_built" ] || { echo 'cargo build did not produce builder.' >&2; exit 1; }
    install_builder "$builder_built"
    # Earlier versions of this script ran cargo install. Link that copy to this one
    # so a PATH entry or service unit that names it runs this build, not the old one.
    builder_cargo_copy=${CARGO_HOME:-"$HOME/.cargo"}/bin/builder
    if { [ -f "$builder_cargo_copy" ] || [ -L "$builder_cargo_copy" ]; } &&
        [ ! "$builder_cargo_copy" -ef "$builder_destination/builder" ] &&
        cargo install --list | grep -q '^builder v'; then
        ln -sf "$builder_destination/builder" "$builder_cargo_copy"
        printf 'Linked the earlier cargo install at %s to it\n' "$builder_cargo_copy"
    fi
else
    printf '%s\n' 'This is a source checkout. Install stable Rust from https://rustup.rs, then run ./install.sh again.' >&2
    exit 1
fi

builder_found=$(command -v builder 2>/dev/null || true)
if [ -z "$builder_found" ]; then
    printf 'Add this directory to PATH: %s\n' "$builder_destination"
elif [ ! "$builder_found" -ef "$builder_destination/builder" ]; then
    printf 'Your shell runs %s instead. Remove it, or put %s ahead of it in PATH.\n' "$builder_found" "$builder_destination"
fi
