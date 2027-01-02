#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
mkdir -p target
work=$(mktemp -d "$PWD/target/installer-mirror.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) exit 1 ;;
esac

version=v1.0.2
package=boxtui-$version-linux-$arch
archive=$package.tar.gz
root=https://github.com/unkindledfire/singbox-tui/releases
official=$root/download/$version/$archive
mirror=https://v4.gh-proxy.org/$official
checksum=$root/download/$version/SHA256SUMS

mkdir -p "$work/bin" "$work/$package"
cat > "$work/$package/boxtui" <<'BINARY'
#!/bin/sh
[ "$1" = --version ] && printf '%s\n' 'boxtui 1.0.2'
BINARY
tar -C "$work" -czf "$work/$archive" "$package"
(cd "$work" && sha256sum "$archive" > SHA256SUMS)

cat > "$work/bin/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$#" -gt 1 ]; do
    case "$1" in
        -o) output=$2; shift 2 ;;
        -w|--proto|--proto-redir|--retry|--connect-timeout|--max-time) shift 2 ;;
        -q|-fsSL) shift ;;
        *) exit 1 ;;
    esac
done
printf '%s\n' "$1" >> "$TEST_CASE/calls"
case "$1" in
    "$TEST_ROOT/latest") printf '%s/tag/v1.0.2' "$TEST_ROOT" ;;
    "$TEST_CHECKSUM") cp "$TEST_FIXTURE/SHA256SUMS" "$output" ;;
    "$TEST_MIRROR")
        case "$TEST_MODE" in
            mirror-network) printf 'partial bytes' > "$output"; exit 18 ;;
            mirror-corrupt|both-corrupt) printf 'bad mirror archive' > "$output" ;;
            *) cp "$TEST_FIXTURE/$TEST_ARCHIVE" "$output" ;;
        esac
        ;;
    "$TEST_OFFICIAL")
        if [ "$TEST_MODE" = both-corrupt ]; then
            printf 'bad official archive' > "$output"
        else
            cp "$TEST_FIXTURE/$TEST_ARCHIVE" "$output"
        fi
        ;;
    *) exit 1 ;;
esac
MOCK
chmod +x "$work/bin/curl"

export TEST_FIXTURE="$work" TEST_ARCHIVE="$archive" TEST_ROOT="$root"
export TEST_CHECKSUM="$checksum" TEST_MIRROR="$mirror" TEST_OFFICIAL="$official"
run_installer() {
    mode=$1
    shift
    case_dir=$work/$mode
    mkdir -p "$case_dir/home" "$case_dir/install"
    env HOME="$case_dir/home" SHELL=/bin/sh PATH="$work/bin:$PATH" \
        TEST_CASE="$case_dir" TEST_MODE="$mode" \
        sh install.sh --install-dir "$case_dir/install" "$@" > "$case_dir/output" 2>&1
}

assert_calls() {
    expected=$1
    shift
    printf '%s\n' "$@" > "$case_dir/expected"
    diff -u "$case_dir/expected" "$case_dir/calls"
    grep -Fq "$expected" "$case_dir/output"
}

run_installer direct --version "$version"
assert_calls 'from GitHub' "$checksum" "$official"

run_installer mirror-ok --mirror
assert_calls 'via v4.gh-proxy.org' "$root/latest" "$checksum" "$mirror"
cmp "$work/$package/boxtui" "$case_dir/install/boxtui"
[ -f "$case_dir/home/.config/boxtui/path.sh" ]
manifest=$case_dir/home/.config/boxtui/install.manifest
[ "$(sed -n '1p' "$manifest")" = boxtui-install-v1 ]
[ "$(sed -n '2p' "$manifest")" = "$case_dir/install/boxtui" ]
[ "$(sed -n '3p' "$manifest")" = mirror=1 ]
grep -Fxq "$case_dir/home/.profile" "$manifest"
grep -Fqx '# boxtui PATH >>>' "$case_dir/home/.profile"
grep -Fqx '# <<< boxtui PATH' "$case_dir/home/.profile"
grep -Fq 'Start now:' "$case_dir/output"
run_installer mirror-ok --mirror
[ "$(grep -cFx '# boxtui PATH >>>' "$case_dir/home/.profile")" -eq 1 ]

for mode in mirror-network mirror-corrupt; do
    run_installer "$mode" --mirror --version "$version"
    assert_calls 'Trying GitHub.' "$checksum" "$mirror" "$official"
    cmp "$work/$package/boxtui" "$case_dir/install/boxtui"
done

mkdir -p "$work/both-corrupt/install"
printf '%s\n' 'original installation' > "$work/both-corrupt/install/boxtui"
if run_installer both-corrupt --mirror --version "$version"; then
    printf '%s\n' 'Expected the installer to reject both corrupt archives.' >&2
    exit 1
fi
assert_calls 'archive checksum verification failed' "$checksum" "$mirror" "$official"
[ "$(cat "$case_dir/install/boxtui")" = 'original installation' ]
[ ! -e "$case_dir/home/.config/boxtui/path.sh" ]

printf '%s\n' 'Installer mirror and checksum scenarios passed.'
