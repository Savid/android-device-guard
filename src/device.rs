use crate::{clock, input::Inputs, link::Pin, phone::listen, say};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::Ordering,
        mpsc::{Receiver, channel},
    },
    time::{Duration, Instant},
};

const SCREEN: &str = "/data/adb/locks/screen.lock";
const INTENT: &str = "/data/adb/locks/screen.lock.intent";
const MARKER: &str = "/data/adb/locks/screen.lock.guard";
const COOLDOWN: u64 = 60_000;
const RECHECK: u64 = 15_000;
const ABANDONED: u64 = 300_000;
const UNLOCK_LIMIT: u64 = 45_000;
const SLOWEST: u32 = 5; // attempts after which the pause stops growing
const WRONG_PIN: i32 = 3; // exit status of LockScreen unlock

fn file(path: &str) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}
fn acquire(f: &File) -> io::Result<bool> {
    match f.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

struct Gate {
    marker: File,
    intent: File,
    screen: File,
    blocked: bool,
    reserved: bool,
    owned: bool,
}
impl Gate {
    fn block(&mut self) -> io::Result<()> {
        if !self.blocked {
            self.marker.unlock()?;
            self.blocked = true;
        }
        // A client may be suspended mid-acquisition. Revoke first and keep
        // processing physical input while waiting for it to yield.
        if !self.reserved {
            match self.intent.try_lock_shared() {
                Ok(()) => self.reserved = true,
                Err(TryLockError::WouldBlock) => return Ok(()),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        if !self.owned {
            self.owned = acquire(&self.screen)?;
        }
        Ok(())
    }
    fn allow(&mut self) -> io::Result<bool> {
        if !self.owned || !acquire(&self.marker)? {
            return Ok(false);
        }
        self.screen.unlock()?;
        self.intent.unlock()?;
        self.reserved = false;
        self.owned = false;
        self.blocked = false;
        Ok(true)
    }
}
fn shell(script: &str) -> Option<String> {
    answer(
        Command::new("/system/bin/sh").args(["-c", script]),
        Duration::from_secs(3),
    )
}
/// What a command prints, if it succeeds in time. Android's own `timeout` stops only the
/// shell, while a stuck dumpsys keeps the pipe open. This stops everything it started.
fn answer(command: &mut Command, limit: Duration) -> Option<String> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    let end = Instant::now() + limit;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let mut text = Vec::new();
    let complete = loop {
        let left = end.saturating_duration_since(Instant::now()).as_millis();
        let mut wait = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut part = [0; 4096];
        if left == 0 || unsafe { libc::poll(&mut wait, 1, left as i32) } <= 0 {
            break false;
        }
        match pipe.read(&mut part) {
            Ok(0) => break true,
            Ok(n) => text.extend_from_slice(&part[..n]),
            Err(_) => break false,
        }
    };
    if !complete {
        // The child is not reaped yet, so the group is still its own.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    let status = child.wait().ok()?;
    (complete && status.success()).then(|| String::from_utf8_lossy(&text).trim().to_owned())
}
// A helper must not outlive the daemon that watches for contact on its behalf,
// even if the daemon is killed outright.
fn app_process(action: &str) -> Command {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("/system/bin/app_process");
    command
        .env("CLASSPATH", "/data/adb/android-device-guard/lock.jar")
        .args(["/system/bin", "LockScreen", action])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let parent = std::process::id();
    // Only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    command
}
// Only the daemon keeps the write end. Close it on any loss of permission.
// The reader also times out independently in case the daemon stalls.
struct Awake {
    child: Option<Child>,
    next: u64,
}
impl Awake {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
        self.next = 0;
    }

    fn renew(&mut self, now: u64) -> io::Result<()> {
        if now < self.next {
            return Ok(());
        }
        self.next = now + 2000;
        if let Some(child) = &mut self.child
            && child.try_wait()?.is_some()
        {
            self.child = None;
            self.next = now + 30_000;
            return Err(io::Error::other("wake helper exited"));
        }
        if self.child.is_none() {
            self.child = Some(app_process("awake").spawn()?);
        }
        self.child
            .as_mut()
            .and_then(|child| child.stdin.as_mut())
            .ok_or_else(|| io::Error::other("missing wake pipe"))?
            .write_all(b".")
    }
}

fn keyguard() -> Option<String> {
    shell("dumpsys window policy | grep -E '^[[:space:]]*showing=' | head -n 1")
}

// Only the keyguard's own state proves the result. The helper's error output
// goes to the log, where a missing or outdated lock.jar explains itself.
fn request_lock() {
    let _ = Command::new("/system/bin/timeout")
        .args(["3", "/system/bin/app_process", "/system/bin", "LockScreen"])
        .env("CLASSPATH", "/data/adb/android-device-guard/lock.jar")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status();
}

// A lock request is edge triggered. A person must be free to enter their
// credential without each digit sending the phone back to the lock screen.
fn lock_screen() -> io::Result<()> {
    // Lock before asking anything. Android can take seconds to answer.
    request_lock();
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if keyguard().as_deref() == Some("showing=true") {
            return Ok(());
        }
    }
    Err(io::Error::other("Android did not confirm screen lock"))
}

// Stopping an unlock halfway races with Android still checking the PIN. Lock
// even if the keyguard is up, then require it to stay up for two seconds.
fn lock_firmly() -> io::Result<()> {
    request_lock();
    let mut steady = 0;
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(400));
        if keyguard().as_deref() == Some("showing=true") {
            steady += 1;
            if steady == 5 {
                return Ok(());
            }
        } else {
            steady = 0;
            request_lock();
        }
    }
    Err(io::Error::other("Android did not confirm screen lock"))
}

