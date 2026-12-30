#!/usr/bin/env bash
# Installs or upgrades the guard on this PC and one phone. Safe to run again: it keeps keys,
# options and the PIN. If it stops halfway, the PC service stays off, so the phone cannot unlock.
set -euo pipefail

usage() {
    cat >&2 <<'USAGE'
usage: setup.sh SERIAL [--inputs FILE|note10] [--pin] [--new-pc] [OPTION...]

  --inputs        the phone's touchscreen, pen and buttons, needed the first time
  --pin           ask for the phone's PIN again
  --new-pc        take over a phone that belongs to another PC
  OPTION          lock-on-takeover, stay-awake or auto-unlock
USAGE
    exit 2
}
fail() { echo "$*" >&2; exit 1; }

serial=${1:-} inputs='' new_pc='' ask='' options=()
[[ $serial =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ ]] || usage
shift
while (($#)); do
    case $1 in
        --inputs)
            inputs=${2:-}
            [[ $inputs != note10 ]] || inputs=$(dirname "$0")/inputs.note10
            [[ -f $inputs ]] || fail "No such file: $inputs"
            inputs=$(realpath "$inputs")
            shift
            ;;
        --pin) ask=1 ;;
        --new-pc) new_pc=1 ;;
        lock-on-takeover) options+=("$1") ;;
        stay-awake | auto-unlock) options+=(lock-on-takeover "$1") ;;
        *) usage ;;
    esac
    shift
done

cd "$(dirname "$0")"
name=android-device-guard
unit=$name@$serial.service
keys=${XDG_STATE_HOME:-$HOME/.local/state}/$name
config=${XDG_CONFIG_HOME:-$HOME/.config}
pin=$config/credstore.encrypted/android-pin-$serial
guard=/data/adb/$name
boot=/data/adb/service.d/$name.sh

# Runs a script from stdin as root on the phone, and only once all of it has arrived.
phone() {
    { echo "main() {"; cat; echo "}"; echo "main"; } | adb -s "$serial" shell -T "su -c sh"
}
on_phone() {
    case $(phone <<<"if [ -e $guard/$1 ]; then echo yes; else echo no; fi") in
        yes) ;;
        no) return 1 ;;
        *) fail "Lost the phone." ;;
    esac
}

[[ -f guard ]] || fail "Run ./build.sh, then target/$name/setup.sh. Releases are already built."
[[ $(phone <<<"id -u; getprop ro.product.cpu.abi" | xargs) == "0 arm64-v8a" ]] ||
    fail "No root shell on an ARM64 phone $serial. Check 'adb devices' and the root manager."
systemd-run --user --quiet --wait -- sh -c "command -v adb" ||
    fail "User services do not find adb. Its folder must be on their PATH, see 'systemctl --user show-environment'."
if [[ -z $inputs ]] && ! on_phone inputs; then
    echo "Write the phone's own touchscreen, pen and buttons to a file, like inputs.note10." >&2
    echo "It has these input devices:" >&2
    phone <<<"grep Name= /proc/bus/input/devices" >&2
    fail "Then run this again with --inputs FILE."
fi

umask 077
send=$(mktemp -d)
trap 'rm -rf "$send"' EXIT
mkdir -p "$keys" "$config/systemd/user" ~/.local/bin
[[ -e $keys/host.key ]] || ./$name generate "$keys/host.key"
./$name public "$keys/host.key" >"$send/host.pub"
if [[ -z $new_pc ]] && on_phone host.pub; then
    phone <<<"cat $guard/host.pub" | cmp -s - "$send/host.pub" ||
        fail "This phone belongs to another PC. Use --new-pc to take it over."
fi

# While Ready, a phone with lock-on-takeover locks when the PC goes.
systemctl --user disable --now "$unit" 2>/dev/null || true
sleep 6

cp guard lock.jar $name.sh "$send/"
[[ -z $inputs ]] || cp "$inputs" "$send/inputs"
(cd "$send" && sha256sum -- * >SHA256SUMS)
tar c -C "$send" . | adb -s "$serial" shell -T \
    "su -c 'rm -rf $guard/new && mkdir -p -m 700 $guard/new && tar x -C $guard/new'"
phone <<PHONE
    set -e
    trap '' HUP
    umask 077
    cd $guard/new
    sha256sum -c SHA256SUMS >/dev/null
    rm SHA256SUMS
    chown 0:0 *
    chmod 0600 *
    chmod 0700 guard $name.sh
    chmod 0400 lock.jar
    [ ! -e $boot ] || sh $boot stop >/dev/null
    mkdir -p -m 700 /data/adb/locks
    : >>/data/adb/locks/screen.lock.guard
    mv $name.sh $boot
    mv * ..
    cd ..
    rmdir new
    [ -e phone.key ] || ./guard generate phone.key
    for option in ${options[*]}; do : >>\$option; done
    sh $boot
PHONE

phone <<<"$guard/guard public $guard/phone.key" >"$send/phone.pub"
[[ $(wc -c <"$send/phone.pub") == 32 ]] || fail "The phone did not give its public key."
if [[ -e $keys/phone-$serial.pub ]]; then
    cmp -s "$send/phone.pub" "$keys/phone-$serial.pub" ||
        fail "The phone's key changed. If you did not reset it, someone else did. If you did," \
            "delete $keys/phone-$serial.pub and run this again."
else
    cp "$send/phone.pub" "$keys/phone-$serial.pub"
fi

if [[ -n $ask ]] || { [[ ! -e $pin ]] && on_phone auto-unlock; }; then
    mkdir -p "${pin%/*}"
    value=$(systemd-ask-password -n "PIN of phone $serial:")
    LC_ALL=C
    [[ $value =~ ^[[:graph:]]{4,64}$ ]] || fail "It must be 4 to 64 letters, digits or signs, without spaces."
    printf %s "$value" |
        systemd-creds --user encrypt --name="${pin##*/}" - "$send/pin"
    mv "$send/pin" "$pin"
    phone <<<"rm -f $guard/wrong-pin"
fi

install -m 0700 $name ~/.local/bin/$name
install -m 0644 $name@.service "$config/systemd/user/"
systemctl --user daemon-reload
since=$(date +%s)
systemctl --user enable --now "$unit"
for ((i = 0; i < 40; i++)); do
    if journalctl --user -u "$unit" --since "@$since" -o cat | grep -q "connected to the phone"; then
        echo "Done. The phone is Ready after 60 seconds without contact, at Home."
        exit
    fi
    sleep 1
done
journalctl --user -u "$unit" --since "@$since" -o cat >&2
fail "The PC did not connect to the phone. See also last-run.log in $guard."
