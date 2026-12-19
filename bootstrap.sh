# Source this file so the new PATH is available in the current terminal.
if (
    installer=$(mktemp) || exit 1
    trap 'rm -f -- "$installer"' EXIT
    source_url=https://raw.githubusercontent.com/unkindledfire/singbox-tui/v1.0.3/install.sh
    digest=d952e4868508cf8f0b75d383c7d0f5b183bca021b6b8806447b63076ae5d3be2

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
