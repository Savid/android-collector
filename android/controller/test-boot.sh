#!/usr/bin/env bash
# Exercise the actual controller in a temporary filesystem without root or an Android device.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export directory="$tmp/collector" binary="$tmp/lib/arm64/libcollector.so"
mkdir -p "$tmp"/{service.d,assets,lib/arm64,bin}
service="$tmp/service.d/android-collector.sh"
sed "s:/data/adb/service.d:$tmp/service.d:g" control.sh >"$tmp/assets/control.sh"
cp boot.sh "$tmp/assets/"
(cd "$tmp"; jar cf base.apk assets)
cat >"$binary" <<'EOF'
#!/bin/sh
if [ "$2" = show ] && [ -f large ]; then
    head -c 70000 /dev/zero | tr '\000' x
    exit 0
fi
if [ "$2" = show ] && [ -f invalid ]; then
    echo "Malformed collector.toml" >&2
    exit 1
fi
echo '{}'
EOF
# Skip the supervisor. A blocked FIFO reader has the watch argv and cwd
# checked by running(), but cannot collect anything or make connections.
cat >"$tmp/bin/nohup" <<'EOF'
#!/bin/sh
[ "$1" != sh ] || exit 0
[ "$2" = watch ] || exit 1
echo "$$" >child.pid
exec cat watch
EOF
chmod +x "$binary" "$tmp/bin/nohup"
export PATH="$tmp/bin:$PATH"
run() { action="$1" sh "$tmp/assets/control.sh"; }
[[ $(run setup <../../deploy/collector.toml) == $'stopped\noff\n{}' ]]
[[ ! -e "$service" ]]
echo unrelated >"$service"
if run boot-on 2>/dev/null || run boot-off 2>/dev/null; then exit 1; fi
[[ $(cat "$service") == unrelated ]]
rm "$service"
[[ $(run boot-on) == $'stopped\non\n{}' ]]
cmp boot.sh "$service"
cmp "$tmp/assets/control.sh" "$directory/control.sh"
[[ -x "$service" && ! -e "$directory/watch.requested" ]]
run resume
[[ ! -e "$directory/watch.pid" ]]
# A missing process does not cancel the restart request, even across upgrades.
touch "$directory/watch.requested"
[[ $(run show) == $'requested\non\n{}' ]]
if run save 2>/dev/null; then exit 1; fi
echo '# changed' >>"$binary"
[[ $(run show) == $'requested\nstale\n{}' ]]
if run save 2>/dev/null; then exit 1; fi
if run resume; then exit 1; fi
[[ ! -e "$directory/watch.pid" ]]
touch "$directory/invalid"
[[ $(run show) == $'requested\nstale\nunavailable' ]]
[[ $(run stop) == $'stopped\nstale\nunavailable' ]]
[[ ! -e "$directory/watch.requested" ]]
[[ $(run boot-off) == $'stopped\noff\nunavailable' ]]
[[ ! -e "$service" && ! -e "$directory/boot.sha256" ]]

# A live worker remains controllable after a malformed manual edit.
rm "$directory/invalid"
[[ $(run save) == '{}' ]]
[[ $(run boot-on) == $'stopped\non\n{}' ]]
mkfifo "$directory/watch"
# A confirmation made before a manual file change cannot start the new revision.
confirmed=$(sha256sum "$directory/collector.toml" | cut -d' ' -f1)
echo '# edited while confirming' >>"$directory/collector.toml"
if printf '%s\n' "$confirmed" | run start 2>/dev/null; then exit 1; fi
[[ ! -e "$directory/watch.requested" && ! -e "$directory/watch.pid" ]]
revision=$(sha256sum "$directory/collector.toml" | cut -d' ' -f1)
trap 'run stop >/dev/null || true; rm -rf "$tmp"' EXIT
# Failure to persist restart intent must unwind the just-launched worker.
cat >"$tmp/bin/touch" <<'EOF'
#!/bin/sh
[ "$1" != watch.requested ] || exit 1
exec /usr/bin/touch "$@"
EOF
chmod +x "$tmp/bin/touch"
if run start <<<"$revision" 2>/dev/null; then exit 1; fi
rm "$tmp/bin/touch"
child=$(cat "$directory/child.pid")
for i in {1..10}; do kill -0 "$child" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$child" 2>/dev/null; then exit 1; fi
[[ ! -e "$directory/watch.pid" && ! -e "$directory/watch.requested" ]]
[[ $(run start <<<"$revision") == $'running\non\n{}' ]]
touch "$directory/large"
[[ $(run show) == $'running\non\nunavailable' ]]
rm "$directory/large"
touch "$directory/invalid"
[[ $(run show) == $'running\non\nunavailable' ]]
[[ $(run boot-off) == $'running\noff\nunavailable' ]]
[[ $(run stop) == $'stopped\noff\nunavailable' ]]
[[ ! -e "$directory/watch.requested" && ! -e "$directory/watch.pid" ]]
rm "$directory/invalid"
[[ $(run show) == $'stopped\noff\n{}' ]]

# A missing file can be recreated with the disabled template after Stop.
rm "$directory/collector.toml"
touch "$directory/watch.requested"
[[ $(run show) == $'requested\noff\nmissing' ]]
[[ $(run stop) == $'stopped\noff\nmissing' ]]
[[ $(run setup <../../deploy/collector.toml) == $'stopped\noff\n{}' ]]
cmp "$directory/collector.toml" ../../deploy/collector.toml
