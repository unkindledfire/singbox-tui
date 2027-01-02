#!/usr/bin/env bash
set -euo pipefail
umask 022

if [[ $# != 5 ]]; then
    printf 'usage: %s BINARY VERSION amd64|arm64 OUTPUT_DIRECTORY DOCS_DIRECTORY\n' "$0" >&2
    exit 2
fi

binary=$1
version=$2
arch=$3
output=$4
docs=$5

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'invalid package version: %s\n' "$version" >&2
    exit 2
fi
case "$arch" in
    amd64) machine='Advanced Micro Devices X86-64' ;;
    arm64) machine='AArch64' ;;
    *) printf 'unsupported Debian architecture: %s\n' "$arch" >&2; exit 2 ;;
esac

elf_machine=$(LC_ALL=C readelf -h "$binary" | awk -F': *' '/Machine:/ { print $2 }')
if [[ "$elf_machine" != "$machine" ]]; then
    printf 'ELF architecture %s does not match %s\n' "$elf_machine" "$arch" >&2
    exit 1
fi
glibc=$(
    LC_ALL=C readelf --version-info "$binary" |
        sed -n 's/.* Name: GLIBC_\([0-9][0-9.]*\) .*/\1/p' |
        sort -V | tail -1
)
if [[ -z "$glibc" ]]; then
    printf 'cannot determine GNU libc requirement\n' >&2
    exit 1
fi

mkdir -p "$output"
stage=$(mktemp -d "$output/.boxtui-deb.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
chmod 0755 "$stage"
docdir=$stage/usr/share/doc/boxtui
install -D -m 0755 "$binary" "$stage/usr/bin/boxtui"
install -D -m 0644 "$docs/README.md" "$docdir/README.md"
install -D -m 0644 "$docs/LICENSE" "$docdir/copyright"
for screen in dashboard proxies quick-import diagnostics; do
    install -D -m 0644 "$docs/assets/$screen.png" "$docdir/assets/$screen.png"
done

if [[ -d "$docs/packaging/systemd" ]]; then
    install -D -m 0755 "$docs/packaging/systemd/install-service.sh" "$docdir/systemd/install-service.sh"
    install -D -m 0644 "$docs/packaging/systemd/enable-tun" "$docdir/systemd/enable-tun"
    install -D -m 0644 "$docs/packaging/systemd/boxtui-core.service" "$docdir/systemd/boxtui-core.service"
fi

epoch=${SOURCE_DATE_EPOCH:-$(date -u +%s)}
changelog_date=$(date -u -R -d "@$epoch")
{
    printf 'boxtui (%s) stable; urgency=medium\n\n' "$version"
    printf '  * Upstream release %s.\n\n' "$version"
    printf ' -- boxtui maintainers <unkindledfire@users.noreply.github.com>  %s\n' "$changelog_date"
} | gzip -9n > "$docdir/changelog.gz"

size=$(du -sk -- "$stage/usr" | cut -f1)
mkdir -p "$stage/DEBIAN"
cat > "$stage/DEBIAN/control" <<EOF
Package: boxtui
Version: $version
Section: net
Priority: optional
Architecture: $arch
Maintainer: boxtui maintainers <unkindledfire@users.noreply.github.com>
Installed-Size: $size
Depends: libc6 (>= $glibc), libgcc-s1
Homepage: https://github.com/unkindledfire/singbox-tui
Description: Terminal interface for managing sing-box
 Manage configurations, subscriptions, runtime connections and diagnostics
 from a keyboard-driven terminal interface.
EOF

dpkg-deb --root-owner-group --build "$stage" "$output/boxtui_${version}_${arch}.deb"