// Survives a crash or power cut immediately after the call returns.
fn durable(path: &Path, text: &str) -> io::Result<()> {
    let temp = path.with_extension("new");
    let mut out = File::create(&temp)?;
    out.write_all(text.as_bytes())?;
    out.sync_all()?;
    fs::rename(&temp, path)?;
    File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()
}
fn discard(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// Two root-only files outlive the daemon and a reboot. "unlocking" exists while
// the PIN is being typed, so an attempt that was cut off is not repeated at full
// speed. "wrong-pin" means Android rejected the PIN: trying it again would only
// make Android refuse the right one for longer. Removing it allows a new attempt.
const UNLOCKING: &str = "./unlocking";
const REJECTED: &str = "./wrong-pin";
// Longer than the PC waits before it releases the PIN again.
const PIN_WAIT: u64 = 40_000;

/// Android gives the same answer when its security chip fails for a moment, so only a
/// second rejection settles that the PIN is wrong.
fn reject(wrongs: &mut u32) -> io::Result<()> {
    *wrongs += 1;
    if *wrongs > 1 {
        durable(Path::new(REJECTED), "")?;
    }
    Ok(())
}

/// Pause before the next automatic unlock: 1, 2, 4, 8, then 16 minutes.
fn backoff(tries: u32) -> u64 {
    COOLDOWN << (tries.clamp(1, SLOWEST) - 1)
}

// Android is unlocked on this daemon's authority: Ready, or on the way there
// after an automatic unlock. Contact, PC loss or our own failure must lock it.
// The file lets the next daemon finish that job in the same boot.
struct Session {
    path: PathBuf,
    active: bool,
    boot: String,
}
impl Session {
    fn load(dir: &Path, boot: String) -> Self {
        let path = dir.join("session");
        let active = fs::read_to_string(&path).is_ok_and(|s| s == boot);
        Self { path, active, boot }
    }
    fn begin(&mut self) -> io::Result<()> {
        self.active = true;
        durable(&self.path, &self.boot)
    }
    fn end(&mut self) -> io::Result<()> {
        if self.active {
            discard(&self.path)?;
            self.active = false;
        }
        Ok(())
    }
}

/// Returns (new event, any contact). A button held down is contact without events.
fn contact(inputs: &mut Inputs, timeout: i32) -> io::Result<(bool, bool)> {
    let physical = inputs.wait(timeout)?;
    Ok((physical, physical || inputs.held()))
}

// SystemUI reports a locked SIM through the same policy dump. Never type the
// phone's PIN at a SIM prompt, and wait until Android can answer at all.
fn can_unlock() -> bool {
    shell(
        "[ \"$(getprop sys.boot_completed)\" = 1 ] && dumpsys window policy | grep -q mSimSecure=false",
    )
    .is_some()
}

// A helper with the PIN: "unlock" for the keyguard, "confirm" for a prompt.
struct Unlock {
    child: Child,
    deadline: u64,
}
impl Unlock {
    // The PIN goes through a pipe, never through arguments or a file.
    fn start(action: &str, pin: &Pin, now: u64) -> io::Result<Self> {
        let mut child = app_process(action).spawn()?;
        if let (Some(mut pipe), Some(value)) = (child.stdin.take(), pin.get()) {
            pipe.write_all(value)?;
        }
        Ok(Self {
            child,
            deadline: now + UNLOCK_LIMIT,
        })
    }
    /// Exit status once finished. A helper that hangs or dies counts as -1.
    fn poll(&mut self, now: u64) -> io::Result<Option<i32>> {
        if let Some(status) = self.child.try_wait()? {
            return Ok(Some(status.code().unwrap_or(-1)));
        }
        Ok((now >= self.deadline).then_some(-1))
    }
}
impl Drop for Unlock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn takeover(armed: bool, physical: bool, connected: bool) -> bool {
    armed && (physical || !connected)
}

/// The lock state, and if unlocked whether Home is in front. These questions can take Android
/// seconds, and a touch must not wait for the answers.
fn look() -> Receiver<(Option<String>, Option<bool>)> {
    aside(|| {
        let policy = keyguard();
        let open = policy.as_deref() == Some("showing=false");
        (policy, open.then(home_in_front).flatten())
    })
}
fn aside<T: Send + 'static>(ask: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(ask());
    });
    rx
}
fn press_home() {
    aside(|| shell("input keyevent 3"));
}
fn home_in_front() -> Option<bool> {
    let home = shell(
        "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME | tail -n 1",
    )?;
    Some(home.split_once('/')?.0 == package(&top()?)?)
}
fn top() -> Option<String> {
    shell(
        "dumpsys activity activities | grep -E 'topResumedActivity=|mResumedActivity:' | head -n 1",
    )
}
fn package(top: &str) -> Option<&str> {
    Some(top.split_once(" u0 ")?.1.split_once('/')?.0)
}

