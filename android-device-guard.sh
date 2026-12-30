#!/system/bin/sh
# Magisk runs this from service.d once per boot. By hand, as root:
#   sh android-device-guard.sh stop     stop the guard until start or reboot
#   sh android-device-guard.sh          start it
umask 077
cd /data/adb/android-device-guard || exit 1
if [ "$1" = stop ]; then
    : >stopped
    # Daemon and supervisor each hold a lock for as long as they run, whatever
    # status says.
    for i in 1 2 3 4 5 6 7 8 9 10; do
        if ( flock -n 8 && flock -n 9 ) 8<>daemon.lock 9<>supervisor.lock; then
            echo "stopped"
            exit 0
        fi
        read -r _ _ pid _ <status
        case "$(readlink "/proc/$pid/exe")" in
            "$PWD/guard"*) kill "$pid" ;;
        esac
        sleep 1
    done
    echo "the guard is still running" >&2
    exit 1
fi
rm -f stopped
# Detach completely, or the terminal that started this waits for the guard.
exec </dev/null >/dev/null 2>&1
(
    trap '' HUP
    flock -n 9 || exit 0
    while [ -x ./guard ] && [ ! -e stopped ]; do
        [ ! -s last-run.log ] || mv last-run.log previous-run.log
        # Only the supervisor may hold its lock, or a new one could not start.
        ./guard daemon >last-run.log 2>&1 9>&-
        sleep 3 9>&-
    done
) 9<>supervisor.lock &
