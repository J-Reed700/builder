#!/bin/sh
# Install a downloaded release or build this source checkout. Never requires sudo.
set -eu
solder_source=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
solder_destination=${SOLDER_INSTALL_DIR:-${BUILDER_INSTALL_DIR:-"$HOME/.local/bin"}}

install_solder() {
    mkdir -p "$solder_destination"
    solder_destination=$(CDPATH= cd -- "$solder_destination" && pwd)
    if [ ! "$1" -ef "$solder_destination/solder" ]; then
        install -m 755 "$1" "$solder_destination/solder"
    fi
    printf 'Installed Solder to %s/solder\n' "$solder_destination"
}

if [ -f "$solder_source/solder" ]; then
    install_solder "$solder_source/solder"
elif command -v cargo >/dev/null 2>&1; then
    # Build, then install like a release so both land in the same directory.
    solder_built=$(cargo build --release --locked --bin solder \
        --manifest-path "$solder_source/Cargo.toml" --message-format=json-render-diagnostics |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
    [ -n "$solder_built" ] || { echo 'cargo build did not produce solder.' >&2; exit 1; }
    install_solder "$solder_built"
    # Earlier versions of this script ran cargo install. Link that copy to this one
    # so a PATH entry or service unit that names it runs this build, not the old one.
    solder_cargo_copy=${CARGO_HOME:-"$HOME/.cargo"}/bin/solder
    if { [ -f "$solder_cargo_copy" ] || [ -L "$solder_cargo_copy" ]; } &&
        [ ! "$solder_cargo_copy" -ef "$solder_destination/solder" ]; then
        ln -sf "$solder_destination/solder" "$solder_cargo_copy"
    fi
else
    echo 'No prebuilt solder binary next to install.sh and cargo is not in PATH.' >&2
    exit 1
fi

case ":$PATH:" in
    *":$solder_destination:"*) ;;
    *)
        printf '\nAdd %s to your PATH, for example:\n  export PATH="%s:$PATH"\n' \
            "$solder_destination" "$solder_destination"
        ;;
esac
