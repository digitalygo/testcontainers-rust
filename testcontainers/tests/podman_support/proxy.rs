//! One HTTP request per upstream connection. Never tunnel a second request, even
//! if the client pipelines it. Only a successful exec upgrade becomes a tunnel.
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use super::{socket, API};

#[derive(Default)]
pub struct Trace {
    calls: Mutex<Vec<(String, u16)>>,
    pub pause: Mutex<bool>,
    pub skip_creates: Mutex<usize>,
    pub paused: Mutex<bool>,
    #[cfg(feature = "docker-compose")]
    pub build_tags: Mutex<Vec<String>>,
    #[cfg(feature = "docker-compose")]
    pub removed_images: Mutex<Vec<String>>,
    #[cfg(feature = "docker-compose")]
    pub pause_build: Mutex<bool>,
    #[cfg(feature = "docker-compose")]
    pub fail_read: Mutex<Option<(String, usize)>>,
}

impl Trace {
    pub fn listen(path: &Path, reply: Option<String>) -> Arc<Self> {
        let listener = UnixListener::bind(path).unwrap();
        let trace = Arc::new(Self::default());
        let weak = Arc::downgrade(&trace);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    let Some(trace) = weak.upgrade() else { break };
                    let reply = reply.clone();
                    thread::spawn(move || {
                        // Clients may disconnect from log streams at any point.
                        let _ = trace.forward(socket, reply);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && weak.strong_count() > 0 => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        });
        trace
    }

