//! A single sequencer owns both the create socket and the cleanup ledger. No
//! parent acknowledgement, runtime or daemon connection is needed to enter EOF.
#![deny(unsafe_code)]

mod build;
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
    s.strip_prefix("tc-").is_some_and(|id| {
        id.len() == 26
            && matches!(id.as_bytes()[0], b'0'..=b'7')
            && id
                .bytes()
                .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Ownership {
    Mine,
    Foreign,
    Unknown,
}

fn ownership(
    kind: Kind,
    item: &Value<'_>,
    key: &str,
    session: &str,
    network_id: Option<&str>,
) -> Ownership {
    if kind.key(item) != Some(key) {
        return Ownership::Unknown;
    }
    let (parent, field) = match kind {
        Kind::Container => (item.field("Config"), "Labels"),
        Kind::Network => {
            let Some(id) = item.text("id").filter(|s| is_id(s)) else {
                return Ownership::Unknown;
            };
            if network_id.is_some_and(|expected| id != expected) {
                return Ownership::Foreign;
            }
            (item, "labels")
        }
        Kind::Volume => (item, "Labels"),
    };
    let Value::Object(fields) = parent else {
        return Ownership::Unknown;
    };
    match fields.get(field) {
        // Libpod can omit an empty label map or encode it as null.
        None | Some(Value::Null) => Ownership::Foreign,
        Some(Value::Object(labels)) if labels.values().all(|v| matches!(v, Value::String(_))) => {
            match labels.get(LABEL) {
                Some(Value::String(value)) if *value == session => Ownership::Mine,
                _ => Ownership::Foreign,
            }
        }
        _ => Ownership::Unknown,
    }
}

fn owned(kind: Kind, item: &Value<'_>, key: &str, session: &str, network_id: Option<&str>) -> bool {
    ownership(kind, item, key, session, network_id) == Ownership::Mine
}

#[derive(Default)]
struct Ledger {
    project: bool,
    ownership_lost: bool,
    builds: Vec<build::Intent>,
    // Ordered by dependency, then by exact lookup key and optional network ID.
    objects: BTreeSet<(Kind, String, Option<String>)>,
    uncertain: BTreeSet<(Kind, String)>,
    // Keep prior service IDs even after a confirming 404: a stale list entry
    // must not stand in for the one project create whose reply was lost.
    project_ids: BTreeSet<String>,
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
        // Native Compose submits sequentially and stops on the first failure.
        // Enforce at most one ambiguous container POST per private project.
        if (self.project || kind != Kind::Container) && self.uncertain.contains(&pending) {
            return Err(io::Error::other("unresolved Podman allocation"));
        }
        if kind != Kind::Container {
            // Another handle already reserved this exact name successfully.
            // Redraw without submitting a second POST or sharing its resource.
            if self.objects.iter().any(|(k, n, _)| *k == kind && n == name) {
                return Ok((protocol::COLLISION, Vec::new()));
            }
        }
        let fresh = self.uncertain.insert(pending.clone());
        let route = format!("{}/create", kind.collection());
        let (code, bytes) = request(socket, "POST", &route, body)?;
        if kind != Kind::Container && !(200..300).contains(&code) {
            // Libpod 5.4.2 reports duplicate networks as 409 and duplicate
            // volumes as 500. Neither status alone proves a collision.
            let cause = json::parse(&bytes).and_then(|v| v.text("cause"));
            if matches!(
                (kind, code, cause),
                (Kind::Network, 409, Some("network already exists"))
                    | (Kind::Volume, 500, Some("volume already exists"))
            ) {
                let (status, data) = request(
                    socket,
                    "GET",
                    &format!("{}/{name}/json", kind.collection()),
                    &[],
                )?;
                if status == 200 {
                    let item = json::parse(&data).ok_or(io::ErrorKind::InvalidData)?;
                    if ownership(kind, &item, name, token, None) == Ownership::Foreign {
                        self.uncertain.remove(&pending);
                        return Ok((protocol::COLLISION, Vec::new()));
                    }
                }
            }
            return Ok((code, bytes));
        }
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
            if kind != Kind::Container {
                if !matches!((kind, code), (Kind::Network, 200) | (Kind::Volume, 201))
                    || !owned(kind, &item, name, token, id.as_deref())
                {
                    return Err(io::Error::other("unverified Podman create reply"));
                }
                // Pin the response identity even when readback is interrupted.
                self.objects.insert((kind, key.to_owned(), id.clone()));
                let (status, data) = request(
                    socket,
                    "GET",
                    &format!("{}/{name}/json", kind.collection()),
                    &[],
                )?;
                if status != 200
                    || !json::parse(&data)
                        .is_some_and(|v| owned(kind, &v, name, token, id.as_deref()))
                {
                    return Err(io::Error::other("unverified Podman allocation"));
                }
                self.uncertain.remove(&pending);
                return Ok((code, bytes));
            }
            if self.project {
                self.project_ids.insert(key.to_owned());
            }
            self.objects.insert((kind, key.to_owned(), id));
        }
        if fresh && code < 500 {
            self.uncertain.remove(&pending);
        }
        Ok((code, bytes))
    }

    fn discover_containers(&mut self, socket: &Endpoint, token: &str, end: Instant) {
        let pending = (Kind::Container, String::new());
        if !self.uncertain.contains(&pending) || Instant::now() >= end {
            return;
        }
        let route = format!(
            "containers/json?all=true&filters=%7B%22label%22%3A%5B%22{LABEL}%3D{token}%22%5D%7D"
        );
        let Ok((200, bytes)) = request(socket, "GET", &route, &[]) else {
            return;
        };
        let Some(Value::Array(items)) = json::parse(&bytes) else {
            return;
        };
        for item in items {
            let Some(key) = Kind::Container.key(&item) else {
                continue;
            };
            if self.project {
                if self.project_ids.contains(key) {
                    continue;
                }
                if Instant::now() >= end {
                    return;
                }
                let route = format!("containers/{key}/json");
                let Ok((200, body)) = request(socket, "GET", &route, &[]) else {
                    continue;
                };
                if !json::parse(&body).is_some_and(|v| owned(Kind::Container, &v, key, token, None))
                {
                    continue;
                }
            }
            self.objects.insert((Kind::Container, key.to_owned(), None));
            if self.project {
                // Transfer the obligation to this exact ID. Sweep still checks
                // fresh authority before DELETE and needs a later GET 404.
                self.uncertain.remove(&pending);
                return;
            }
        }
    }

    fn discover(&mut self, socket: &Endpoint, token: &str, end: Instant) {
        self.discover_containers(socket, token, end);
        self.uncertain.retain(|(kind, name)| {
            if Instant::now() >= end {
                return true;
            }
            if *kind == Kind::Container {
                return true;
            }
            // An interrupted readback already has a pinned sweep obligation.
            // Never rediscover it by name with a different immutable ID.
            if self.objects.iter().any(|(k, n, _)| k == kind && n == name) {
                return false;
            }
            // No list or prefix matching for named resources. Even a 404 can
            // race a late commit after a lost POST, so keep polling until expiry.
            let route = format!("{}/{name}/json", kind.collection());
            let Ok((200, bytes)) = request(socket, "GET", &route, &[]) else {
                return true;
            };
            let Some(item) = json::parse(&bytes) else {
                return true;
            };
            match ownership(*kind, &item, name, token, None) {
                Ownership::Unknown => return true,
                Ownership::Foreign => return false,
                Ownership::Mine => {
                    let id = if *kind == Kind::Network {
                        item.text("id").map(str::to_owned)
                    } else {
                        None
                    };
                    self.objects.insert((*kind, name.clone(), id));
                }
            }
            false
        });
    }

    fn sweep(&mut self, socket: &Endpoint, token: &str, end: Instant) {
        self.discover(socket, token, end);
        // Project shutdown needs a definitive 404 for every container before
        // attempting any dependency. DELETE success alone is not readback.
        let containers_first = self.project
            && (self.uncertain.iter().any(|(k, _)| *k == Kind::Container)
                || self.objects.iter().any(|(k, _, _)| *k == Kind::Container));
        let has_dependencies = self.project
            && (!self.builds.is_empty()
                || self.objects.iter().any(|(k, _, _)| *k != Kind::Container));
        self.objects.retain(|(kind, key, network_id)| {
            if containers_first && *kind != Kind::Container {
                return true;
            }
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
            match ownership(*kind, &item, key, token, network_id.as_deref()) {
                Ownership::Unknown => return true,
                Ownership::Foreign => {
                    self.ownership_lost = true;
                    return has_dependencies && *kind == Kind::Container;
                }
                Ownership::Mine => (),
            }
            // NetworkRm checks references by *name*, not by ID. Never ask
            // Podman to remove dependencies, volumes or attached containers.
            let target = if *kind == Kind::Container {
                format!("{route}?force=true&timeout=1")
            } else {
                route
            };
            match request(socket, "DELETE", &target, &[]) {
                Ok((200 | 204 | 404, _)) if self.project => true,
                Ok((404, _)) => false,
                // NetworkRm can return HTTP 200 with a per-network error.
                Ok((200, _)) if *kind == Kind::Network => true,
                Ok((200 | 204, _)) => false,
                _ => true,
            }
        });
        if !containers_first {
            self.builds
                .retain_mut(|build| Instant::now() >= end || !build.removed(socket, token, end));
        }
    }

    fn cleanup(mut self, socket: &Endpoint, token: &str, end: Instant) -> io::Result<()> {
        let mut pause = Duration::from_millis(100);
        while Instant::now() < end {
            self.sweep(socket, token, end);
            if self.objects.is_empty() && self.uncertain.is_empty() && self.builds.is_empty() {
                break;
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(2));
        }
        if self.project
            && (self.ownership_lost
                || !self.objects.is_empty()
                || !self.uncertain.is_empty()
                || !self.builds.is_empty())
        {
            return Err(io::Error::other("project cleanup incomplete"));
        }
        Ok(())
    }
}

fn random_id() -> io::Result<String> {
    let mut random = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.map(|v| format!("{v:02x}")).concat())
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
    let token = random_id()?;
    let mut ledger = Ledger {
        project: env::args_os().nth(3).is_some_and(|s| s == "project"),
        ..Ledger::default()
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    protocol::send(&mut output, 100, token.as_bytes())?;
    while let Ok((code, body)) = protocol::receive(&mut input) {
        if code == protocol::BUILD {
            let (code, reply) = ledger
                .build(socket, &token, &body)
                .unwrap_or_else(|_| (0, b"private build failed".to_vec()));
            if protocol::send(&mut output, code, &reply).is_err() {
                break;
            }
            continue;
        }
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
    ledger.cleanup(socket, &token, Instant::now() + Duration::from_secs(60))
}
