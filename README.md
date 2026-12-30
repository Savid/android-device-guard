# android-device-guard

Lets automation use a rooted ARM64 Android phone while nobody touches it, and can lock it when
someone does. A daemon on the phone watches its inputs; a Linux PC proves its presence over USB ADB.
Use it only on your own phone with your own PC. It gives way to whoever picks the phone up.

Written for and tested on one Galaxy Note10 with LineageOS on Android 16. Other phones
need their own `inputs` file and careful testing.

The phone is **Ready** when all of these hold:

- no contact for 60 seconds (touch, S Pen tap or removal, buttons, or an attached USB or Bluetooth
  input device; pen hovering does not count);
- the enrolled PC has answered within the last 5 seconds;
- the phone is unlocked with Home in front.

Contact or loss of the PC ends Ready at once and, with `lock-on-takeover`, locks the phone.

## Options

Root-owned files, mode 0600, in `/data/adb/android-device-guard`. The daemon reads them only when it
starts. All are off by default.

| File | Effect |
|---|---|
| `lock-on-takeover` | Lock Android on contact or loss of the PC while Ready. Needs `lock.jar` and a secure screen lock |
| `stay-awake` | While Ready, keep Android awake with the panel off. Needs `lock-on-takeover` |
| `auto-unlock` | Unlock with the PIN stored on the PC. Needs `lock-on-takeover` |
| `auto-confirm` | Package names, one per line, whose PIN prompts may be answered. Needs `auto-unlock` |

**`stay-awake`:** the dark Note10 also turns its touchscreen off, so a finger does nothing until the
screen is lit. Buttons always count.

**`auto-unlock`:** unlocks after 60 seconds without contact, also after a reboot or reconnection. It
then goes Home, and also leaves an app that stayed in front for five minutes while nothing used the
screen. Patterns and locked SIMs are not supported. Set Android's screen timeout to at least two
minutes. To keep the phone locked, stop the PC service, which also locks it. Stopping
only the guard leaves it as it is.

**`auto-confirm`:** for example `org.thoughtcrime.securesms`, so Signal can export. With the prompt in
front, run `/data/adb/android-device-guard/guard confirm` as root. It returns at once; the answer
usually takes up to five seconds, at most once in 30. The PIN can then approve anything these apps
protect with it.

## Limits

- It coordinates cooperating programs. It does not stop the first touch, a root process or an
  authorized ADB host.
- With `auto-unlock`, whoever controls your PC account can unlock the phone. ADB itself is not
  encrypted: treat the cable and ports as part of the PC.
- The bootloader is unlocked. If the phone was out of your hands, stop the PC service before
  reconnecting it, since a modified phone could obtain the PIN.
- While stopped, starting, or in the 3 seconds before a restart, the guard sees no contact.
- It uses private Android interfaces. Test locking, waking and the dark panel after each OS update.

## Install

The phone needs Magisk with root allowed for the ADB shell, and USB debugging. In Developer options, use
**Revoke USB debugging authorizations**, then allow only this PC: any authorized PC can become root on
the phone. Android forgets a PC after seven days without a connection, so also turn on **Disable adb
authorization timeout**.

The PC needs Linux with systemd and `adb` on the `PATH` of its user services; storing a PIN needs systemd 258 or newer.

With automation stopped:

```sh
curl -fsSL https://raw.githubusercontent.com/Savid/android-device-guard/master/install.sh |
  bash -s -- SERIAL --inputs note10 lock-on-takeover stay-awake auto-unlock
```

