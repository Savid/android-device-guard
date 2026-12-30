//! The PC's end of the link: waits for the phone on USB, proves this PC to it, and releases
//! the PIN when the phone asks.
use crate::{
    DIR, at,
    keys::{load, peer},
    link::{self, Pin},
    say,
};
use ring::signature::Ed25519KeyPair;
use std::{
    convert::Infallible,
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const PIN_INTERVAL: Duration = Duration::from_secs(30);
const SILENCE: i32 = 30_000; // ms. The phone sends a heartbeat every two seconds.
const RETRY: Duration = Duration::from_secs(4);
const LONGEST: Duration = Duration::from_secs(30);
const OFFLINE: &str = "phone is offline to adb: reconnecting, or the cable needs a look";

/// Serves the phone for good. Returns only when its own files or credential are wrong.
pub fn host(serial: &str) -> io::Result<Infallible> {
    let key = load("host.key")?;
    let enrolled = format!("phone-{serial}.pub");
    let phone = peer(&enrolled)?;
    // A second one would look like a silent phone, and break the first one's link.
    let instance = File::open(&enrolled)?;
    at(
        "another one serves this phone",
        instance.try_lock().map_err(Into::into),
    )?;
    let mut vault = Vault::new(stored_pin(serial)?);
    let mut told = String::new();
    let mut wait = RETRY;
    loop {
        let mut connected = false;
        let Err(e) =
            attach(serial).and_then(|id| serve(&id, &key, &phone, &mut vault, || connected = true));
        if connected {
            wait = RETRY;
            told.clear();
        }
        let why = match e.kind() {
            io::ErrorKind::UnexpectedEof => {
                "no link: unplugged, or the guard is not running".into()
            }
            _ => e.to_string(),
        };
        if told != why {
            say(&why);
            told = why;
        }
        thread::sleep(wait);
        wait = (wait * 2).min(LONGEST);
    }
}

/// systemd decrypts the credential into private memory for this service only.
fn stored_pin(serial: &str) -> io::Result<Option<Pin>> {
    let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") else {
        return Ok(None);
    };
    let name = format!("android-pin-{serial}");
    match fs::read(Path::new(&dir).join(&name)) {
        Ok(bytes) => at(&name, Pin::new(bytes.trim_ascii_end())).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => at(&name, Err(e)),
    }
}

/// Releases the PIN at most once per `PIN_INTERVAL`, across connections.
struct Vault {
    pin: Option<Pin>,
    released: Option<Instant>,
    told: bool,
}
impl Vault {
    fn new(pin: Option<Pin>) -> Self {
        Self {
            pin,
            released: None,
            told: false,
        }
    }
    fn answer(&mut self, wanted: bool, now: Instant) -> Pin {
        if !wanted {
            return Pin::none();
        }
        let Some(pin) = &self.pin else {
            if !self.told {
                say("the phone asked for its PIN, but none is stored or it cannot be decrypted");
                self.told = true;
            }
            return Pin::none();
        };
        if self.released.is_some_and(|t| now - t < PIN_INTERVAL) {
            return Pin::none();
        }
        self.released = Some(now);
        say("sent the PIN to the authenticated phone");
        link::Secret(pin.0)
    }
}

/// An adb client that ends with this process, however that ends.
fn adb(args: &[&str]) -> Command {
    let mut command = Command::new("adb");
    command.args(args).stdout(Stdio::piped());
    // SAFETY: prctl is async-signal-safe and touches only the new process.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    };
    command
}
/// Runs adb while `work` reads from it.
fn with<T>(
    mut command: Command,
    work: impl FnOnce(&mut Child, ChildStdout) -> io::Result<T>,
) -> io::Result<T> {
    let mut child = at("adb", command.spawn())?;
    let out = child.stdout.take().unwrap();
    let result = work(&mut child, out);
    let _ = child.kill();
    child.wait()?;
    result
}
/// adb can go on listing a stalled phone as connected.
fn reconnect(id: &str) {
    let _ = Command::new("timeout")
        .args(["20", "adb", "-t", id, "reconnect"])
        .output();
}

