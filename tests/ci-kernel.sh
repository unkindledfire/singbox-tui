#!/bin/sh
set -eu

if [ "$#" -ne 4 ]; then
    printf '%s\n' 'Usage: sh tests/ci-kernel.sh VERSION SHA256 TEST_BINARY BOXTUI_BINARY' >&2
    exit 2
fi

version=$1
digest=$2
test_binary=$3
app=$4
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'
printf '%s\n' "$digest" | grep -Eq '^[0-9a-f]{64}$'
test -x "$test_binary"
test -x "$app"

scratch_root=${BOXTUI_CI_TMPDIR:-"$PWD/target"}
mkdir -p "$scratch_root"
scratch=$(mktemp -d "$scratch_root/kernel-check.XXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 1' HUP INT TERM

archive_name="sing-box-${version}-linux-amd64"
archive="$scratch/$archive_name.tar.gz"
curl --fail --silent --show-error --location --retry 3 --connect-timeout 15 --max-time 120 \
    --output "$archive" "https://github.com/SagerNet/sing-box/releases/download/v$version/$archive_name.tar.gz"
printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --strict -
tar -C "$scratch" -xzf "$archive" "$archive_name/sing-box"

BOXTUI_TEST_SING_BOX="$scratch/$archive_name/sing-box"
BOXTUI_BIN="$app"
export BOXTUI_TEST_SING_BOX BOXTUI_BIN
"$BOXTUI_TEST_SING_BOX" version

tests=$("$test_binary" --list --ignored)
for name in \
    config::profiles::tests::subscribed_nodes_route_templates_and_tun_pass_real_kernel_check \
    sub::tests::converted_protocols_pass_actual_kernel_check
do
    printf '%s\n' "$tests" | grep -Fx "$name: test"
    "$test_binary" --exact "$name" --ignored
done
python3 tests/managed-session.py
