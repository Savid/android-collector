# The APK supplies directory, binary and action. Config data arrives only on stdin.
set -eu
umask 077
fail() { echo "$1" >&2; exit 1; }
if [ "$action" = setup ]; then
    if [ -e "$directory/collector.toml" ] && [ ! -f "$directory/.managed" ]; then
        fail "An existing installation is here. Its files were left alone."
    fi
    mkdir -p "$directory"
fi
cd "$directory" || fail "Set up Collector first."
{
flock -n 9 || fail "Collector is busy. Try again."
if [ "$action" = setup ]; then
    if [ -f collector.toml ] && [ ! -f .managed ]; then
        fail "An existing installation is here. Its files were left alone."
    fi
    if [ ! -f collector.toml ]; then
        cat >collector.toml.new
        test -s collector.toml.new
        mv collector.toml.new collector.toml
        touch .managed
    fi
fi
[ -f .managed ] || fail "Set up Collector first."
running() {
    [ -r watch.pid ] || return 1
    read -r pid born <watch.pid || return 1
    case "$pid" in ''|*[!0-9]*) return 1 ;; esac
    [ -n "$born" ] && [ "$(awk '{print $22}' /proc/"$pid"/stat 2>/dev/null)" = "$born" ] &&
        [ /proc/"$pid"/cwd -ef . ] &&
        [ "$(tr '\000' '\n' </proc/"$pid"/cmdline | sed -n '2p')" = watch ]
}
service=/data/adb/service.d/android-collector.sh
owned() { grep -qx '# android-collector APK supervisor' "$service" 2>/dev/null; }
pinned() {
    [ -s boot.sha256 ] && [ "$(sha256sum "$binary" | cut -d' ' -f1)" = "$(cat boot.sha256)" ]
}
case "$action" in
    setup|show) ;;
    boot-on|boot-off)
        if [ -e "$service" ] && ! owned; then
            fail "A different boot script is installed. It was left alone."
        fi
        if [ "$action" = boot-off ]; then
            rm -f boot.sha256 "$service"
        else
            [ -d /data/adb/service.d ] || fail "Boot start requires Magisk service.d."
            apk=$(dirname "$(dirname "$(dirname "$binary")")")/base.apk
            unzip -p "$apk" assets/control.sh >control.sh.new
            unzip -p "$apk" assets/boot.sh >boot.sh.new
            test -s control.sh.new && test -s boot.sh.new || fail "Incomplete APK."
            chmod 700 control.sh.new boot.sh.new
            sha256sum "$binary" >boot.digest
            cut -d' ' -f1 boot.digest >boot.sha256.new
            rm boot.digest
            mv control.sh.new control.sh
            mv boot.sha256.new boot.sha256
            mv boot.sh.new "$service"
            nohup sh "$service" 9>&- </dev/null >>supervisor.log 2>&1 &
        fi ;;
    save|test)
        if [ "$action" = save ] && { [ -f watch.requested ] || running; }; then
            fail "Stop collection before editing settings."
        fi
        exec "$binary" settings "$action" ;;
    start|resume)
        if [ "$action" = resume ]; then
            [ -f watch.requested ] || exit 0
            [ -x "$service" ] && owned && pinned || exit 1
            if running; then exit 0; fi
        fi
        if ! running; then
            if [ -f collector.log ] && [ "$(stat -c %s collector.log)" -gt 1048576 ]; then
                mv collector.log collector.log.1
            fi
            if [ "$action" = resume ]; then
                revision=$(sha256sum collector.toml | cut -d' ' -f1)
            else
                revision=$(cat)
            fi
            [ "${#revision}" = 64 ] || fail "Reload settings before starting."
            [ "$(sha256sum collector.toml | cut -d' ' -f1)" = "$revision" ] || fail "File changed. Reload before starting."
            nohup "$binary" watch --revision "$revision" 9>&- </dev/null >>collector.log 2>&1 &
            child=$!
            if stamp=$(awk '{print $22}' /proc/"$child"/stat) && [ -n "$stamp" ] &&
                echo "$child $stamp" >watch.pid && sleep 0.3 && running &&
                [ "$pid" = "$child" ] && touch watch.requested; then
                :
            else
                # Never leave an untracked child behind if publishing failed.
                if grep -Eq "^PPid:[[:space:]]*$$"'$' /proc/"$child"/status 2>/dev/null; then
                    kill "$child" 2>/dev/null || :
                fi
                rm -f watch.pid 2>/dev/null || :
                fail "Could not start. Check collector.log."
            fi
        else
            touch watch.requested
        fi ;;
    stop)
        rm -f watch.requested
        if running; then
            kill "$pid"
            for i in 1 2 3 4 5; do
                sleep 0.1
                if ! running; then break; fi
            done
            if running; then fail "Still stopping. Refresh in a moment."; fi
            rm -f watch.pid
        fi ;;
    *) fail "Unknown operation." ;;
esac
if running; then echo running
elif [ -f watch.requested ]; then echo requested
else echo stopped
fi
if [ ! -e "$service" ]; then echo off
elif ! owned; then echo external
elif [ -x "$service" ] && pinned; then echo on
else echo stale
fi
# Service controls must remain usable if a manual edit broke collector.toml.
if [ ! -e collector.toml ]; then
    echo missing
elif settings=$("$binary" settings show 2>/dev/null) &&
    [ "$(printf '%s' "$settings" | wc -c)" -le 65000 ]; then
    printf '%s\n' "$settings"
else
    echo unavailable
fi
} 9>control.lock
