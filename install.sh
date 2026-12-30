#!/usr/bin/env bash
# Downloads the latest release and runs its setup.sh with the same arguments.
set -euo pipefail

# A function, so that nothing runs before all of this has arrived.
main() {
    [[ $(uname -sm) == "Linux x86_64" ]] || { echo "This needs Linux on x86_64." >&2; exit 1; }
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    curl -fsSL https://github.com/Savid/android-device-guard/releases/latest/download/android-device-guard.tar.gz |
        tar xz -C "$dir"
    # Stdin is this script when piped into bash, and setup may ask for the PIN.
    if { : </dev/tty; } 2>/dev/null; then exec </dev/tty; else exec </dev/null; fi
    "$dir/android-device-guard/setup.sh" "$@"
}
main "$@"; exit