// The app in front asked Android to confirm the screen lock. Any app can name a
// window like this, but the helper types only into windows of System UI.
fn prompted(focus: &str, top: &str, allowed: &str) -> bool {
    focus.ends_with(" BiometricPrompt}")
        && package(top).is_some_and(|app| allowed.lines().any(|line| line.trim() == app))
}
// Informational only. A full disk must not stop the daemon from locking.
fn publish(old: &mut String, last_input: u64, why: &str, until: u64) {
    let value = format!(
        "{why} {} {} {last_input}\n",
        until.div_ceil(1000),
        std::process::id()
    );
    if *old != value
        && fs::write("status.new", &value)
            .and_then(|()| fs::rename("status.new", "status"))
            .is_ok()
    {
        *old = value;
    }
}
// The status words are a fixed interface. Say why in the log, once per change.
fn explain(old: &mut &'static str, why: &'static str) {
    if *old != why {
        if !why.is_empty() {
            say(why);
        }
        *old = why;
    }
}
fn asks_for_pin(allowed: &str) -> Receiver<bool> {
    let allowed = allowed.to_owned();
    aside(move || {
        !allowed.is_empty()
            && shell("dumpsys window | grep mCurrentFocus= | tail -n 1")
                .zip(top())
                .is_some_and(|(focus, top)| prompted(&focus, &top, &allowed))
    })
}
/// Take a request that a command of ours left as a file.
fn requested(name: &str) -> io::Result<bool> {
    match fs::remove_file(name) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
fn reason(now: u64, until: u64, expiry: u64) -> Option<&'static str> {
    if now < until {
        Some("Human")
    } else if now >= expiry {
        Some("USB-offline")
    } else {
        None
    }
}
pub fn run() -> io::Result<()> {
    let instance = file("daemon.lock")?;
    instance.try_lock()?;
    let lock_enabled = Path::new("lock-on-takeover").try_exists()?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let mut session = Session::load(Path::new("."), boot);
    session.active &= lock_enabled;
    // Replace the previous daemon's PID, and queue contact from here on.
    publish(&mut String::new(), 0, "Starting", 0);
    let inputs = Inputs::open();
    // A previous daemon died while responsible for an unlocked phone. Finish
    // locking before anything else can fail. If that does not work, the
    // session stays active and the main loop keeps trying.
    let mut lock_failed = false;
    if session.active {
        match lock_firmly() {
            Ok(()) => session.end()?,
            Err(e) => {
                say(&e.to_string());
                lock_failed = true;
            }
        }
    }
    let result = inputs.and_then(|i| serve(i, &mut session, lock_enabled, lock_failed));
    // The permit and any helper are already gone here.
    if session.active && lock_firmly().is_ok() {
        let _ = session.end();
    }
    result
}
fn serve(
    mut inputs: Inputs,
    session: &mut Session,
    lock_enabled: bool,
    mut lock_failed: bool,
) -> io::Result<()> {
    if lock_enabled {
        // Find out now, not when someone picks up the phone.
        crate::at("lock.jar", File::open("lock.jar"))?;
    }
    let mut gate = Gate {
        marker: file(MARKER)?,
        intent: file(INTENT)?,
        screen: file(SCREEN)?,
        blocked: false,
        reserved: false,
        owned: false,
    };
    gate.block()?;
    let mut previous = String::new();
    let mut last_input = 0;
    let mut cause = "Starting";
    publish(&mut previous, last_input, cause, 0);
    let link = listen()?;
    // Do not lose a human's cooldown if the supervisor had to restart us.
    let mut until = clock() + COOLDOWN;
    let mut next_check = 0;
    let stay_awake = lock_enabled && Path::new("stay-awake").try_exists()?;
    let mut awake = Awake {
        child: None,
        next: 0,
    };
    let auto = lock_enabled && Path::new("auto-unlock").try_exists()?;
    // The apps whose request for the screen lock is answered with the PIN.
    let allowed = match fs::read_to_string("auto-confirm") {
        Ok(list) if auto => list,
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => String::new(),
    };
    let mut confirm: Option<Unlock> = None;
    let mut unlock: Option<Unlock> = None;
    // Attempts since last Ready. One that was cut off starts at the longest pause.
    let mut tries = 0;
    let mut retry = 0;
    if Path::new(UNLOCKING).try_exists()? {
        tries = SLOWEST;
        retry = clock() + backoff(tries);
    }
    let mut relock = 0;
    let mut away = 0; // when another app was first seen left in front
    let mut looking = None;
    // Whether the prompt in front may get the PIN, and the PIN once it is here.
    let mut prompting: Option<(Receiver<bool>, Option<Pin>)> = None;
    let mut checking = None; // the lock state, after the helper says it unlocked
    let mut wrongs = 0;
    let mut asked = 0;
    let mut told = "";
    loop {
        let timeout = if gate.blocked && !gate.owned { 50 } else { 250 };
        let (physical, touched) = contact(&mut inputs, timeout)?;
        let now = clock();
        if touched {
            if physical {
                last_input = now / 1000;
            }
            cause = "Human";
            until = now + COOLDOWN;
        } else if requested("pause")? {
            cause = "Paused";
            until = now + COOLDOWN;
        }
        // Contact may be long over and the PC still here. An unlocked phone in
        // our care is reason enough to try again.
        if lock_failed && now >= relock {
            if lock_firmly().is_ok() {
                say("locked after an earlier failure");
                session.end()?;
                lock_failed = false;
            }
            relock = clock() + 5000;
        }
        let expiry = link.expires.load(Ordering::Acquire);
        if let Some(why) = reason(now, until, expiry) {
            let checked = checking.take().is_some();
            let interrupted = unlock.take().is_some() || checked; // stops the helper
            confirm = None;
            requested("confirm")?; // too late for this one
            let was_ready = !gate.blocked;
            gate.block()?;
            looking = None;
            prompting = None;
            awake.stop();
            link.cancel();
            asked = 0;
            if interrupted || takeover(session.active, touched, now < expiry) {
                let result = if interrupted {
                    lock_firmly()
                } else {
                    lock_screen()
                };
                match result {
                    // Edge triggered: once locked, a person may type a PIN.
                    Ok(()) => {
                        session.end()?;
                        lock_failed = false;
                    }
                    Err(e) => {
                        say(&e.to_string());
                        lock_failed = true;
                    }
                }
                if interrupted {
                    retry = clock() + backoff(tries);
                    discard(Path::new(UNLOCKING))?;
                }
            } else if was_ready || cause == "Paused" {
                // An operator's pause hands the unlocked phone over.
                session.end()?;
            }
            if lock_failed {
                publish(&mut previous, last_input, "Lock-failed", 0);
            } else if now < until {
                publish(&mut previous, last_input, cause, until);
            } else {
                publish(&mut previous, last_input, why, 0);
            }
            next_check = 0;
            continue;
        }
        if lock_failed {
            looking = None;
            publish(&mut previous, last_input, "Lock-failed", 0);
            continue;
        }
        if !gate.blocked {
            if let Some(attempt) = &mut confirm {
                if let Some(status) = attempt.poll(now)? {
                    confirm = None;
                    if status == 0 {
                        wrongs = 0;
                    } else if status == WRONG_PIN {
                        reject(&mut wrongs)?;
                        retry = clock() + backoff(SLOWEST);
                    }
                    say(&match status {
                        0 => "answered a prompt with the PIN from the PC".to_owned(),
                        _ => format!("answering a prompt failed with status {status}"),
                    });
                }
            } else if let Some((rx, pin)) = prompting.take() {
                match (rx.try_recv(), pin) {
                    (Err(_), pin) => prompting = Some((rx, pin)),
                    (Ok(true), Some(pin)) => {
                        confirm = Some(Unlock::start("confirm", &pin, clock())?);
                    }
                    (Ok(true), None) => {
                        link.want_pin.store(true, Ordering::Release);
                        asked = now;
                    }
                    (Ok(false), _) => {
                        say("not answering: no prompt of an app in auto-confirm is in front");
                    }
                }
            } else if asked != 0 {
                if let Some(pin) = link.take_pin() {
                    asked = 0;
                    prompting = Some((asks_for_pin(&allowed), Some(pin)));
                } else if now - asked > PIN_WAIT {
                    say("the PC has not sent a PIN: is one stored there?");
                    link.cancel();
                    asked = 0;
                }
            } else if requested("confirm")? {
                if now < retry || Path::new(REJECTED).try_exists()? {
                    say("not answering a prompt: Android rejected the stored PIN");
                } else {
                    prompting = Some((asks_for_pin(&allowed), None));
                }
            }
            // Something other than contact, such as another client's sleep key,
            // can lock Android. Stop inviting clients to a locked screen.
            if now >= next_check && looking.is_none() {
                looking = Some(look());
            }
            if let Some((policy, home)) = looking.as_ref().and_then(|rx| rx.try_recv().ok()) {
                looking = None;
                next_check = now + RECHECK;
                if policy.as_deref() == Some("showing=true") {
                    say("Android locked itself while Ready");
                    gate.block()?;
                    awake.stop();
                    session.end()?;
                    confirm = None;
                    prompting = None;
                    link.cancel();
                    asked = 0;
                    next_check = 0;
                    continue;
                }
                // An interrupted visit can leave its app in front, and then
                // no other visit starts. Nobody is here to press Home.
                if auto && home == Some(false) && acquire(&gate.screen)? {
                    if away == 0 {
                        away = now;
                    } else if now - away >= ABANDONED {
                        say("returning to Home from an abandoned app");
                        press_home();
                        away = 0;
                    }
                    gate.screen.unlock()?;
                } else {
                    away = 0;
                }
            }
            if stay_awake && let Err(e) = awake.renew(now) {
                say(&format!("could not hold display awake: {e}"));
            }
            continue;
        }
        gate.block()?;
        if !gate.owned {
            publish(&mut previous, last_input, "Waiting", 0);
            continue;
        }
        let mut failed = None;
        if let Some(attempt) = &mut unlock {
            match attempt.poll(now)? {
                None => continue,
                // Trust Android rather than the helper, which may be out of date.
                Some(0) => checking = Some(aside(keyguard)),
                Some(status) => failed = Some(status),
            }
            unlock = None;
        }
        if let Some(rx) = &checking {
            let Ok(policy) = rx.try_recv() else {
                continue;
            };
            checking = None;
            if policy.as_deref() == Some("showing=false") {
                say("unlocked Android with the PIN from the PC");
                discard(Path::new(UNLOCKING))?;
                next_check = 0;
                continue;
            }
            failed = Some(0);
        }
        if let Some(status) = failed {
            say(&format!("automatic unlock failed with status {status}"));
            // First, or a failure to lock could lead to a second wrong attempt.
            retry = clock() + backoff(tries);
            if status == WRONG_PIN {
                reject(&mut wrongs)?;
                retry = clock() + backoff(SLOWEST);
            }
            if let Err(e) = lock_firmly() {
                say(&e.to_string());
                lock_failed = true;
                continue;
            }
            session.end()?;
            discard(Path::new(UNLOCKING))?;
            continue;
        }
        if looking.is_none() {
            if now >= next_check {
                looking = Some(look());
            }
            continue;
        }
        let Some((policy, home)) = looking.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            continue;
        };
        looking = None;
        next_check = now + 3000;
        match home {
            Some(true) => {
                // Input may have arrived while the system services replied.
                // The next pass handles it, locking first if necessary.
                if contact(&mut inputs, 0)?.1 {
                    last_input = clock() / 1000;
                    cause = "Human";
                    until = clock() + COOLDOWN;
                    if session.active {
                        lock_screen()?; // on error run() locks again
                        session.end()?;
                    }
                    continue;
                }
                if requested("pause")? {
                    cause = "Paused";
                    until = clock() + COOLDOWN;
                    continue;
                }
                if link.expires.load(Ordering::Acquire) > clock() && gate.allow()? {
                    if lock_enabled {
                        session.begin()?;
                    }
                    link.cancel();
                    // However it was unlocked, the past attempts are settled.
                    discard(Path::new(UNLOCKING))?;
                    discard(Path::new(REJECTED))?;
                    tries = 0;
                    wrongs = 0;
                    retry = 0;
                    asked = 0;
                    explain(&mut told, "");
                    next_check = clock() + RECHECK;
                    away = 0;
                    publish(&mut previous, last_input, "Ready", 0);
                }
            }
            Some(false) => {
                // Only after our own unlock. Never move a person off their app.
                if session.active {
                    press_home();
                }
                publish(&mut previous, last_input, "Needs-Home", 0);
            }
            None => {
                publish(&mut previous, last_input, "Locked", 0);
                if !auto {
                    continue;
                }
                match policy.as_deref() {
                    Some("showing=true") => {}
                    Some(_) => {
                        explain(&mut told, "cannot tell which app is in front");
                        continue;
                    }
                    None => {
                        explain(&mut told, "cannot read the lock state from Android");
                        continue;
                    }
                }
                if Path::new(REJECTED).try_exists()? {
                    explain(
                        &mut told,
                        "Android rejected the PIN: store the right one, then remove the file wrong-pin",
                    );
                    continue;
                }
                if now < retry {
                    continue;
                }
                if !can_unlock() {
                    explain(
                        &mut told,
                        "waiting for Android to start, or the SIM is locked",
                    );
                    continue;
                }
                let Some(pin) = link.take_pin() else {
                    link.want_pin.store(true, Ordering::Release);
                    if asked == 0 {
                        asked = now;
                    } else if now - asked > COOLDOWN {
                        explain(&mut told, "the PC has not sent a PIN: is one stored there?");
                    }
                    continue;
                };
                asked = 0;
                // Contact during the checks above belongs to the next round.
                if contact(&mut inputs, 0)?.1 {
                    last_input = clock() / 1000;
                    cause = "Human";
                    until = clock() + COOLDOWN;
                    continue;
                }
                // Both files first: a crash from here on ends locked and cannot
                // turn into a fast loop of PIN attempts.
                session.begin()?;
                durable(Path::new(UNLOCKING), "")?;
                tries += 1;
                unlock = Some(Unlock::start("unlock", &pin, clock())?);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("guard-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        path
    }
    #[test]
    fn a_stuck_question_is_dropped_with_everything_it_started() {
        let ask = |script: &str| {
            let start = Instant::now();
            let text = answer(
                Command::new("sh").args(["-c", script]),
                Duration::from_millis(300),
            );
            assert!(start.elapsed() < Duration::from_secs(5));
            text
        };
        assert_eq!(ask("echo yes"), Some("yes".into()));
        assert_eq!(ask("echo no; exit 1"), None);
        assert_eq!(ask("sleep 20 | cat"), None);
        assert_eq!(ask("sleep 20 & echo early"), None);
    }
    #[test]
    fn unlock_attempts_slow_down_but_never_stop() {
        let minutes = [1, 2, 5, 6, u32::MAX].map(|tries| backoff(tries) / 60_000);
        assert_eq!(minutes, [1, 2, 16, 16, 16]);
    }
    #[test]
    fn only_prompts_of_listed_apps_get_the_pin() {
        let focus = "mCurrentFocus=Window{74e049b u0 BiometricPrompt}";
        let top = "topResumedActivity=ActivityRecord{1 u0 org.example.chat/.Settings t9}";
        assert!(prompted(focus, top, "org.other\norg.example.chat\n"));
        for (focus, top, allowed) in [
            (focus, top, "org.example"),
            (focus, top, ""),
            (focus, "", "org.example.chat"),
            ("mCurrentFocus=null", top, "org.example.chat"),
        ] {
            assert!(!prompted(focus, top, allowed), "{focus} {top} {allowed}");
        }
    }
    #[test]
    fn a_restarted_daemon_finishes_only_this_boots_session() {
        let dir = folder("session");
        let load = |boot: &str| Session::load(&dir, boot.into());
        assert!(!load("one").active);
        load("one").begin().unwrap();
        assert!(load("one").active);
        assert!(!load("two").active);
        load("one").end().unwrap();
        assert!(!load("one").active);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn cooldown_and_heartbeat_are_both_required() {
        assert_eq!(reason(70, 71, 100), Some("Human"));
        assert_eq!(reason(71, 71, 71), Some("USB-offline"));
        assert_eq!(reason(71, 71, 72), None);
    }
    #[test]
    fn revocation_precedes_acquisition() {
        let path = folder("gate");
        let open = |name: &str| file(path.join(name).to_str().unwrap()).unwrap();
        let mut gate = Gate {
            marker: open("guard"),
            intent: open("intent"),
            screen: open("screen"),
            blocked: false,
            reserved: false,
            owned: false,
        };
        gate.block().unwrap();
        assert!(gate.allow().unwrap());
        let stalled = open("intent");
        stalled.try_lock().unwrap();
        gate.block().unwrap();
        assert!(open("guard").try_lock_shared().is_ok());
        assert!(!gate.allow().unwrap());
        drop(stalled);
        gate.block().unwrap();
        assert!(gate.allow().unwrap());
        let visitor = open("screen");
        visitor.try_lock().unwrap();
        assert!(open("guard").try_lock_shared().is_err());
        gate.block().unwrap();
        assert!(!gate.owned);
        assert!(open("guard").try_lock_shared().is_ok());
        assert!(open("intent").try_lock().is_err());
        drop(visitor);
        gate.block().unwrap();
        assert!(gate.owned);
        assert!(open("screen").try_lock().is_err());
        drop(gate);
        assert!(open("guard").try_lock_shared().is_ok());
        fs::remove_dir_all(path).unwrap();
    }
}
