mod device;
mod input;
mod keys;
mod link;
mod pc;
mod phone;

use ring::signature::KeyPair;
use std::{
    fs,
    io::{self, Write},
    process::ExitCode,
};

const DIR: &str = "/data/adb/android-device-guard";
/// sysexits.h EX_CONFIG. The service does not try again after it.
const MISCONFIGURED: u8 = 78;
const USAGE: &str = "usage: android-device-guard <command>

On the PC, in the folder with host.key and phone-SERIAL.pub:
  host SERIAL     prove this PC to the phone and release its PIN when asked

On the phone:
  daemon          watch the inputs, lock and unlock
  link            connect adb to the daemon
  pause           60 more seconds, without locking
  confirm         answer the PIN prompt in front

On both:
  generate FILE   create a private key
  public FILE     print its public key

  --help, --version
";

fn clock() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_BOOTTIME includes suspend and ignores wall-clock adjustments.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) },
        0
    );
    t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
}
fn at<T>(what: &str, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::new(e.kind(), format!("{what}: {e}")))
}
/// Log a line. eprintln! would end the daemon when the disk holding its log is
/// full, and with it the lock.
fn say(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["generate", path] => keys::generate(path),
        ["public", path] => {
            keys::load(path).and_then(|key| io::stdout().write_all(key.public_key().as_ref()))
        }
        ["host", serial] => {
            let Err(e) = pc::host(serial);
            say(&e.to_string());
            return ExitCode::from(MISCONFIGURED);
        }
        ["link"] => phone::relay(),
        ["daemon"] => at(DIR, std::env::set_current_dir(DIR)).and_then(|()| device::run()),
        [request @ ("pause" | "confirm")] => fs::write(format!("{DIR}/{request}"), []),
        ["--help" | "-h"] => {
            print!("{USAGE}");
            Ok(())
        }
        ["--version" | "-V"] => {
            println!("android-device-guard {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&e.to_string());
            ExitCode::FAILURE
        }
    }
}
