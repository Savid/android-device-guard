//! Each side's own private key and the other side's public one.
use crate::at;
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

pub fn generate(path: &str) -> io::Result<()> {
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(io::Error::other)?;
    let file = File::options()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(path);
    let mut file = at(path, file)?;
    file.write_all(key.as_ref())?;
    file.sync_all()
}
pub fn load(path: &str) -> io::Result<Ed25519KeyPair> {
    let meta = at(path, fs::symlink_metadata(path))?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{path}: expected private key file mode 0600"
        )));
    }
    at(
        path,
        Ed25519KeyPair::from_pkcs8(&fs::read(path)?).map_err(io::Error::other),
    )
}
pub fn peer(path: &str) -> io::Result<[u8; 32]> {
    at(path, fs::read(path))?
        .try_into()
        .map_err(|_| io::Error::other(format!("{path}: expected a 32-byte public key")))
}
