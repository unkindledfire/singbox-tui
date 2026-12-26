#!/bin/sh
set -eu

PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077

service=boxtui-core
config_dir=/etc/boxtui-core
data_dir=/var/lib/boxtui-core
bin_dir=/usr/local/libexec/boxtui-core
unit_dir=/etc/systemd/system
work=
pending=

usage() {
    printf '%s\n' \
        'Usage: sudo sh install-service.sh --core /absolute/path/to/sing-box --config /path/to/config.json [--operator USER]' \
        'Installs an independent systemd service without enabling or starting it.'
}

fail() {
    printf 'boxtui service installer: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    if [ -n "$pending" ]; then
        rm -f -- "$pending"
    fi
    if [ -n "$work" ]; then
        rm -rf -- "$work"
    fi
}

check_root_owned() {
    ownership=$(stat -c '%u %a' -- "$1") || fail "cannot inspect $1"
    # stat returns two numeric fields.
    # shellcheck disable=SC2086
    set -- $ownership
    if [ "$#" -ne 2 ] || ! [ "$1" -eq 0 ] || [ "$((0$2 & 022))" -ne 0 ]; then
        fail 'trusted executable and installation paths must be root-owned and protected from group/other writes'
    fi
}

check_parent_chain() {
    directory=$1
    while [ "$directory" != / ]; do
        [ ! -L "$directory" ] || fail "symbolic link in installation or executable path: $directory"
        if [ -e "$directory" ]; then
            [ -d "$directory" ] || fail "not a directory: $directory"
            check_root_owned "$directory"
        fi
        directory=${directory%/*}
        directory=${directory:-/}
    done
}

same_or_absent() {
    if [ -e "$2" ] || [ -L "$2" ]; then
        if [ ! -f "$2" ] || [ -L "$2" ] || ! cmp -s -- "$1" "$2"; then
            fail "refusing to replace existing $2"
        fi
    fi
}

ensure_directory() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        if [ ! -d "$1" ] || [ -L "$1" ] || [ "$(stat -c '%u:%g:%a' -- "$1")" != "$2:$3:$4" ]; then
            fail "$1 must have owner UID $2, group GID $3 and mode $4"
        fi
    else
        install -d -o "$2" -g "$3" -m "$4" -- "$1"
    fi
}

publish_file() {
    same_or_absent "$1" "$2"
    if [ -e "$2" ]; then
        [ "$(stat -c '%u:%g:%a' -- "$2")" = "0:$3:$4" ] \
            || fail "$2 must be root-owned with group GID $3 and mode $4"
        return 0
    fi
    pending=$(mktemp "${2%/*}/.boxtui-core.XXXXXXXX")
    install -o 0 -g "$3" -m "$4" -- "$1" "$pending"
    ln -T -- "$pending" "$2" || fail "could not install $2 without overwriting it"
    rm -f -- "$pending"
    pending=
}

core=
config=
operator=
while [ "$#" -gt 0 ]; do
    case $1 in
        --help|-h) usage; exit 0 ;;
        --core|--config|--operator)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                fail "missing value for $1"
            fi
            case $1 in
                --core) core=$2 ;;
                --config) config=$2 ;;
                --operator) operator=$2 ;;
            esac
            shift 2
            ;;
        *) fail "unknown option: $1" ;;
    esac
done
if [ -z "$core" ] || [ -z "$config" ]; then
    usage >&2
    exit 1
fi
[ "$(uname -s)" = Linux ] || fail 'systemd service installation requires Linux'
[ "$(id -u)" -eq 0 ] || fail 'run with root privileges'
for command in getent groupadd useradd usermod runuser flock systemctl; do
    command -v "$command" >/dev/null || fail "required command not found: $command"
done
case $core in /*) ;; *) fail '--core requires an absolute path' ;; esac
core=$(readlink -e -- "$core") || fail 'sing-box executable does not exist'
if [ ! -f "$core" ] || [ ! -x "$core" ]; then
    fail 'sing-box must be a regular executable'
fi
check_parent_chain "${core%/*}"
check_root_owned "$core"
config=$(readlink -e -- "$config") || fail 'configuration does not exist'
if [ ! -f "$config" ] || [ ! -r "$config" ]; then
    fail 'configuration must be a readable regular file'
fi

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
unit=$script_dir/$service.service
if [ ! -f "$unit" ] || [ -L "$unit" ]; then
    fail 'expected a regular unit file next to the installer'
fi

if [ -n "$operator" ]; then
    case $operator in -*|*[!a-zA-Z0-9_.-]*) fail 'invalid operator account' ;; esac
    getent passwd "$operator" >/dev/null || fail 'operator account does not exist'
fi

check_parent_chain "$unit_dir"
check_parent_chain "$config_dir"
check_parent_chain "$bin_dir"
check_parent_chain "${data_dir%/*}"
[ -d "$unit_dir" ] || fail "missing systemd unit directory $unit_dir"
lock=$unit_dir/.$service.install.lock
if [ -L "$lock" ] || { [ -e "$lock" ] && [ ! -f "$lock" ]; }; then
    fail 'unexpected installer lock file type'
fi
exec 9>> "$lock"
flock -x 9

same_or_absent "$core" "$bin_dir/sing-box"
same_or_absent "$config" "$config_dir/config.json"
same_or_absent "$unit" "$unit_dir/$service.service"

if ! getent group "$service" >/dev/null; then
    groupadd --system "$service"
fi
gid=$(getent group "$service" | cut -d: -f3)
case $gid in ''|*[!0-9]*) fail 'invalid service group' ;; esac
[ "$gid" -gt 0 ] || fail 'service group cannot be root'

if ! getent passwd "$service" >/dev/null; then
    nologin=$(command -v nologin) || fail 'nologin executable not found'
    useradd --system --gid "$service" --home-dir "$data_dir" \
        --no-create-home --shell "$nologin" "$service"
fi
uid=$(id -u "$service")
home=$(getent passwd "$service" | cut -d: -f6)
login=$(getent passwd "$service" | cut -d: -f7)
if ! [ "$uid" -gt 0 ] || [ "$(id -g "$service")" != "$gid" ] || [ "$home" != "$data_dir" ]; then
    fail 'existing service account must have the dedicated group and data directory, and cannot be root'
fi
case $login in */nologin|*/false) ;; *) fail 'existing service account must have a non-login shell' ;; esac

