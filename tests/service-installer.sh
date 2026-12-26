#!/bin/sh
set -eu
umask 022

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
mkdir -p "$repo/target"
stage=$(mktemp -d "$repo/target/service-installer.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

SERVICE_TEST_ROOT=$stage
SERVICE_TEST_MOCK=$stage/mock
export SERVICE_TEST_ROOT SERVICE_TEST_MOCK
mkdir -p "$SERVICE_TEST_MOCK" "$stage/etc/systemd/system" "$stage/usr/bin" "$stage/package"

# Replace only fixed installation locations and the command search path in the test copy.
# shellcheck disable=SC2016
sed '
    s|^PATH=.*|PATH=$SERVICE_TEST_MOCK:/usr/sbin:/usr/bin:/sbin:/bin|
    s|^config_dir=.*|config_dir=$SERVICE_TEST_ROOT/etc/boxtui-core|
    s|^data_dir=.*|data_dir=$SERVICE_TEST_ROOT/var/lib/boxtui-core|
    s|^bin_dir=.*|bin_dir=$SERVICE_TEST_ROOT/usr/local/libexec/boxtui-core|
    s|^unit_dir=.*|unit_dir=$SERVICE_TEST_ROOT/etc/systemd/system|
' "$repo/packaging/systemd/install-service.sh" > "$stage/package/install-service.sh"
cp "$repo/packaging/systemd/boxtui-core.service" "$stage/package/"

cat > "$SERVICE_TEST_MOCK/command" <<'MOCK'
#!/bin/sh
set -eu
root=$SERVICE_TEST_ROOT
case ${0##*/} in
    id)
        case "$1:${2-}" in
            -u:) printf '%s\n' "${SERVICE_TEST_UID:-0}" ;;
            -u:boxtui-core) printf '%s\n' 498 ;;
            -g:boxtui-core) printf '%s\n' 499 ;;
            -nG:--)
                test "$3" = operator
                if [ -f "$root/member" ]; then
                    printf '%s\n' 'operator boxtui-core'
                else
                    printf '%s\n' operator
                fi
                ;;
            *) exit 21 ;;
        esac
        ;;
    getent)
        case "$1:$2" in
            group:boxtui-core)
                test -f "$root/group"
                printf 'boxtui-core:x:499:\n'
                ;;
            passwd:boxtui-core)
                test -f "$root/account"
                printf 'boxtui-core:x:498:499::%s/var/lib/boxtui-core:/usr/sbin/nologin\n' "$root"
                ;;
            passwd:operator) printf 'operator:x:1000:1000::/home/operator:/bin/sh\n' ;;
            *) exit 2 ;;
        esac
        ;;
    groupadd)
        test "$*" = '--system boxtui-core'
        test ! -f "$root/group"
        touch "$root/group"
        printf '%s\n' groupadd >> "$root/commands"
        ;;
    useradd)
        test "$1" = --system && test "$2" = --gid && test "$3" = boxtui-core
        test "$4" = --home-dir && test "$5" = "$root/var/lib/boxtui-core"
        test "$6" = --no-create-home && test "$7" = --shell && test "$9" = boxtui-core
        test ! -f "$root/account"
        touch "$root/account"
        printf '%s\n' useradd >> "$root/commands"
        ;;
    usermod)
        test "$*" = '-a -G boxtui-core -- operator'
        test ! -f "$root/member"
        touch "$root/member"
        printf '%s\n' usermod >> "$root/commands"
        ;;
    runuser)
        test "$1:$2:$3" = '-u:boxtui-core:--'
        shift 3
        case $1 in "$root"/etc/boxtui-core/.install.*/sing-box) ;; *) exit 22 ;; esac
        printf '%s\n' check >> "$root/commands"
        exec "$@"
        ;;
    stat)
        test "$1" = -c && test "$3" = --
        path=$4
        case $path in
            "$root"|"$root"/*) mode=$(/usr/bin/stat -c %a -- "$path") ;;
            *) mode=755 ;;
        esac
        case $2 in
            '%u %a') printf '0 %s\n' "$mode" ;;
            '%u:%g:%a')
                case $path in
                    "$root/var/lib/boxtui-core") owner=498:499 ;;
                    "$root/etc/boxtui-core"|"$root/etc/boxtui-core/config.json") owner=0:499 ;;
                    *) owner=0:0 ;;
                esac
                printf '%s:%s\n' "$owner" "$mode"
                ;;
            *) exit 23 ;;
        esac
        ;;
    chown)
        test "$1:$2" = '0:499:--'
        case $3 in "$root"/etc/boxtui-core/.install.*) ;; *) exit 24 ;; esac
        ;;
    install)
        dirs=
        if [ "$1" = -d ]; then dirs=-d; shift; fi
        test "$1" = -o && test "$3" = -g && test "$5" = -m && test "$7" = --
        mode=$6
        printf 'install %s:%s:%s\n' "$2" "$4" "$mode" >> "$root/commands"
        shift 7
        for path do
            case $path in "$root"/*) ;; *) exit 25 ;; esac
        done
        # shellcheck disable=SC2086
        exec /usr/bin/install $dirs -m "$mode" -- "$@"
        ;;
    systemctl) touch "$root/systemctl-called"; exit 26 ;;
    *) exit 27 ;;
esac
MOCK
chmod +x "$SERVICE_TEST_MOCK/command"
for name in id getent groupadd useradd usermod runuser stat chown install systemctl; do
    ln -s command "$SERVICE_TEST_MOCK/$name"
done

cat > "$stage/usr/bin/sing-box" <<'CORE'
#!/bin/sh
set -eu
test "$#" -eq 5 && test "$1" = check && test "$2" = -D && test "$4" = -c
test "$3" = "$SERVICE_TEST_ROOT/var/lib/boxtui-core"
test "$(pwd -P)" = "$3"
grep -qx 'fixture-valid-config' "$5"
CORE
chmod 0755 "$stage/usr/bin/sing-box"
printf '%s\n' fixture-invalid-config > "$stage/invalid.json"
printf '%s\n' fixture-valid-config > "$stage/config.json"

invoke() {
    sh "$stage/package/install-service.sh" --core "$stage/usr/bin/sing-box" "$@"
}

reject() {
    pattern=$1
    shift
    if invoke "$@" > "$stage/error.log" 2>&1; then
        printf 'Expected service installer to fail (%s)\n' "$pattern" >&2
        exit 1
    fi
    if ! grep -Fq "$pattern" "$stage/error.log"; then
        cat "$stage/error.log" >&2
        exit 1
    fi
}

SERVICE_TEST_UID=1000
export SERVICE_TEST_UID
reject 'root privileges' --config "$stage/config.json"
unset SERVICE_TEST_UID
chmod 0775 "$stage/usr/bin/sing-box"
reject 'protected from group/other writes' --config "$stage/config.json"
test ! -e "$stage/account"
chmod 0755 "$stage/usr/bin/sing-box"

reject 'sing-box check failed' --config "$stage/invalid.json"
test ! -e "$stage/etc/systemd/system/boxtui-core.service"
test ! -e "$stage/etc/boxtui-core/config.json"
test ! -e "$stage/usr/local/libexec/boxtui-core/sing-box"

invoke --config "$stage/config.json" > "$stage/installed.log"
grep -Fq 'sudo systemctl enable --now boxtui-core.service' "$stage/installed.log"
test ! -e "$stage/member"
test ! -e "$stage/systemctl-called"
cmp "$stage/etc/systemd/system/boxtui-core.service" "$repo/packaging/systemd/boxtui-core.service"
cmp "$stage/etc/boxtui-core/config.json" "$stage/config.json"
cmp "$stage/usr/local/libexec/boxtui-core/sing-box" "$stage/usr/bin/sing-box"
grep -qx 'install 0:499:640' "$stage/commands"
grep -qx 'install 498:499:750' "$stage/commands"
test "$(stat -c '%a' "$stage/etc/boxtui-core/config.json")" = 640
test "$(stat -c '%a' "$stage/etc/systemd/system/boxtui-core.service")" = 644
printf '%s\n' 'preserve this service data' > "$stage/var/lib/boxtui-core/marked"

invoke --config "$stage/config.json" --operator operator > /dev/null
invoke --config "$stage/config.json" --operator operator > /dev/null
test "$(grep -xc groupadd "$stage/commands")" -eq 1
test "$(grep -xc useradd "$stage/commands")" -eq 1
test "$(grep -xc usermod "$stage/commands")" -eq 1
test "$(grep -xc check "$stage/commands")" -eq 4
grep -qx 'preserve this service data' "$stage/var/lib/boxtui-core/marked"
reject 'operator account does not exist' --config "$stage/config.json" --operator unknown
reject 'refusing to replace existing' --config "$stage/invalid.json"
cmp "$stage/etc/boxtui-core/config.json" "$stage/config.json"
test ! -e "$stage/systemctl-called"

installed_unit=$stage/etc/systemd/system/boxtui-core.service
mv "$installed_unit" "$stage/saved-unit"
ln -s "$stage/saved-unit" "$installed_unit"
reject 'refusing to replace existing' --config "$stage/config.json"
test -L "$installed_unit"
cmp "$stage/saved-unit" "$repo/packaging/systemd/boxtui-core.service"

if command -v systemd-analyze >/dev/null; then
    sed "s|/usr/local/libexec/boxtui-core/sing-box|$stage/usr/bin/sing-box|g" \
        "$repo/packaging/systemd/boxtui-core.service" > "$stage/boxtui-core.service"
    systemd-analyze verify --man=no "$stage/boxtui-core.service"
fi

printf '%s\n' 'Service installation, preflight, permissions, idempotence and no-autostart checks passed.'
