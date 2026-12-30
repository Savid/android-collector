#!/system/bin/sh
# android-collector APK supervisor
umask 077
export PATH=/system_ext/bin:/system/bin:/system/xbin:/vendor/bin:/data/adb/magisk
directory=/data/adb/android-collector
cd "$directory" || exit 1
{
    flock -n 8 || exit 0
    until [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 5; done
    while [ -f boot.sha256 ] && [ -x /data/adb/service.d/android-collector.sh ]; do
        if [ -f watch.requested ]; then
            pid=
            if [ -s watch.pid ]; then read -r pid born <watch.pid; fi
            if [ -z "$pid" ] || [ ! /proc/"$pid"/cwd -ef . ] ||
                [ "$(awk '{print $22}' /proc/"$pid"/stat 2>/dev/null)" != "$born" ]; then
                apk=$(pm path dev.savid.androidcollector | sed -n '1s/^package://p')
                if [ -n "$apk" ]; then
                    for binary in "$(dirname "$apk")"/lib/*/libcollector.so; do
                        [ -f "$binary" ] || continue
                        directory="$directory" binary="$binary" action=resume \
                            sh ./control.sh 8>&- >/dev/null 2>>supervisor.log && break
                    done
                fi
            fi
        fi
        sleep 15
    done
} 8>supervisor.lock
