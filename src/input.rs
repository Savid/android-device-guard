use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
};

const BTN_TOUCH: u16 = 330;
const BTN_STYLUS: u16 = 331;
const KEY_WAKEUP: u16 = 143;
const SW_PEN_INSERTED: u16 = 15;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Touch,
    Pen,
    Buttons,
}
struct Reader {
    file: File,
    state: State,
}
struct State {
    kind: Kind,
    pressed: BTreeSet<u16>,
}
impl State {
    fn accepts(&self, code: u16) -> bool {
        match self.kind {
            Kind::Buttons => true,
            Kind::Touch => matches!(code, BTN_TOUCH | KEY_WAKEUP),
            Kind::Pen => matches!(code, BTN_TOUCH | BTN_STYLUS | 332),
        }
    }
    fn event(&mut self, ty: u16, code: u16, value: i32) -> io::Result<bool> {
        match (ty, code) {
            (0, 3) => Err(io::Error::other("input overflow")), // supervisor reopens and resyncs
            (1, k) if self.accepts(k) => {
                if value == 0 {
                    self.pressed.remove(&k);
                } else {
                    self.pressed.insert(k);
                }
                Ok(true)
            }
            (5, SW_PEN_INSERTED) if matches!(self.kind, Kind::Pen) => Ok(true),
            (3, 57) if matches!(self.kind, Kind::Touch) => Ok(true), // contact tracking ID
            (3, _) => Ok(!self.pressed.is_empty()),
            _ => Ok(false),
        }
    }
}
// A keyboard or mouse on USB or Bluetooth is someone at the phone, even if
// they never touch it. The built-in devices would not notice.
struct External {
    events: File, // inotify on /dev/input
    present: bool,
}
fn external(event: &std::ffi::OsStr) -> io::Result<bool> {
    let bus = fs::read_to_string(
        std::path::Path::new("/sys/class/input")
            .join(event)
            .join("device/id/bustype"),
    )?;
    Ok(matches!(bus.trim(), "0003" | "0005")) // BUS_USB, BUS_BLUETOOTH
}
impl External {
    fn open() -> io::Result<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: the descriptor is checked and owned from here on, and the
        // path is a valid C string.
        let events = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let events = File::from(OwnedFd::from_raw_fd(fd));
            let mask = libc::IN_CREATE | libc::IN_DELETE;
            if libc::inotify_add_watch(fd, c"/dev/input".as_ptr(), mask) < 0 {
                return Err(io::Error::last_os_error());
            }
            events
        };
        let mut new = Self {
            events,
            present: false,
        };
        new.scan()?;
        Ok(new)
    }
    fn scan(&mut self) -> io::Result<()> {
        self.present = false;
        for entry in fs::read_dir("/sys/class/input")? {
            let name = entry?.file_name();
            // A node that vanished meanwhile is no longer present.
            if name.as_encoded_bytes().starts_with(b"event") && external(&name).unwrap_or(false) {
                self.present = true;
            }
        }
        Ok(())
    }
    fn changed(&mut self) -> io::Result<bool> {
        let mut seen = false;
        let mut data = [0u8; 4096];
        loop {
            let len = match self.events.read(&mut data) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                result => result?,
            };
            seen |= created(&data[..len])
                .any(|name| external(std::ffi::OsStr::new(name)).unwrap_or(true));
        }
        self.scan()?;
        Ok(seen || self.present)
    }
}
/// Names of new event nodes. One that is already gone again still counts.
fn created(mut data: &[u8]) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        while data.len() >= 16 {
            let word = |at: usize| u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
            let (mask, len) = (word(4), word(12) as usize);
            let name = data.get(16..16 + len)?;
            data = &data[16 + len..];
            let name = std::str::from_utf8(name).ok()?.trim_end_matches('\0');
            if mask & libc::IN_CREATE != 0 && name.starts_with("event") {
                return Some(name);
            }
        }
        None
    })
}
/// The phone's own devices, one `<kind> <kernel name>` per line. Without its touchscreen or
/// its buttons, a person at the phone could go unnoticed.
fn devices(config: &str) -> Option<Vec<(Kind, &str)>> {
    let mut devices: Vec<(Kind, &str)> = Vec::new();
    for line in config.lines() {
        let (kind, name) = line.trim().split_once(' ')?;
        let kind = match kind {
            "touch" => Kind::Touch,
            "pen" => Kind::Pen,
            "buttons" => Kind::Buttons,
            _ => return None,
        };
        let name = name.trim();
        if devices.iter().any(|(_, other)| *other == name) {
            return None;
        }
        devices.push((kind, name));
    }
    let has = |kind| devices.iter().any(|(k, _)| *k == kind);
    (has(Kind::Touch) && has(Kind::Buttons)).then_some(devices)
}
pub struct Inputs(Vec<Reader>, Option<External>);
impl Inputs {
    pub fn open() -> io::Result<Self> {
        let config = crate::at("inputs", fs::read_to_string("inputs"))?;
        let devices = devices(&config).ok_or_else(|| {
            io::Error::other("inputs needs lines such as \"touch <name>\" and \"buttons <name>\"")
        })?;
        let mut readers = Vec::new();
        for (kind, name) in devices {
            let mut found = false;
            for entry in fs::read_dir("/sys/class/input")? {
                let entry = entry?;
                let node = entry.file_name();
                if !node.as_encoded_bytes().starts_with(b"event") {
                    continue;
                }
                if fs::read_to_string(entry.path().join("device/name"))?.trim() != name {
                    continue;
                }
                if found {
                    return Err(io::Error::other(format!("two input devices named {name}")));
                }
                found = true;
                let file = File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(std::path::Path::new("/dev/input").join(node))?;
                let mut state = State {
                    kind,
                    pressed: BTreeSet::new(),
                };
                let mut bits = [0u8; 96];
                // Linux EVIOCGKEY(96). Snapshot only held flags on these inputs.
                if unsafe { libc::ioctl(file.as_raw_fd(), 0x80604518u32 as _, bits.as_mut_ptr()) }
                    < 0
                {
                    return Err(io::Error::last_os_error());
                }
                for k in 0..768u16 {
                    if state.accepts(k) && bits[k as usize / 8] & (1 << (k % 8)) != 0 {
                        state.pressed.insert(k);
                    }
                }
                readers.push(Reader { file, state });
            }
            if !found {
                return Err(io::Error::other(format!("no input device named {name}")));
            }
        }
        Ok(Self(readers, Some(External::open()?)))
    }
    pub fn held(&self) -> bool {
        self.0.iter().any(|r| !r.state.pressed.is_empty())
            || self.1.as_ref().is_some_and(|e| e.present)
    }
    pub fn wait(&mut self, timeout: i32) -> io::Result<bool> {
        let mut fds = self
            .0
            .iter()
            .map(|r| libc::pollfd {
                fd: r.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .chain(self.1.iter().map(|e| libc::pollfd {
                fd: e.events.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }))
            .collect::<Vec<_>>();
        // fds is live and has exactly len initialized entries.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut active = false;
        if let Some(external) = &mut self.1
            && fds.last().is_some_and(|fd| fd.revents != 0)
        {
            active = external.changed()?;
        }
        for (r, fd) in self.0.iter_mut().zip(fds) {
            if fd.revents == 0 {
                continue;
            }
            if fd.revents != libc::POLLIN {
                return Err(io::Error::other("input disconnected"));
            }
            // arm64 struct input_event has two 64-bit time fields then type, code, value.
            let mut data = [0u8; 24 * 64];
            // A burst of hover events can fill a whole batch before a touch.
            // Drain nonblocking readers, bounding work even under continuous input.
            let mut reported = false;
            for batch in 1..=8 {
                let len = match r.file.read(&mut data) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    result => result?,
                };
                if len == 0 || len % 24 != 0 {
                    return Err(io::Error::other("invalid input record"));
                }
                for event in data[..len].as_chunks::<24>().0 {
                    reported |= r.state.event(
                        u16::from_ne_bytes([event[16], event[17]]),
                        u16::from_ne_bytes([event[18], event[19]]),
                        i32::from_ne_bytes(event[20..24].try_into().unwrap()),
                    )?;
                }
                // Check every reader even when another one reported contact.
                if reported {
                    break;
                }
                reported = batch == 8; // Cannot establish quiet at the drain limit.
            }
            active |= reported;
        }
        Ok(active)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };
    fn state(kind: Kind) -> State {
        State {
            kind,
            pressed: BTreeSet::new(),
        }
    }
    fn event(kind: u16, code: u16, value: i32) -> [u8; 24] {
        let mut data = [0; 24];
        data[16..18].copy_from_slice(&kind.to_ne_bytes());
        data[18..20].copy_from_slice(&code.to_ne_bytes());
        data[20..24].copy_from_slice(&value.to_ne_bytes());
        data
    }
    #[test]
    fn a_touchscreen_and_buttons_are_required_and_a_pen_is_not() {
        let note10 = devices(include_str!("../inputs.note10")).unwrap();
        assert_eq!(note10[1], (Kind::Pen, "sec_e-pen"));
        let two = "touch fts panel\nbuttons gpio-keys\nbuttons pmic_pwrkey\n";
        assert_eq!(devices(two).unwrap()[0], (Kind::Touch, "fts panel"));
        for bad in [
            "",
            "touch a",
            "buttons a",
            "touch a\nbuttons a",
            "touch a\nbuttons b\nmouse c",
            "touch a\nbuttons b\n\n",
            "a\nb\nc",
        ] {
            assert!(devices(bad).is_none(), "{bad:?}");
        }
    }
    fn press() -> [u8; 24] {
        event(1, BTN_TOUCH, 1)
    }
    /// A pen whose events come from the returned end.
    fn reader() -> (Inputs, UnixStream) {
        let (rx, tx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let file = File::from(OwnedFd::from(rx));
        let state = state(Kind::Pen);
        (Inputs(vec![Reader { file, state }], None), tx)
    }
    #[test]
    fn touch_after_a_full_batch_of_hover_events() {
        let (mut inputs, mut tx) = reader();
        let mut events = vec![0u8; 64 * 24];
        events.extend(press());
        tx.write_all(&events).unwrap();
        assert!(inputs.wait(0).unwrap());
        assert!(inputs.held());
    }
    #[test]
    fn activity_does_not_mask_another_reader_disconnect() {
        let (mut inputs, mut tx) = reader();
        let (other, gone) = reader();
        inputs.0.extend(other.0);
        tx.write_all(&press()).unwrap();
        drop(gone);
        assert!(inputs.wait(0).is_err());
    }
    #[test]
    fn every_touch_and_scroll_event_is_contact() {
        let mut s = state(Kind::Touch);
        assert!(s.event(3, 57, 19).unwrap());
        assert!(s.event(1, 330, 1).unwrap());
        assert!(s.event(3, 53, 120).unwrap());
        assert!(s.event(1, 330, 0).unwrap());
        assert!(s.pressed.is_empty());
        // Dropped events can hide a touch.
        assert!(s.event(0, 3, 0).is_err());
    }
    #[test]
    fn pen_removal_is_contact_but_a_waking_panel_is_not() {
        // The touchscreen reports key 455 by itself whenever the panel wakes,
        // also during an automatic unlock.
        assert!(!state(Kind::Touch).event(1, 455, 1).unwrap());
        assert!(state(Kind::Pen).event(5, SW_PEN_INSERTED, 0).unwrap());
        assert!(!state(Kind::Touch).event(5, SW_PEN_INSERTED, 0).unwrap());
    }
    #[test]
    fn new_event_nodes_are_read_from_inotify() {
        let record = |mask: u32, name: &[u8; 16]| {
            let mut data = vec![0u8; 16];
            data[4..8].copy_from_slice(&mask.to_ne_bytes());
            data[12..16].copy_from_slice(&16u32.to_ne_bytes());
            data.extend_from_slice(name);
            data
        };
        let data = [
            record(libc::IN_CREATE, b"js0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            record(libc::IN_DELETE, b"event9\0\0\0\0\0\0\0\0\0\0"),
            record(libc::IN_CREATE, b"event12\0\0\0\0\0\0\0\0\0"),
        ]
        .concat();
        assert_eq!(created(&data).collect::<Vec<_>>(), ["event12"]);
        assert_eq!(created(&data[..40]).count(), 0);
    }
    #[test]
    fn pen_hover_is_quiet() {
        let mut s = state(Kind::Pen);
        assert!(!s.event(1, 320, 1).unwrap());
        assert!(!s.event(3, 0, 100).unwrap());
        assert!(s.event(1, 331, 1).unwrap());
        assert!(s.event(1, 331, 0).unwrap());
        assert!(s.event(1, 330, 1).unwrap());
    }
    #[test]
    fn a_button_counts_until_every_one_is_released() {
        let mut s = state(Kind::Buttons);
        for (key, value, held) in [(114, 1, 1), (116, 1, 2), (114, 0, 1), (116, 0, 0)] {
            assert!(s.event(1, key, value).unwrap());
            assert_eq!(s.pressed.len(), held);
        }
    }
}
