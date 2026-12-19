#!/bin/sh
set -eu

release_root=https://github.com/unkindledfire/singbox-tui/releases
version=
install_dir=
use_mirror=0

usage() {
    printf '%s\n' 'Usage: install.sh [--version vMAJOR.MINOR.PATCH] [--install-dir PATH] [--mirror]' \
        'Install boxtui from GitHub Releases and add it to your shell PATH.' \
        'Defaults: latest stable release, $HOME/.local/bin.' \
        '--mirror  Try v4.gh-proxy.org for the archive, then fall back to GitHub.'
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
        --mirror) use_mirror=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done

[ "$(uname -s)" = Linux ] || fail "this installer supports Linux and WSL only"
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "supported Linux architectures are x86-64 and ARM64" ;;
esac

for command in curl tar sha256sum awk grep sed; do
    command -v "$command" >/dev/null 2>&1 || fail "$command is required"
done

[ -n "${HOME:-}" ] || fail "HOME is required to update your shell PATH"
install_dir=${install_dir:-$HOME/.local/bin}
case "$install_dir" in
    /*) ;;
    *) install_dir="$(pwd)/$install_dir" ;;
esac
case "$install_dir" in
    *:*|*'
'*) fail "the install directory cannot contain a colon or newline" ;;
esac

install_shell_path() (
    path_dir=$HOME/.config/boxtui
    hook='[ ! -r "$HOME/.config/boxtui/path.sh" ] || . "$HOME/.config/boxtui/path.sh"'
    mkdir -p -- "$path_dir"
    path_file=$(mktemp "$path_dir/.path.XXXXXXXX")
    trap 'rm -f -- "$path_file"' EXIT
    escaped_dir=$(printf '%s' "$install_dir" | sed "s/'/'\\\\''/g")
    {
        printf '%s\n' 'case :${PATH-}: in'
        printf "    *:'%s':*) ;;\n" "$escaped_dir"
        printf "    *) export PATH='%s'%s ;;\n" "$escaped_dir" '${PATH:+:$PATH}'
        printf '%s\n' 'esac'
    } > "$path_file"
    mv -fT -- "$path_file" "$path_dir/path.sh"

    add_hook() {
        if [ -f "$1" ] && grep -Fqx -- "$hook" "$1"; then
            return
        fi
        printf '\n# boxtui PATH\n%s\n' "$hook" >> "$1"
    }

    add_hook "$HOME/.profile"
    if [ -f "$HOME/.bash_profile" ]; then
        add_hook "$HOME/.bash_profile"
    elif [ -f "$HOME/.bash_login" ]; then
        add_hook "$HOME/.bash_login"
    fi
    shell=${SHELL:-}
    if [ -f "$HOME/.bashrc" ] || [ "${shell##*/}" = bash ]; then
        add_hook "$HOME/.bashrc"
    fi
    zsh_dir=${ZDOTDIR:-$HOME}
    if [ -f "$zsh_dir/.zshrc" ] || [ "${shell##*/}" = zsh ]; then
        add_hook "$zsh_dir/.zshrc"
    fi
)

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

verify_archive() (
    cd "$work" && printf '%s  %s\n' "$checksum" "$archive" | sha256sum -c -
)

download_archive() {
    if [ "$use_mirror" -eq 1 ]; then
        printf 'Downloading %s via v4.gh-proxy.org\n' "$archive"
        if download --retry 0 --connect-timeout 8 --max-time 45 \
            -o "$work/$archive" "https://v4.gh-proxy.org/$url/$archive" && verify_archive; then
            return
        fi
        printf '%s\n' 'Mirror download or checksum failed. Trying GitHub.' >&2
        : > "$work/$archive"
    fi
    printf 'Downloading %s from GitHub\n' "$archive"
    download -o "$work/$archive" "$url/$archive" || return 1
    verify_archive || fail "archive checksum verification failed"
}

download_archive

candidate=$work/boxtui
tar -xzOf "$work/$archive" -- "$package/boxtui" > "$candidate"
chmod 755 "$candidate"
actual=$("$candidate" --version) || fail "downloaded boxtui could not run"
[ "$actual" = "boxtui ${version#v}" ] || fail "expected boxtui ${version#v}, got $actual"

mv -fT -- "$candidate" "$install_dir/boxtui"
install_shell_path
printf 'Installed %s at %s\n' "$actual" "$install_dir/boxtui"
if [ "$(command -v boxtui || true)" != "$install_dir/boxtui" ]; then
    printf '%s\n' 'Run boxtui in a new shell, or reload PATH now with:' \
        '  . "$HOME/.config/boxtui/path.sh"'
fi
