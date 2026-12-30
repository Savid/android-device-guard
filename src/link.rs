// Mutually authenticated, encrypted heartbeat between the phone and its PC.
//
// Signed ephemeral X25519. Both signatures cover both identities, both
// ephemeral keys and both nonces. The phone signs first, so the PC proves
// nothing and releases nothing to a device that only copies the USB serial.
// Every later frame is sealed under a fresh session key and a strict counter.
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey},
    agreement::{EphemeralPrivateKey, UnparsedPublicKey as PeerKey, X25519, agree_ephemeral},
    digest,
    hkdf::{HKDF_SHA256, Salt},
    rand::{SecureRandom, SystemRandom},
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use std::io::{self, Read, Write};

const DOMAIN: &[u8] = b"android-device-guard/usb/v2\0";
const TAG: usize = 16;
pub const MAX_PIN: usize = 64;
const REPLY: usize = 1 + MAX_PIN;

/// Key material or a PIN. Wiped when dropped.
pub struct Secret<const N: usize>(pub [u8; N]);
impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // A plain store to memory about to be freed may be optimized out.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Length prefixed so that every reply has the same size on the wire.
pub type Pin = Secret<REPLY>;
impl Pin {
    pub fn none() -> Self {
        Secret([0; REPLY])
    }
    pub fn new(value: &[u8]) -> io::Result<Self> {
        if !(4..=MAX_PIN).contains(&value.len()) || !value.iter().all(u8::is_ascii_graphic) {
            return Err(bad("PIN must be 4 to 64 printable ASCII characters"));
        }
        let mut pin = Self::none();
        pin.0[0] = value.len() as u8;
        pin.0[1..=value.len()].copy_from_slice(value);
        Ok(pin)
    }
    pub fn get(&self) -> Option<&[u8]> {
        self.0[1..]
            .get(..self.0[0] as usize)
            .filter(|v| !v.is_empty())
    }
}

fn bad(why: &'static str) -> io::Error {
    io::Error::other(why)
}
fn array<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    r.read_exact(&mut data)?;
    Ok(data)
}

struct Half {
    key: EphemeralPrivateKey,
    hello: [u8; 64], // ephemeral public key, then nonce
}
fn half() -> io::Result<Half> {
    let rng = SystemRandom::new();
    let key = EphemeralPrivateKey::generate(&X25519, &rng).map_err(io::Error::other)?;
    let mut hello = [0; 64];
    let public = key.compute_public_key().map_err(io::Error::other)?;
    hello[..32].copy_from_slice(public.as_ref());
    rng.fill(&mut hello[32..]).map_err(io::Error::other)?;
    Ok(Half { key, hello })
}

struct Transcript(Vec<u8>);
impl Transcript {
    fn new(phone: &[u8], host: &[u8], phone_hello: &[u8; 64], host_hello: &[u8; 64]) -> Self {
        Self([DOMAIN, phone, host, phone_hello, host_hello].concat())
    }
    fn signed_by(&self, role: &[u8]) -> Vec<u8> {
        [role, &self.0].concat()
    }
    fn session(&self, own: Half, peer: &[u8; 64], phone_side: bool) -> io::Result<Session> {
        let salt = digest::digest(&digest::SHA256, &self.0);
        agree_ephemeral(own.key, &PeerKey::new(&X25519, &peer[..32]), |shared| {
            let prk = Salt::new(HKDF_SHA256, salt.as_ref()).extract(shared);
            let derive = |label: &'static [u8]| {
                prk.expand(&[label], &CHACHA20_POLY1305)
                    .map(|okm| LessSafeKey::new(UnboundKey::from(okm)))
                    .map_err(io::Error::other)
            };
            let (phone, host) = (derive(b"phone to host")?, derive(b"host to phone")?);
            let (send, receive) = if phone_side {
                (phone, host)
            } else {
                (host, phone)
            };
            Ok(Session {
                send,
                receive,
                count: 0,
            })
        })
        .map_err(io::Error::other)?
    }
}

pub struct Session {
    send: LessSafeKey,
    receive: LessSafeKey,
    count: u64,
}
impl Session {
    fn nonce(&self) -> Nonce {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.count.to_be_bytes());
        Nonce::assume_unique_for_key(nonce)
    }
    fn write(&self, w: &mut impl Write, data: &mut [u8]) -> io::Result<()> {
        let tag = self
            .send
            .seal_in_place_separate_tag(self.nonce(), Aad::empty(), data)
            .map_err(io::Error::other)?;
        w.write_all(&[data, tag.as_ref()].concat())?;
        w.flush()
    }
    fn read<const N: usize>(&self, r: &mut impl Read) -> io::Result<Secret<N>> {
        let mut data = vec![0; N + TAG];
        r.read_exact(&mut data)?;
        let mut out = Secret([0; N]);
        let plain = self
            .receive
            .open_in_place(self.nonce(), Aad::empty(), &mut data)
            .map_err(|_| bad("forged or replayed frame"))?;
        out.0.copy_from_slice(plain);
        plain.fill(0);
        Ok(out)
    }
    /// Phone: one round trip. Only the live PC can answer this counter.
    pub fn ask(&mut self, io: &mut (impl Read + Write), want_pin: bool) -> io::Result<Pin> {
        self.write(io, &mut [want_pin as u8])?;
        let pin = self.read(io)?;
        self.count += 1;
        Ok(pin)
    }
    /// PC: wait for the next heartbeat and answer it.
    pub fn answer(
        &mut self,
        r: &mut impl Read,
        w: &mut impl Write,
        reply: impl FnOnce(bool) -> Pin,
    ) -> io::Result<()> {
        let want = self.read::<1>(r)?.0[0] == 1;
        self.write(w, &mut reply(want).0)?;
        self.count += 1;
        Ok(())
    }
}

