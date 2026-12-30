#!/usr/bin/env bash
# Builds target/android-device-guard/: all that setup.sh installs, for any x86_64 Linux PC.
set -euo pipefail
cd "$(dirname "$0")"
name=android-device-guard
sdk=${ANDROID_HOME:-$HOME/Android/Sdk}
tools=${ANDROID_NDK_HOME:-$sdk/ndk/27.2.12479018}/toolchains/llvm/prebuilt/linux-x86_64/bin
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$tools/aarch64-linux-android29-clang
export CC_aarch64_linux_android=$CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER
export AR_aarch64_linux_android=$tools/llvm-ar
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C target-feature=+crt-static"
cargo build --locked --release --target x86_64-unknown-linux-gnu
cargo build --locked --release --target aarch64-linux-android

mkdir -p target/lock
javac --release 8 -Xlint:-options -cp "$sdk/platforms/android-34/android.jar" -d target/lock LockScreen.java Panel.java
"$sdk/build-tools/34.0.0/d8" --release --min-api 30 --lib "$sdk/platforms/android-34/android.jar" \
    --output target/lock.jar target/lock/LockScreen.class target/lock/Panel.class

out=target/$name
rm -rf "$out" "$out.tar.gz"
mkdir "$out"
install -m 0755 setup.sh "target/x86_64-unknown-linux-gnu/release/$name" "$out/"
install -m 0755 "target/aarch64-linux-android/release/$name" "$out/guard"
install -m 0644 target/lock.jar "$name.sh" "$name@.service" inputs.note10 README.md "$out/"
{
    cat LICENSE
    echo
    echo "The programs also contain the Rust standard library (MIT, https://github.com/rust-lang/rust) and"
    echo "these crates. The one for the PC also contains the GNU C Library (LGPL-2.1-or-later,"
    echo "https://sourceware.org/glibc)."
    cargo tree --locked --prefix none --edges normal \
        --target x86_64-unknown-linux-gnu --target aarch64-linux-android | grep -Ev "^($name |$)" | sort -u |
        while read -r crate version _; do
            for file in "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$crate-${version#v}"/LICENSE*; do
                printf '\n======== %s %s: %s\n\n' "$crate" "$version" "${file##*/}"
                cat "$file"
            done
        done
} >"$out/LICENSE"
tar -C target --owner=0 --group=0 --numeric-owner -czf "$out.tar.gz" "$name"