    pub fn count(&self, suffix: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(route, _)| route.ends_with(suffix))
            .count()
    }

    #[cfg(feature = "docker-compose")]
    pub fn started_or_deleted_containers(&self) -> std::collections::BTreeSet<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(route, _)| {
                let id = route
                    .strip_prefix(&format!("DELETE {API}/containers/"))
                    .or_else(|| {
                        route
                            .strip_prefix(&format!("POST {API}/containers/"))?
                            .strip_suffix("/start")
                    })?;
                (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_owned())
            })
            .collect()
    }

    pub fn named_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for (route, _) in self.calls.lock().unwrap().iter() {
            let Some(path) = route
                .strip_prefix(&format!("GET {API}/"))
                .and_then(|r| r.strip_suffix("/json"))
            else {
                continue;
            };
            if let Some(("networks" | "volumes", name)) = path.split_once('/') {
                if name.starts_with("tc-") && name.len() == 29 && !paths.iter().any(|p| p == path) {
                    paths.push(path.to_owned());
                }
            }
        }
        paths
    }

    pub fn created(&self, kind: &str, status: u16) -> bool {
        self.calls
            .lock()
            .unwrap()
            .contains(&(format!("POST {API}/{kind}/create"), status))
    }

    pub fn check(&self) {
        assert_eq!(self.count("rejected"), 0);
        assert!(self.count("/info") > 0);
    }

    #[cfg(feature = "docker-compose")]
    pub fn check_resources(&self, external: &str) {
        let calls = self.calls.lock().unwrap();
        let mut removed = false;
        for (route, _) in calls.iter() {
            if route.contains(external) {
                assert!(route.starts_with("GET "), "{route}");
            }
            if route.starts_with(&format!("DELETE {API}/containers/")) {
                assert!(!removed);
            }
            if route.starts_with(&format!("DELETE {API}/networks/"))
                || route.starts_with(&format!("DELETE {API}/volumes/"))
            {
                removed = true;
            }
        }
        assert!(removed);
    }

    fn record(&self, route: String, status: u16) {
        eprintln!("{route} -> {status}");
        self.calls.lock().unwrap().push((route, status));
    }

    fn forward(&self, mut client: UnixStream, reply: Option<String>) -> io::Result<()> {
        let timeout = Some(Duration::from_secs(90));
        client.set_read_timeout(timeout)?;
        client.set_write_timeout(timeout)?;
        let mut input = BufReader::new(client.try_clone()?);
        let request = line(&mut input)?;
        let mut fields = request.split_ascii_whitespace();
        let method = fields.next().unwrap_or_default();
        let target = fields.next().unwrap_or_default();
        let path = target.split('?').next().unwrap();
        if method == "DELETE"
            && (path.contains("/networks/") || path.contains("/volumes/"))
            && target != path
        {
            self.record("rejected".into(), 403);
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if !path.starts_with(&format!("{API}/"))
            || path.to_ascii_lowercase().replace("%2e", ".").contains("..")
            || !matches!(method, "GET" | "HEAD" | "POST" | "PUT" | "DELETE")
        {
            self.record("rejected".into(), 403);
            return client.write_all(
                b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
        }
        #[cfg(feature = "docker-compose")]
        if method == "POST" && path.ends_with("/build") && target.contains("?t=localhost/tc-") {
            let tag = target
                .split_once("?t=")
                .unwrap()
                .1
                .split('&')
                .next()
                .unwrap();
            self.build_tags.lock().unwrap().push(tag.to_owned());
        }
        #[cfg(feature = "docker-compose")]
        if method == "DELETE" && path.ends_with("/images/remove") {
            let Some(id) = target
                .strip_prefix(&format!("{path}?images="))
                .and_then(|s| s.strip_suffix("&noprune=true&force=false"))
                .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                self.record("rejected".into(), 403);
                return Err(io::ErrorKind::InvalidInput.into());
            };
            self.removed_images.lock().unwrap().push(id.to_owned());
        }
        let route = format!("{method} {path}");
        let mut headers = Vec::new();
        let mut length = 0;
        let mut chunked = false;
        let mut upgrade = false;
        loop {
            let header = line(&mut input)?;
            if header == "\r\n" {
                break;
            }
            let (name, value) = header.split_once(':').ok_or(io::ErrorKind::InvalidData)?;
            match name.to_ascii_lowercase().as_str() {
                "connection" => continue,
                "content-length" => {
                    length = value
                        .trim()
                        .parse()
                        .map_err(|_| io::ErrorKind::InvalidData)?
                }
                "transfer-encoding" => chunked = value.trim().eq_ignore_ascii_case("chunked"),
                "upgrade" => upgrade = path.contains("/exec/") && path.ends_with("/start"),
                _ => {}
            }
            headers.extend_from_slice(header.as_bytes());
        }
        #[cfg(feature = "docker-compose")]
        if self
            .fail_read
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(suffix, prior)| {
                method == "GET" && path.ends_with(suffix) && self.count(suffix) == *prior
            })
        {
            self.record(route, 404);
            return client.write_all(
                b"HTTP/1.1 404 Missing\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}",
            );
        }
        if let Some(reply) = reply {
            self.record(route, 200);
            return write!(client, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}", reply.len());
        }
        let mut upstream = UnixStream::connect(socket())?;
        upstream.set_read_timeout(timeout)?;
        upstream.set_write_timeout(timeout)?;
        upstream.write_all(request.as_bytes())?;
        upstream.write_all(&headers)?;
        let connection = if upgrade { "Upgrade" } else { "close" };
        write!(upstream, "Connection: {connection}\r\n\r\n")?;
        if chunked {
            loop {
                let size = line(&mut input)?;
                let n =
                    u64::from_str_radix(size.trim(), 16).map_err(|_| io::ErrorKind::InvalidData)?;
                upstream.write_all(size.as_bytes())?;
                io::copy(&mut input.by_ref().take(n), &mut upstream)?;
                if line(&mut input)? != "\r\n" {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                upstream.write_all(b"\r\n")?;
                if n == 0 {
                    break;
                }
            }
        } else {
            io::copy(&mut input.by_ref().take(length), &mut upstream)?;
        }
        let mut response = BufReader::new(upstream.try_clone()?);
        let status_line = line(&mut response)?;
        let status = status_line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        self.record(route, status);
        #[cfg(feature = "docker-compose")]
        if path.ends_with("/build") && status == 200 && *self.pause_build.lock().unwrap() {
            *self.paused.lock().unwrap() = true;
            while *self.pause_build.lock().unwrap() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if path.ends_with("/containers/create")
            && status == 201
            && *self.pause.lock().unwrap()
            && self.count("/containers/create") > *self.skip_creates.lock().unwrap()
        {
            *self.paused.lock().unwrap() = true;
            while *self.pause.lock().unwrap() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        client.write_all(status_line.as_bytes())?;
        // Propagate cancellation even if a followed log stream goes silent.
        thread::spawn(move || {
            if upgrade && status == 101 {
                let _ = io::copy(&mut input, &mut upstream);
            } else {
                let _ = input.read(&mut [0]);
            }
            let _ = upstream.shutdown(Shutdown::Both);
        });
        let result = io::copy(&mut response, &mut client);
        let _ = client.shutdown(Shutdown::Both);
        result.map(|_| ())
    }
}

#[test]
fn recorder_rejects_compatibility_and_never_tunnels_keep_alive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guard");
    let trace = Trace::listen(&path, Some("{}".into()));
    for route in ["/_ping", "/v1.41/containers/json", "/v5.4.2/libpod/../info"] {
        let mut client = UnixStream::connect(&path).unwrap();
        write!(client, "GET {route} HTTP/1.1\r\n\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 403"));
    }
    let mut client = UnixStream::connect(&path).unwrap();
    write!(client, "GET {API}/info?private HTTP/1.1\r\nConnection: keep-alive\r\n\r\nGET /_ping HTTP/1.1\r\n\r\n").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("Connection: close\r\nContent-Length: 2\r\n\r\n{}"));
    assert_eq!(trace.count("/info"), 1);
    assert_eq!(trace.count("rejected"), 3);
}

fn line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    Read::by_ref(reader).take(65536).read_line(&mut line)?;
    if !line.ends_with("\r\n") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(line)
}
