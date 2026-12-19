#!/bin/sh
set -eu

release_root=https://github.com/unkindledfire/singbox-tui/releases
version=
install_dir=

usage() {
    printf '%s\n' 'Usage: install.sh [--version vMAJOR.MINOR.PATCH] [--install-dir PATH]' \
        'Install boxtui from GitHub Releases for the current user.' \
        'Defaults: latest stable release, $HOME/.local/bin.'
}

fail() {
    printf 'boxtui installer: %s\n' "$*" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] && [ -n "$2" ] || fail "--version requires a tag"
            version=$2
            shift 2
            ;;
        --install-dir)
            [ "$#" -ge 2 ] && [ -n "$2" ] || fail "--install-dir requires a directory"
            install_dir=$2
            shift 2
            ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done

[ "$(uname -s)" = Linux ] || fail "use install.ps1 on Windows"
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "supported Linux architectures are x86-64 and ARM64" ;;
esac

for command in curl tar sha256sum awk grep; do
    command -v "$command" >/dev/null 2>&1 || fail "$command is required"
done

if [ -z "$install_dir" ]; then
    [ -n "${HOME:-}" ] || fail "set HOME or pass --install-dir"
    install_dir=$HOME/.local/bin
fi
case "$install_dir" in
    /*) ;;
    *) install_dir="$(pwd)/$install_dir" ;;
esac

download() {
    curl -q --proto '=https' --proto-redir '=https' -fsSL \
        --retry 2 --connect-timeout 15 --max-time 120 "$@"
}

if [ -z "$version" ]; then
    latest=$(download -o /dev/null -w '%{url_effective}' "$release_root/latest") ||
        fail "could not find the latest release"
    case "$latest" in
        "$release_root"/tag/*) version=${latest##*/} ;;
        *) fail "unexpected latest release URL" ;;
    esac
fi
case "$version" in
    *[!v0-9.]*) fail "expected a release tag such as v1.0.0" ;;
esac
printf '%s\n' "$version" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' ||
    fail "expected a release tag such as v1.0.0"

package=boxtui-$version-linux-$arch
archive=$package.tar.gz
url=$release_root/download/$version
umask 077
mkdir -p -- "$install_dir"
work=$(mktemp -d "$install_dir/.boxtui-install.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'Downloading %s\n' "$archive"
download -o "$work/$archive" "$url/$archive"
download -o "$work/SHA256SUMS" "$url/SHA256SUMS"
checksum=$(awk -v archive="$archive" '
    $2 == archive || $2 == ("*" archive) {
        count++
        if (NF == 2 && length($1) == 64 && $1 !~ /[^[:xdigit:]]/) {
            digest = tolower($1)
        }
    }
    END { if (count != 1 || digest == "") exit 1; print digest }
' "$work/SHA256SUMS") || fail "missing or invalid checksum for $archive"

(cd "$work" && printf '%s  %s\n' "$checksum" "$archive" | sha256sum -c -) ||
    fail "archive checksum verification failed"

candidate=$work/boxtui
tar -xzOf "$work/$archive" -- "$package/boxtui" > "$candidate"
chmod 755 "$candidate"
actual=$("$candidate" --version) || fail "downloaded boxtui could not run"
[ "$actual" = "boxtui ${version#v}" ] || fail "expected boxtui ${version#v}, got $actual"

mv -fT -- "$candidate" "$install_dir/boxtui"
printf 'Installed %s at %s\n' "$actual" "$install_dir/boxtui"
if [ "$(command -v boxtui || true)" != "$install_dir/boxtui" ]; then
    printf 'Run the installed file or add %s to PATH.\n' "$install_dir"
fi
