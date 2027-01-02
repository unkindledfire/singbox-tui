#!/bin/sh
# Run with sh to keep the calling shell unchanged. When sourced, only PATH is updated.
if (
    installer=$(mktemp) || exit 1
    trap 'rm -f -- "$installer"' EXIT
    source_url=https://raw.githubusercontent.com/unkindledfire/singbox-tui/v1.1.0/install.sh
    digest=783e324b843366c5285b465df150109c72248bb5c70a92aface0091e6cf47e36

    fetch_installer() {
        curl -q -fsSL --proto '=https' --proto-redir '=https' \
            --connect-timeout 8 --max-time 30 -o "$installer" "$1" &&
            printf '%s  %s\n' "$digest" "$installer" | sha256sum -c -
    }

    if ! fetch_installer "https://v4.gh-proxy.org/$source_url"; then
        printf '%s\n' 'Installer mirror failed. Trying GitHub.' >&2
        fetch_installer "$source_url" || exit 1
    fi
    sh "$installer" --mirror
); then
    . "$HOME/.config/boxtui/path.sh"
else
    false
fi