/// What adb says about one phone.
struct Seen<'a> {
    state: &'a str,
    usb: bool,
    id: Option<&'a str>,
}
fn find<'a>(list: &'a str, serial: &str) -> Option<Seen<'a>> {
    list.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == serial).then_some(())?;
        Some(Seen {
            state: fields.next()?,
            usb: fields.clone().any(|s| s.starts_with("usb:")),
            id: fields
                .find_map(|s| s.strip_prefix("transport_id:"))
                .filter(|s| s.parse::<u64>().is_ok()),
        })
    })
}
fn absence(seen: Option<&Seen>) -> &'static str {
    match seen.map(|s| s.state) {
        Some("unauthorized") => "phone has not authorized this PC: unlock it and accept the prompt",
        Some("offline") => OFFLINE,
        Some("device") => "phone is connected to adb, but not over USB",
        Some("no") => "no permission to use the phone over USB: check the udev rules",
        Some(_) => "phone is not ready for adb",
        None => "phone is not connected",
    }
}
/// Fails when nothing serves a private adb socket, where adb would start a server of its own.
fn served(socket: Option<&str>) -> io::Result<()> {
    match socket.and_then(|s| s.strip_prefix("localfilesystem:")) {
        Some(path) => at("adb server", UnixStream::connect(path).map(drop)),
        None => Ok(()),
    }
}
/// Waits until the phone is ready on USB and returns its adb transport.
fn attach(serial: &str) -> io::Result<String> {
    served(std::env::var("ADB_SERVER_SOCKET").ok().as_deref())?;
    with(adb(&["track-devices", "-l"]), |_, mut out| {
        watch(&mut out, serial, SILENCE, reconnect)
    })
}
/// Reads adb's lists, one for every change: four hex digits of length, then the lines.
fn watch(
    out: &mut (impl Read + AsRawFd),
    serial: &str,
    patience: i32,
    mut reconnect: impl FnMut(&str),
) -> io::Result<String> {
    let mut told = "";
    // Only a phone that is offline is worth waking for: it can stay so after the PC slept.
    let mut stuck: Option<String> = None;
    loop {
        if let Some(id) = &stuck
            && silent(out, patience)
        {
            reconnect(id);
            continue;
        }
        let mut length = [0; 4];
        out.read_exact(&mut length)?;
        let length = std::str::from_utf8(&length)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .ok_or_else(|| io::Error::other("unexpected answer from adb"))?;
        let mut list = vec![0; length];
        out.read_exact(&mut list)?;
        let list = String::from_utf8_lossy(&list);
        let seen = find(&list, serial);
        if let Some(Seen {
            state: "device",
            usb: true,
            id: Some(id),
        }) = seen
        {
            return Ok(id.to_owned());
        }
        let why = absence(seen.as_ref());
        if told != why {
            say(why);
            told = why;
        }
        stuck = seen
            .filter(|s| s.state == "offline")
            .and_then(|s| s.id)
            .map(str::to_owned);
    }
}

/// Whether nothing arrives within `ms`.
fn silent(from: &impl AsRawFd, ms: i32) -> bool {
    let mut wait = libc::pollfd {
        fd: from.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: wait is one live, initialized entry.
    unsafe { libc::poll(&mut wait, 1, ms) == 0 }
}
/// Reads from the phone, and fails when it has been silent for too long: the USB link
/// can stall without closing, for example after the PC slept.
struct Heard<T>(T, i32);
impl<T: Read + AsRawFd> Read for Heard<T> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if silent(&self.0, self.1) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the phone stopped answering",
            ));
        }
        self.0.read(out)
    }
}

/// Answers the phone's heartbeats until the link ends.
fn serve(
    id: &str,
    key: &Ed25519KeyPair,
    phone: &[u8; 32],
    vault: &mut Vault,
    mut connected: impl FnMut(),
) -> io::Result<Infallible> {
    let guard = format!("su -c 'exec {DIR}/guard link 2>/dev/null'");
    let mut command = adb(&["-t", id, "shell", "-T", &guard]);
    command.stdin(Stdio::piped());
    let result = with(command, |child, out| {
        let mut rx = Heard(out, SILENCE);
        let mut tx = child.stdin.take().unwrap();
        let mut session = link::host(&mut rx, &mut tx, key, phone)?;
        let mut confirmed = false;
        loop {
            session.answer(&mut rx, &mut tx, |want| vault.answer(want, Instant::now()))?;
            // Only now has the phone accepted this PC as well.
            if !confirmed {
                say("connected to the phone");
                connected();
                confirmed = true;
            }
        }
    });
    // A new shell would stall as well.
    if matches!(&result, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
        reconnect(id);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_the_named_phone_on_usb_is_used_and_a_stuck_one_is_reconnected() {
        let (mut adb, mut out) = UnixStream::pair().unwrap();
        for list in [
            "",
            "B device usb:1-2 transport_id:9\n",
            "A device transport_id:2\n",
            "A no permissions (see [http://x]) usb:1-2 transport_id:3\n",
            "A offline usb:1-2 transport_id:4\n",
        ] {
            write!(adb, "{:04x}{list}", list.len()).unwrap();
        }
        let mut reconnected = Vec::new();
        let id = watch(&mut out, "A", 10, |id| {
            reconnected.push(id.to_owned());
            let list = "A device usb:1-2 transport_id:5\n";
            write!(adb, "{:04x}{list}", list.len()).unwrap();
        });
        assert_eq!((id.unwrap().as_str(), reconnected), ("5", vec!["4".into()]));
    }
    #[test]
    fn the_pin_is_released_only_when_asked_and_not_twice_in_a_row() {
        let mut vault = Vault::new(Some(Pin::new(b"2468").unwrap()));
        let start = Instant::now();
        let after =
            [(false, 0), (true, 0), (true, 29), (true, 30), (true, 31)].map(|(asked, s)| {
                vault
                    .answer(asked, start + Duration::from_secs(s))
                    .get()
                    .is_some()
            });
        assert_eq!(after, [false, true, false, true, false]);
        assert!(Vault::new(None).answer(true, start).get().is_none());
    }
    #[test]
    fn a_silent_phone_is_an_error() {
        let (_phone, out) = UnixStream::pair().unwrap();
        let e = Heard(out, 10).read(&mut [0]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }
}
