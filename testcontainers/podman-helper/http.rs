//! One bounded, non-persistent native request. Never retry a POST.
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use super::protocol::{Endpoint, MAX};

pub type Reply = (u16, Vec<u8>);

// The standalone Linux helper has no Tokio and std's peer_cred is unstable.
// Linux UAPI asm/socket.h (including the non-generic architecture overrides).
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::{ffi::c_int, os::fd::AsRawFd};

    let (level, option) = if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        (0xffff, 64)
    } else if cfg!(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6"
    )) {
        (0xffff, 18)
    } else if cfg!(any(target_arch = "powerpc", target_arch = "powerpc64")) {
        (1, 21)
    } else {
        (1, 17)
    };
    #[repr(C)]
    #[derive(Default)]
    struct Ucred {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    unsafe extern "C" {
        fn getsockopt(
            fd: c_int,
            level: c_int,
            option: c_int,
            value: *mut std::ffi::c_void,
            len: *mut u32,
        ) -> c_int;
    }
    let mut cred = Ucred::default();
    let size = size_of::<Ucred>() as u32;
    let mut len = size;
    // SAFETY: stream owns a live fd for the call. Linux socklen_t is u32;
    // both out-pointers are aligned, writable, disjoint and valid for len
    // bytes and one socklen_t respectively. No pointers escape getsockopt.
    if unsafe {
        getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            (&raw mut cred).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if len != size {
        return Err(io::Error::other("invalid Linux peer credentials"));
    }
    Ok(cred.uid)
}

pub fn request(
    socket: &Endpoint,
    method: &'static str,
    route: &str,
    body: &[u8],
) -> io::Result<Reply> {
    let timeout = Duration::from_secs(if method == "POST" { 60 } else { 5 });
    let end = Instant::now() + timeout;
    // connect(2) on a Unix socket can block on a full listen backlog. Only the
    // connector can outlive the deadline, never a delayed writer.
    let (tx, rx) = mpsc::channel();
    let socket = socket.to_owned();
    thread::Builder::new().spawn(move || {
        let _ = tx.send((|| {
            socket.verify()?;
            let stream = UnixStream::connect(&socket.pin)?;
            if peer_uid(&stream)? != socket.uid {
                return Err(io::Error::other("unexpected Podman service UID"));
            }
            socket.verify()?;
            io::Result::Ok(stream)
        })());
    })?;
    let socket = rx
        .recv_timeout(timeout)
        .map_err(|_| io::ErrorKind::TimedOut)??;
    let mut stream = Deadline(socket, end);
    let mime = if route.starts_with("build?") {
        "application/x-tar"
    } else {
        "application/json"
    };
    write!(stream, "{method} /v5.4.2/libpod/{route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n", body.len())?;
    stream.write_all(body)?;
    response(BufReader::new(stream))
}

struct Deadline(UnixStream, Instant);
impl Deadline {
    fn remaining(&self) -> io::Result<Duration> {
        self.1
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}
impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(self.remaining()?))?;
        self.0.read(buf)
    }
}
impl Write for Deadline {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(self.remaining()?))?;
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn response(mut input: impl BufRead) -> io::Result<Reply> {
    let invalid = io::ErrorKind::InvalidData;
    let mut headers = (&mut input).take(65536);
    let mut line = String::new();
    headers.read_line(&mut line)?;
    let mut status = line.split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
        return Err(invalid.into());
    }
    let code: u16 = status.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
    if !(100..600).contains(&code) {
        return Err(invalid.into());
    }
    let mut length: Option<usize> = None;
    let mut chunked = false;
    loop {
        line.clear();
        headers.read_line(&mut line)?;
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').ok_or(invalid)?;
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() || chunked {
                return Err(invalid.into());
            }
            length = Some(value.trim().parse().map_err(|_| invalid)?);
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || length.is_some() || !value.trim().eq_ignore_ascii_case("chunked") {
                return Err(invalid.into());
            }
            chunked = true;
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            (&mut input).take(128).read_line(&mut line)?;
            let size = usize::from_str_radix(line.strip_suffix("\r\n").ok_or(invalid)?, 16)
                .map_err(|_| invalid)?;
            if size == 0 {
                let mut end = [0; 2];
                input.read_exact(&mut end)?;
                if end != *b"\r\n" {
                    return Err(invalid.into());
                }
                break;
            }
            if size > MAX - body.len() {
                return Err(invalid.into());
            }
            let start = body.len();
            body.resize(start + size, 0);
            input.read_exact(&mut body[start..])?;
            let mut end = [0; 2];
            input.read_exact(&mut end)?;
            if end != *b"\r\n" {
                return Err(invalid.into());
            }
        }
    } else if let Some(size) = length {
        if size > MAX {
            return Err(invalid.into());
        }
        body.resize(size, 0);
        input.read_exact(&mut body)?;
    } else if code != 204 {
        input.take(MAX as u64 + 1).read_to_end(&mut body)?;
        if body.len() > MAX {
            return Err(invalid.into());
        }
    }
    Ok((code, body))
}

#[cfg(test)]
#[test]
fn response_framing() {
    assert_eq!(
        response(&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"[..])
            .unwrap(),
        (200, b"{}".to_vec())
    );
    assert!(response(&b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{"[..]).is_err());
}
