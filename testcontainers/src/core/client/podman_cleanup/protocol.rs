use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
};

// Both processes connect through the same O_PATH file, never through the
// replaceable directory entry. Linux resolves a pathname Unix listener by
// inode. Keeping the original inode open prevents reuse, even after unlink.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub path: PathBuf,
    pub pin: PathBuf,
    pub uid: u32,
}

impl Endpoint {
    pub fn verify(&self) -> io::Result<()> {
        let named = fs::symlink_metadata(&self.path)?;
        let original = fs::metadata(&self.pin)?;
        if self.uid == 0
            || !named.file_type().is_socket()
            || named.uid() != self.uid
            || named.mode() & 0o002 != 0
            || (named.dev(), named.ino()) != (original.dev(), original.ino())
        {
            return Err(io::Error::other("unsafe or replaced Podman socket"));
        }
        Ok(())
    }
}

pub(crate) const LABEL: &str = "org.testcontainers.rust.podman.session";
// Private helper reply, never a Libpod HTTP status.
pub(crate) const COLLISION: u16 = 1;
// Project-only command: validated relative recipe, LF, bounded ustar bytes.
#[allow(dead_code)] // SDK without the Compose feature
pub(crate) const BUILD: u16 = 4;
// Image labels can be inherited by unrelated containers. Never grant them
// authority in the container discovery namespace.
#[allow(dead_code)]
pub(crate) const IMAGE_SESSION: &str = "org.testcontainers.rust.podman.build-session";
pub(crate) const MAX: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u16)]
pub(crate) enum Kind {
    Container = 1,
    Network = 2,
    Volume = 3,
}

// A partial frame is never a command. Zero on the return path denotes a transport error.
pub(crate) fn send(mut out: impl Write, code: u16, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX {
        return Err(io::Error::other("Podman helper frame too large"));
    }
    out.write_all(&code.to_be_bytes())?;
    out.write_all(&(body.len() as u32).to_be_bytes())?;
    out.write_all(body)?;
    out.flush()
}

pub(crate) fn receive(mut input: impl Read) -> io::Result<(u16, Vec<u8>)> {
    let mut code = [0; 2];
    let mut size = [0; 4];
    input.read_exact(&mut code)?;
    input.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len > MAX {
        return Err(io::Error::other("Podman helper frame too large"));
    }
    let mut body = vec![0; len];
    input.read_exact(&mut body)?;
    Ok((u16::from_be_bytes(code), body))
}