pub fn phone(
    io: &mut (impl Read + Write),
    key: &Ed25519KeyPair,
    host: &[u8],
) -> io::Result<Session> {
    let own = half()?;
    io.write_all(&own.hello)?;
    io.flush()?;
    let peer = array::<64>(io)?;
    let transcript = Transcript::new(key.public_key().as_ref(), host, &own.hello, &peer);
    io.write_all(key.sign(&transcript.signed_by(b"phone")).as_ref())?;
    io.flush()?;
    let signature = array::<64>(io)?;
    UnparsedPublicKey::new(&ED25519, host)
        .verify(&transcript.signed_by(b"host"), &signature)
        .map_err(|_| bad("this is not the enrolled PC"))?;
    transcript.session(own, &peer, true)
}

pub fn host(
    r: &mut impl Read,
    w: &mut impl Write,
    key: &Ed25519KeyPair,
    phone: &[u8],
) -> io::Result<Session> {
    let peer = array::<64>(r)?;
    let own = half()?;
    w.write_all(&own.hello)?;
    w.flush()?;
    let transcript = Transcript::new(phone, key.public_key().as_ref(), &peer, &own.hello);
    let signature = array::<64>(r)?;
    UnparsedPublicKey::new(&ED25519, phone)
        .verify(&transcript.signed_by(b"phone"), &signature)
        .map_err(|_| bad("this is not the enrolled phone; nothing was sent to it"))?;
    w.write_all(key.sign(&transcript.signed_by(b"host")).as_ref())?;
    w.flush()?;
    transcript.session(own, &peer, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, thread};

    fn key() -> Ed25519KeyPair {
        let bytes = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(bytes.as_ref()).unwrap()
    }
    type Side = io::Result<(Session, UnixStream)>;
    // Returns what each side concluded given its own key and the key it pinned.
    fn shake(
        phone_key: &Ed25519KeyPair,
        pinned_host: &[u8],
        host_key: &Ed25519KeyPair,
        pinned_phone: &[u8],
    ) -> (Side, Side) {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        thread::scope(|s| {
            let task = s.spawn(move || phone(&mut a, phone_key, pinned_host).map(|v| (v, a)));
            let mut r = b.try_clone().unwrap();
            let result = host(&mut r, &mut b, host_key, pinned_phone).map(|v| (v, b));
            drop(r);
            (task.join().unwrap(), result)
        })
    }
    #[test]
    fn pin_crosses_only_when_asked() {
        let (p, h) = (key(), key());
        let (phone, host) = shake(&p, h.public_key().as_ref(), &h, p.public_key().as_ref());
        let (mut phone, mut a) = phone.unwrap();
        let (mut host, mut b) = host.unwrap();
        for want in [false, true, false] {
            thread::scope(|s| {
                let task = s.spawn(|| phone.ask(&mut a, want).unwrap());
                let mut r = b.try_clone().unwrap();
                host.answer(&mut r, &mut b, |asked| {
                    assert_eq!(asked, want);
                    if asked {
                        Pin::new(b"2468").unwrap()
                    } else {
                        Pin::none()
                    }
                })
                .unwrap();
                let pin = task.join().unwrap();
                assert_eq!(pin.get(), want.then_some(b"2468".as_slice()));
            });
        }
    }
    #[test]
    fn a_phone_with_another_key_is_refused() {
        let (p, h, other) = (key(), key(), key());
        // A device with the right serial but the wrong key.
        let (phone, host) = shake(&other, h.public_key().as_ref(), &h, p.public_key().as_ref());
        assert!(phone.is_err() && host.is_err());
    }
    #[test]
    fn replayed_heartbeat_fails() {
        let (p, h) = (key(), key());
        let (phone, host) = shake(&p, h.public_key().as_ref(), &h, p.public_key().as_ref());
        let (phone, _a) = phone.unwrap();
        let (mut host, _b) = host.unwrap();
        let mut frame = Vec::new();
        phone.write(&mut frame, &mut [1]).unwrap();
        let mut out = Vec::new();
        host.answer(&mut frame.as_slice(), &mut out, |_| Pin::none())
            .unwrap();
        assert!(
            host.answer(&mut frame.as_slice(), &mut out, |_| panic!("released"))
                .is_err()
        );
    }
    #[test]
    fn a_malformed_pin_is_refused() {
        assert!(Pin::new(b"123").is_err());
        assert!(Pin::new(b"1234\n").is_err());
        assert!(Pin::new(&[b'1'; 65]).is_err());
        assert_eq!(Pin::new(&[b'1'; 64]).unwrap().get().unwrap().len(), 64);
        assert!(Pin::none().get().is_none());
    }
}
