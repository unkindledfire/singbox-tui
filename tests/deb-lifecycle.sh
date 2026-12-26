#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 5 ]]; then
    printf 'usage: %s ARCHIVE DEB VERSION ARCH DEBIAN_VERSION\n' "$0" >&2
    exit 2
fi
if [[ ! -f /.dockerenv || $(id -u) != 0 || ${BOXTUI_DISPOSABLE_DEBIAN:-} != 1 ]]; then
    printf 'Run this installation test in a disposable Debian Docker container.\n' >&2
    exit 2
fi

archive=$1
package=$2
version=$3
arch=$4
debian=$5
expected="boxtui $version"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

actual_debian=$(awk -F= '$1 == "VERSION_ID" { gsub(/"/, "", $2); print $2 }' /etc/os-release)
[[ "$actual_debian" == "$debian" ]]
[[ "$(dpkg --print-architecture)" == "$arch" ]]
[[ "$(dpkg-deb -f "$package" Package)" == boxtui ]]
[[ "$(dpkg-deb -f "$package" Architecture)" == "$arch" ]]
[[ "$(dpkg-deb -f "$package" Version)" == "$version" ]]
depends=$(dpkg-deb -f "$package" Depends)
glibc=$(sed -n 's/^.*libc6 (>= \([0-9][0-9.]*\)).*$/\1/p' <<< "$depends")
[[ -n "$glibc" ]]
dpkg --compare-versions "$glibc" le 2.36

tar -xzf "$archive" -C "$work"
archive_name=${archive##*/}
binary="$work/${archive_name%.tar.gz}/boxtui"
[[ "$("$binary" --version)" == "$expected" ]]

verify_installed() {
    [[ "$(dpkg-query -W -f='${Version}' boxtui)" == "$version" ]]
    [[ "$(/usr/bin/boxtui --version)" == "$expected" ]]
    cmp "$binary" /usr/bin/boxtui
    test -f /usr/share/doc/boxtui/copyright
    test ! -e /etc/systemd/system/boxtui-core.service
    test ! -e /lib/systemd/system/boxtui-core.service
    test ! -e /usr/lib/systemd/system/boxtui-core.service
}

dpkg --install "$package"
verify_installed
dpkg --remove boxtui
test ! -e /usr/bin/boxtui

# The first packaged release has no previous .deb. This older-version fixture
# exercises dpkg's upgrade path and the replacement of the old executable.
previous="$version~test"
dpkg-deb --raw-extract "$package" "$work/previous"
sed -i "s/^Version: .*/Version: $previous/" "$work/previous/DEBIAN/control"
printf '#!/bin/sh\nprintf "%%s\\n" "# OLD boxtui %s"\n' "$previous" > "$work/previous/usr/bin/boxtui"
touch "$work/previous/usr/share/doc/boxtui/upgrade-fixture"
dpkg-deb --root-owner-group --build "$work/previous" "$work/previous.deb"
dpkg --install "$work/previous.deb"
[[ "$(dpkg-query -W -f='${Version}' boxtui)" == "$previous" ]]
[[ "$(/usr/bin/boxtui --version)" == "# OLD boxtui $previous" ]]
dpkg --install "$package"
verify_installed
test ! -e /usr/share/doc/boxtui/upgrade-fixture

dpkg --purge boxtui
test ! -e /usr/bin/boxtui
test ! -e /usr/share/doc/boxtui
printf 'PASS Debian %s %s: archives, install, upgrade and uninstall\n' "$debian" "$arch"
