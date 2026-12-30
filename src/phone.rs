//! The phone's end of the link: a relay that adb starts, and the daemon thread behind it.
use crate::{
    DIR, at, clock,
    keys::{load, peer},
    link::{self, Pin},
    say,
};
use ring::signature::Ed25519KeyPair;
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

const TTL: u64 = 5000;

fn copy(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut data = [0; 512];
    loop {
        let len = from.read(&mut data)?;
        if len == 0 {
            return Ok(());
        }
        to.write_all(&data[..len])?;
        to.flush()?;
    }
}
// Untrusted relay. It sees only signatures and sealed frames.
pub fn relay() -> io::Result<()> {
    let socket = at(
        "the guard is not running",
        UnixStream::connect(format!("{DIR}/usb.sock")),
    )?;
    let back = socket.try_clone()?;
    thread::spawn(move || {
        let _ = copy(io::stdin(), back);
        std::process::exit(0);
    });
    copy(socket, io::stdout())
}

/// What the daemon's main loop shares with the authentication thread.
#[derive(Default)]
pub struct Link {
    pub expires: AtomicU64,
    pub want_pin: AtomicBool,
    pin: Mutex<Option<Pin>>,
}
impl Link {
    pub fn take_pin(&self) -> Option<Pin> {
        self.pin.lock().unwrap().take()
    }
    pub fn cancel(&self) {
        self.want_pin.store(false, Ordering::Release);
        self.take_pin();
    }
}
fn authenticate(
    mut stream: UnixStream,
    key: &Ed25519KeyPair,
    host: &[u8],
    link: &Link,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut session = link::phone(&mut stream, key, host)?;
    loop {
        let sent = clock();
        let want = link.want_pin.load(Ordering::Acquire);
        let pin = session.ask(&mut stream, want)?;
        if clock() >= sent + TTL {
            return Err(io::Error::other("expired challenge"));
        }
        // Discard an answer to a request that was cancelled meanwhile.
        if pin.get().is_some() {
            let mut slot = link.pin.lock().unwrap();
            if link.want_pin.swap(false, Ordering::AcqRel) {
                *slot = Some(pin);
            }
        }
        link.expires.store(sent + TTL, Ordering::Release);
        // The PC speaks only when asked. Anything now means the link is gone,
        // and waiting out the interval would delay the lock.
        let mut wait = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN | libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: wait is one live, initialized entry.
        if unsafe { libc::poll(&mut wait, 1, 2000) } != 0 {
            return Err(io::Error::other("PC link closed"));
        }
    }
}
pub fn listen() -> io::Result<Arc<Link>> {
    let host = peer("host.pub")?;
    let key = load("phone.key")?;
    if let Err(e) = fs::remove_file("usb.sock")
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let server = UnixListener::bind("usb.sock")?;
    let link = Arc::new(Link::default());
    let state = link.clone();
    thread::spawn(move || {
        loop {
            match server.accept() {
                Ok((stream, _)) => {
                    if let Err(e) = authenticate(stream, &key, &host, &state) {
                        say(&format!("PC link ended: {e}"));
                    }
                    state.expires.store(0, Ordering::Release);
                    state.take_pin();
                }
                Err(_) => thread::sleep(Duration::from_millis(500)),
            }
        }
    });
    Ok(link)
}
#[cfg(test)]
mod tests {
    use super::*;
    use ring::{rand::SystemRandom, signature::KeyPair};
    #[test]
    fn permit_and_pin_need_the_enrolled_pc() {
        let new = || {
            let bytes = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
            Ed25519KeyPair::from_pkcs8(bytes.as_ref()).unwrap()
        };
        let (phone, pc, stranger) = (new(), new(), new());
        for (host_key, valid) in [(&stranger, false), (&pc, true)] {
            let state = Link::default();
            state.want_pin.store(true, Ordering::Release);
            let (a, mut b) = UnixStream::pair().unwrap();
            thread::scope(|scope| {
                let task =
                    scope.spawn(|| authenticate(a, &phone, pc.public_key().as_ref(), &state));
                let mut r = b.try_clone().unwrap();
                let sent = link::host(&mut r, &mut b, host_key, phone.public_key().as_ref())
                    .and_then(|mut session| {
                        session.answer(&mut r, &mut b, |_| Pin::new(b"2468").unwrap())
                    });
                assert_eq!(sent.is_ok(), valid);
                b.shutdown(std::net::Shutdown::Both).ok();
                assert!(task.join().unwrap().is_err());
            });
            // The permit outlives the connection here only because listen() clears it.
            assert_eq!(state.expires.load(Ordering::Acquire) > clock(), valid);
            assert_eq!(state.take_pin().is_some(), valid);
        }
    }
}
