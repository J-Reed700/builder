#!/bin/sh
# Pair Buildog with a gateway and install its outbound connector as a systemd
# user service. No sudo or Docker networking configuration is required.
#
#   remote/install-host-service.sh --gateway https://buildog.example.com \
#       --code CODE_FROM_DASHBOARD --workspace /path/to/project
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
config_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/buildog
env_file=$config_dir/remote.env
unit_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/systemd/user
gateway='' code='' workspace='' buildog_home=''
while [ $# -gt 0 ]; do
    case "$1" in
        --gateway) gateway=$2; shift 2 ;;
        --code) code=$2; shift 2 ;;
        --workspace) workspace=$(CDPATH= cd -- "$2" && pwd); shift 2 ;;
        --home) buildog_home=$(CDPATH= cd -- "$2" && pwd); shift 2 ;;
        -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
        *) printf 'Unknown option: %s\n' "$1" >&2; exit 2 ;;
    esac
done
command -v systemctl >/dev/null 2>&1 || { echo 'systemd user services are required (Linux).' >&2; exit 1; }
buildog_bin=$(command -v buildog 2>/dev/null || true)
[ -n "$buildog_bin" ] || { echo 'buildog is not on PATH; run ./install.sh first.' >&2; exit 1; }
[ -n "$gateway" ] || { echo '--gateway is required.' >&2; exit 2; }
[ -n "$workspace" ] || { echo '--workspace is required.' >&2; exit 2; }
case "$gateway" in
    http://*|https://*) ;;
    *) echo '--gateway must be a complete http:// or https:// origin.' >&2; exit 2 ;;
esac
case "$gateway$workspace$buildog_home$buildog_bin$env_file" in
    *'
'*) echo 'Settings and paths cannot contain newlines.' >&2; exit 2 ;;
esac

if [ -n "$code" ]; then
    if [ -n "$buildog_home" ]; then
        BUILDOG_HOME=$buildog_home "$buildog_bin" -C "$workspace" remote connect "$gateway" --code "$code" --pair-only
    else
        "$buildog_bin" -C "$workspace" remote connect "$gateway" --code "$code" --pair-only
    fi
fi

quote() {
    escaped=$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g')
    printf '"%s"' "$escaped"
}
mkdir -p "$config_dir" "$unit_dir"
temporary=$env_file.tmp.$$
trap 'rm -f "$temporary"' EXIT HUP INT TERM
umask 077
{
    printf 'BUILDOG_REMOTE_GATEWAY='; quote "$gateway"; printf '\n'
    printf 'BUILDOG_REMOTE_WORKSPACE='; quote "$workspace"; printf '\n'
    if [ -n "$buildog_home" ]; then
        printf 'BUILDOG_HOME='; quote "$buildog_home"; printf '\n'
    fi
    if [ -f "$env_file" ]; then
        # Keep profile credentials, connector arguments, and user comments on
        # reinstall while replacing only values managed by this installer.
        awk '!/^BUILDOG_REMOTE_GATEWAY=/ && !/^BUILDOG_REMOTE_WORKSPACE=/ && !/^BUILDOG_HOME=/' "$env_file"
    else
        printf '# Add model credential environment variables required by your profiles here.\n'
        printf '#BUILDOG_BASIC_AUTH="Basic BASE64"\n'
        printf '#BUILDOG_REMOTE_ARGS="--approval read-only"\n'
    fi
} > "$temporary"
mv "$temporary" "$env_file"
trap - EXIT HUP INT TERM
chmod 600 "$env_file"

# Escape for systemd unit files: ExecStart wraps @BUILDOG_BIN@ in double quotes
# (requiring \, ", and % escaping) so paths containing spaces stay one argument;
# EnvironmentFile takes a single unquoted path where only % specifiers expand.
systemd_exec_arg() {
    printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g; s/%/%%/g'
}
systemd_unit_path() {
    printf '%s' "$1" | sed 's/%/%%/g'
}
sed_escape() {
    printf '%s' "$1" | sed 's/[&|\\]/\\&/g'
}
buildog_bin_sed=$(sed_escape "$(systemd_exec_arg "$buildog_bin")")
env_file_sed=$(sed_escape "$(systemd_unit_path "$env_file")")
sed -e "s|@BUILDOG_BIN@|$buildog_bin_sed|" -e "s|@ENV_FILE@|$env_file_sed|" "$here/buildog-remote.service" > "$unit_dir/buildog-remote.service"
systemctl --user daemon-reload
systemctl --user enable --now buildog-remote
systemctl --user restart buildog-remote
if [ "$(loginctl show-user "$USER" -p Linger --value 2>/dev/null)" != yes ]; then
    printf 'The connector runs while you are logged in. To keep it active after logout:\n  loginctl enable-linger %s\n' "$USER"
fi
systemctl --user --no-pager --lines=0 status buildog-remote || true
printf 'Buildog will reconnect to %s automatically.\n' "$gateway"