ensure_directory "$bin_dir" 0 0 755
ensure_directory "$config_dir" 0 "$gid" 750
ensure_directory "$data_dir" "$uid" "$gid" 750

trap cleanup EXIT
trap 'exit 1' HUP INT TERM
work=$(mktemp -d "$config_dir/.install.XXXXXXXX")
chown "0:$gid" -- "$work"
chmod 0750 -- "$work"
install -o 0 -g 0 -m 0755 -- "$core" "$work/sing-box"
install -o 0 -g "$gid" -m 0640 -- "$config" "$work/config.json"
(
    cd -- "$data_dir"
    runuser -u "$service" -- "$work/sing-box" check -D "$data_dir" -c "$work/config.json"
) || fail 'sing-box check failed'

publish_file "$work/sing-box" "$bin_dir/sing-box" 0 755
publish_file "$work/config.json" "$config_dir/config.json" "$gid" 640
publish_file "$unit" "$unit_dir/$service.service" 0 644

if [ -n "$operator" ]; then
    case " $(id -nG -- "$operator") " in
        *" $service "*) ;;
        *) usermod -a -G "$service" -- "$operator" ;;
    esac
fi

printf '%s\n' 'Installed boxtui-core.service. To enable and start it, run:' \
    '  sudo systemctl daemon-reload' \
    '  sudo systemctl enable --now boxtui-core.service'
