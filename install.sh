#!/bin/sh
# Install a downloaded release or build this source checkout. Never requires sudo.
set -eu
buildog_source=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
buildog_destination=${BUILDOG_INSTALL_DIR:-${BUILDER_INSTALL_DIR:-"$HOME/.local/bin"}}

install_buildog() {
    mkdir -p "$buildog_destination"
    buildog_destination=$(CDPATH= cd -- "$buildog_destination" && pwd)
    if [ ! "$1" -ef "$buildog_destination/buildog" ]; then
        install -m 755 "$1" "$buildog_destination/buildog"
    fi
    printf 'Installed Buildog to %s/buildog\n' "$buildog_destination"
}

# Point a copy left by an earlier install at this one, so a PATH entry, shell habit
# or service unit that names it runs this build, not the old one.
link_old_copy() {
    if { [ -f "$1" ] || [ -L "$1" ]; } && [ ! "$1" -ef "$buildog_destination/buildog" ]; then
        ln -sf "$buildog_destination/buildog" "$1"
    fi
}

# Buildog was called Builder. Another program could have that name, so ask first.
link_builder_copy() {
    case "$("$1" --version 2>/dev/null </dev/null || true)" in
        'builder '[0-9]*) link_old_copy "$1" ;;
    esac
}

if [ -f "$buildog_source/buildog" ]; then
    install_buildog "$buildog_source/buildog"
elif command -v cargo >/dev/null 2>&1; then
    # Build, then install like a release so both land in the same directory.
    buildog_built=$(cargo build --release --locked --bin buildog \
        --manifest-path "$buildog_source/Cargo.toml" --message-format=json-render-diagnostics |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
    [ -n "$buildog_built" ] || { echo 'cargo build did not produce buildog.' >&2; exit 1; }
    install_buildog "$buildog_built"
else
    echo 'No prebuilt buildog binary next to install.sh and cargo is not in PATH.' >&2
    exit 1
fi

buildog_cargo_bin=${CARGO_HOME:-"$HOME/.cargo"}/bin
link_old_copy "$buildog_cargo_bin/buildog"
link_builder_copy "$buildog_destination/builder"
link_builder_copy "$buildog_cargo_bin/builder"

case ":$PATH:" in
    *":$buildog_destination:"*) ;;
    *)
        printf '\nAdd %s to your PATH, for example:\n  export PATH="%s:$PATH"\n' \
            "$buildog_destination" "$buildog_destination"
        ;;
esac