This runs `setup.sh` from the latest [release](https://github.com/Savid/android-device-guard/releases),
which you can also download and run yourself.

`SERIAL` is from `adb devices`. Leave out the options you do not want. Setup installs both sides,
exchanges their keys and asks for the PIN if `auto-unlock` is on. It is safe to run again.

The inputs file lists the phone's own touchscreen, pen and buttons, one `touch`, `pen` or `buttons` and
kernel name per line, as [inputs.note10](inputs.note10) does. For another phone, run setup without `--inputs` to see the names, and list every
device a person could use. **One you leave out goes unnoticed**, so then try each of them: the last number
in the `status` file must change.

To start with the PC before login, run `loginctl enable-linger`.

| On the PC | |
|---|---|
| `~/.local/bin/android-device-guard` | The program |
| `~/.config/systemd/user/android-device-guard@.service` | Its service, one instance per phone |
| `~/.local/state/android-device-guard/` | This PC's private key and each phone's public key |
| `~/.config/credstore.encrypted/android-pin-SERIAL` | The PIN, encrypted by systemd to this PC, with its TPM if there is one |

The PIN is never stored on the phone. It must be 4 to 64 printable ASCII characters, without
spaces.

### Moving to a PC with its own service

Where `setup.sh` does not fit, such as a server with a declarative configuration, install the phone from
another PC first. Put the program `android-device-guard` on the `PATH`: the one in the release
needs no libraries, and `cargo build --locked --release` builds it without the Android tools. Then, as the account that will run it, in a private folder:

```sh
android-device-guard generate host.key
# Copy phone-SERIAL.pub here from the first PC and stop the service there. Then make this PC the phone's:
android-device-guard public host.key |
  adb -s SERIAL shell -T "su -c 'cat > /data/adb/android-device-guard/host.pub'"
adb -s SERIAL shell -T "su -c 'cd /data/adb/service.d; sh android-device-guard.sh stop; sh android-device-guard.sh'"
```

Run `android-device-guard host SERIAL` in that folder, and do not restart it on exit status 78. It takes the
PIN from the systemd credential `android-pin-SERIAL`. For a system service, encrypt that as root with
`systemd-creds encrypt --name=android-pin-SERIAL - FILE` and load it with `LoadCredentialEncrypted=`. All its adb
calls respect `ADB_SERVER_SOCKET`, and with `localfilesystem:` it waits for that server and starts none.

## Use

```sh
sh /data/adb/service.d/android-device-guard.sh stop   # until started or rebooted
sh /data/adb/service.d/android-device-guard.sh        # start
/data/adb/android-device-guard/guard pause            # 60 more seconds, without locking
```

The `status` file holds the state, end of the pause, daemon PID and last contact (times in seconds
since boot, as in `/proc/uptime`).

| State | Meaning |
|---|---|
| `Ready` | Automation may use the screen |
| `Starting`, `Human`, `Paused` | Waiting out the 60 seconds |
| `USB-offline` | No answer from the PC |
| `Waiting` | A program still holds the screen lock |
| `Locked` | Locked, or Android did not answer |
| `Needs-Home` | An app is in front |
| `Lock-failed` | Android did not confirm the lock. Automation stays paused while it retries |

**For automation clients:** take a nonblocking *shared* flock on `/data/adb/locks/screen.lock.guard`
before starting and before each request, and drop it at once. Continue only if it is **refused** as busy:
the guard is Ready. Take `screen.lock` exclusively while working and release it when permission
ends. Delete the lock files only when removing the guard. An existing marker keeps clients paused, even without a guard.

## Troubleshooting

Read `last-run.log` and `previous-run.log` in the guard folder, and
`journalctl --user -u android-device-guard@SERIAL` on the PC.

Failed unlocks are retried after 1, 2, 4, 8 and then every 16 minutes. If Android rejects the PIN
twice, the guard creates `wrong-pin` and stops trying. Store the right one with `SERIAL --pin`, as below.
Unlocking by hand also clears it once the guard is Ready.

## Upgrade, move, remove

Run the install command again with these after `bash -s --`:

- **Upgrade:** `SERIAL`. The phone locks once.
- **New PIN:** `SERIAL --pin`.
- **Another phone:** its serial, `--inputs` and options.
- **New PC:** use **Revoke USB debugging authorizations** on the phone, allow only the new PC, and use
  `SERIAL --new-pc` there.
- **Options:** setup only adds them. To turn one off, delete its file and restart the guard.
- **Remove:** stop the clients, then `systemctl --user disable --now android-device-guard@SERIAL` and stop the
  guard. On the phone, delete the boot script, `/data/adb/android-device-guard` and `screen.lock.guard`. On the
  PC, delete the files above.

## Build and release

On Linux x86_64: Rust (rustup), a C compiler with static glibc, a JDK, Android SDK platform 34,
build-tools 34.0.0 and NDK 27. Set `ANDROID_HOME` and `ANDROID_NDK_HOME` if they are elsewhere.

```sh
rustup target add aarch64-linux-android
./build.sh                                   # target/android-device-guard/ and .tar.gz
target/android-device-guard/setup.sh SERIAL
```

Set the version in `Cargo.toml` and push a tag such as `v0.0.1`: GitHub builds the archive and
attaches it to a release.

## License

[MIT](LICENSE)
