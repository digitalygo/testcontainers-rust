//! A single sequencer owns both the create socket and the cleanup ledger. No
//! parent acknowledgement, runtime or daemon connection is needed to enter EOF.
#![deny(unsafe_code)]

mod http;
mod json;
#[path = "../src/core/client/podman_cleanup/protocol.rs"]
mod protocol;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    env,
    fs::File,
    io::{self, Read},
    thread,
    time::{Duration, Instant},
};

use http::request;
use json::Value;
use protocol::{Endpoint, Kind, LABEL};

impl Kind {
    fn collection(self) -> &'static str {
        match self {
            Self::Container => "containers",
            Self::Network => "networks",
            Self::Volume => "volumes",
        }
    }

    fn key<'a>(self, value: &Value<'a>) -> Option<&'a str> {
        match self {
            Self::Container => value.text("Id").filter(|s| is_id(s)),
            Self::Network => value.text("name").filter(|s| is_name(s)),
            Self::Volume => value.text("Name").filter(|s| is_name(s)),
        }
    }
}

fn is_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_name(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn owned(kind: Kind, item: &Value<'_>, key: &str, session: &str, network_id: Option<&str>) -> bool {
    let labels = match kind {
        Kind::Container => item.field("Config").field("Labels"),
        Kind::Network => {
            if !item
                .text("id")
                .is_some_and(|id| is_id(id) && network_id.is_none_or(|expected| id == expected))
            {
                return false;
            }
            item.field("labels")
        }
        Kind::Volume => item.field("Labels"),
    };
    kind.key(item) == Some(key) && labels.text(LABEL) == Some(session)
}

#[derive(Default)]
struct Ledger {
    // Ordered by dependency, then by exact lookup key and optional network ID.
    objects: BTreeSet<(Kind, String, Option<String>)>,
    uncertain: BTreeSet<(Kind, String)>,
}

impl Ledger {
    fn create(
        &mut self,
        socket: &Endpoint,
        token: &str,
        kind: Kind,
        body: &[u8],
    ) -> io::Result<http::Reply> {
        let invalid = io::ErrorKind::InvalidInput;
        let spec = json::parse(body).ok_or(invalid)?;
        let labels = match kind {
            Kind::Volume => spec.field("Labels"),
            _ => spec.field("labels"),
        };
        if labels.text(LABEL) != Some(token) {
            return Err(invalid.into());
        }
        let name = match kind {
            Kind::Container => "", // Podman assigns the immutable ID.
            _ => kind.key(&spec).ok_or(invalid)?,
        };
        // Reserve before submission. A timeout, malformed success or lost reply
        // leaves this discovery obligation intact, including after parent death.
        let pending = (kind, name.to_owned());
        let fresh = self.uncertain.insert(pending.clone());
        let route = format!("{}/create", kind.collection());
        let (code, bytes) = request(socket, "POST", &route, body)?;
        if (200..300).contains(&code) {
            let item = json::parse(&bytes).ok_or(io::ErrorKind::InvalidData)?;
            let key = kind
                .key(&item)
                .filter(|key| name.is_empty() || *key == name)
                .ok_or(io::ErrorKind::InvalidData)?;
            let id = if kind == Kind::Network {
                Some(
                    item.text("id")
                        .filter(|s| is_id(s))
                        .ok_or(io::ErrorKind::InvalidData)?
                        .to_owned(),
                )
            } else {
                None
            };
            self.objects.insert((kind, key.to_owned(), id));
        }
        if fresh && code < 500 {
            self.uncertain.remove(&pending);
        }
        Ok((code, bytes))
    }

    fn discover(&mut self, socket: &Endpoint, token: &str) {
        for kind in [Kind::Container, Kind::Network, Kind::Volume] {
            if !self.uncertain.iter().any(|(k, _)| *k == kind) {
                continue;
            }
            let all = if kind == Kind::Container {
                "all=true&"
            } else {
                ""
            };
            let route = format!(
                "{}/json?{all}filters=%7B%22label%22%3A%5B%22{LABEL}%3D{token}%22%5D%7D",
                kind.collection()
            );
            let Ok((200, body)) = request(socket, "GET", &route, &[]) else {
                continue;
            };
            let Some(Value::Array(items)) = json::parse(&body) else {
                continue;
            };
            for item in items {
                let Some(key) = kind.key(&item) else { continue };
                if kind != Kind::Container && !self.uncertain.contains(&(kind, key.to_owned())) {
                    continue;
                }
                let id = if kind == Kind::Network {
                    let Some(id) = item.text("id").filter(|s| is_id(s)) else {
                        continue;
                    };
                    Some(id.to_owned())
                } else {
                    None
                };
                self.objects.insert((kind, key.to_owned(), id));
            }
        }
    }

    fn sweep(&mut self, socket: &Endpoint, token: &str, end: Instant) {
        self.discover(socket, token);
        self.objects.retain(|(kind, key, network_id)| {
            if Instant::now() >= end {
                return true;
            }
            let route = format!("{}/{key}", kind.collection());
            let body = match request(socket, "GET", &format!("{route}/json"), &[]) {
                Ok((200, bytes)) => bytes,
                Ok((404, _)) => return false,
                _ => return true,
            };
            let Some(item) = json::parse(&body) else {
                return true;
            };
            if !owned(*kind, &item, key, token, network_id.as_deref()) {
                return false;
            }
            // NetworkRm checks references by *name*, not by ID. Never ask
            // Podman to remove dependencies, volumes or attached containers.
            let target = if *kind == Kind::Container {
                format!("{route}?force=true&timeout=1")
            } else {
                route
            };
            match request(socket, "DELETE", &target, &[]) {
                Ok((404, _)) => false,
                // NetworkRm can return HTTP 200 with a per-network error.
                Ok((200, _)) if *kind == Kind::Network => true,
                Ok((200 | 204, _)) => false,
                _ => true,
            }
        });
    }

    fn cleanup(mut self, socket: &Endpoint, token: &str) {
        let end = Instant::now() + Duration::from_secs(60);
        let mut pause = Duration::from_millis(100);
        while Instant::now() < end {
            self.sweep(socket, token, end);
            if self.objects.is_empty() && self.uncertain.is_empty() {
                break;
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(2));
        }
    }
}

fn main() -> io::Result<()> {
    let path = env::args_os().nth(1).ok_or(io::ErrorKind::InvalidInput)?;
    let uid = env::args_os()
        .nth(2)
        .and_then(|v| v.to_str()?.parse().ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let socket = &Endpoint {
        path: path.into(),
        pin: "/proc/self/fd/2".into(),
        uid,
    };
    socket.verify()?;
    let mut random = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token = random.map(|v| format!("{v:02x}")).concat();
    let mut ledger = Ledger::default();
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    protocol::send(&mut output, 100, token.as_bytes())?;
    while let Ok((code, body)) = protocol::receive(&mut input) {
        let kind = match code {
            1 => Kind::Container,
            2 => Kind::Network,
            3 => Kind::Volume,
            _ => break,
        };
        let (code, reply) = ledger
            .create(socket, &token, kind, &body)
            .unwrap_or_else(|e| (0, e.to_string().into_bytes()));
        if protocol::send(&mut output, code, &reply).is_err() {
            break;
        }
    }
    ledger.cleanup(socket, &token);
    Ok(())
}
