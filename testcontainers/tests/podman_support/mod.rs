mod proxy;

use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use reqwest::blocking::Client;
use serde_json::{json, Value};
use tempfile::TempDir;

pub use self::proxy::Trace;

const API: &str = "/v5.4.2/libpod";
pub const LABEL: &str = "io.testcontainers.rust.acceptance";
const SESSION: &str = "org.testcontainers.rust.podman.session";

fn socket() -> PathBuf {
    let uid = fs::metadata("/proc/self").unwrap().uid();
    assert_ne!(uid, 0);
    let socket = PathBuf::from(format!("/run/user/{uid}/podman/podman.sock"));
    assert_eq!(fs::metadata(&socket).unwrap().uid(), uid);
    socket
}

pub fn eventually(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "fixture timed out"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn command(mode: &str) -> Command {
    let mut child = Command::new(env::current_exe().unwrap());
    for key in env::vars_os().map(|(key, _)| key) {
        if key.as_encoded_bytes().starts_with(b"DOCKER_")
            || key.as_encoded_bytes().starts_with(b"TESTCONTAINERS_")
        {
            child.env_remove(key);
        }
    }
    child
        .args(["--ignored", "--exact", "fixture", "--nocapture"])
        .env("TC_NATIVE_CHILD", mode)
        .env("TESTCONTAINERS_PROVIDER", "podman")
        .env_remove("CONTAINER_HOST");
    child
}

/// The observer connects directly, never through the SDK recorder. Resource
/// absence requires a real 404, never an I/O failure or arbitrary client error.
#[derive(PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub session: String,
    pub network: String,
    pub network_id: String,
    pub volume: String,
}

pub struct Host {
    client: Client,
    pub info: Value,
    pub dir: TempDir,
    pub scope: String,
}

fn url(route: &str) -> String {
    format!("http://localhost{API}/{route}")
}

impl Host {
    pub fn new() -> Self {
        let client = Client::builder()
            .unix_socket(socket())
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let info: Value = serde_json::from_reader(
            client
                .get(url("info"))
                .send()
                .unwrap()
                .error_for_status()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(info["host"]["security"]["rootless"], true);
        assert_eq!(info["version"]["APIVersion"], "5.4.2");
        let scope = format!(
            "tc-rs-{}",
            fs::read_to_string("/proc/sys/kernel/random/uuid")
                .unwrap()
                .trim()
        );
        eprintln!(
            "{scope}: rootless Libpod 5.4.2, SELinux={}",
            info["host"]["security"]["selinuxEnabled"]
        );
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("podman")).unwrap();
        Self {
            client,
            info,
            dir,
            scope,
        }
    }

    pub fn proxy(&self, reply: Option<Value>) -> (Arc<Trace>, String) {
        let path = self.dir.path().join("podman/podman.sock");
        let trace = Trace::listen(&path, reply.map(|v| v.to_string()));
        (trace, format!("unix://{}", path.display()))
    }

    pub fn launch(&self, mode: &str, endpoint: &str, name: &str) -> Child {
        let mut cmd = command(mode);
        if endpoint.is_empty() {
            cmd.env("XDG_RUNTIME_DIR", self.dir.path());
        } else {
            cmd.env("CONTAINER_HOST", endpoint);
        }
        cmd.env("TC_NATIVE_NAME", name)
            .env("TC_NATIVE_DIR", self.dir.path())
            .env("TC_NATIVE_SCOPE", &self.scope)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap()
    }

    pub fn inspect(&self, kind: &str, name: &str) -> Option<Value> {
        let read = || self.client.get(url(&format!("{kind}/{name}/json"))).send();
        let reply = read().or_else(|_| read()).unwrap();
        match reply.status().as_u16() {
            200 => Some(serde_json::from_reader(reply).unwrap()),
            404 => None,
            code => panic!("{kind}/{name}: unexpected status {code}"),
        }
    }

    pub fn absent(&self, name: &str) {
        for kind in ["containers", "networks", "volumes"] {
            // Podman can return 500 while an object is being deleted. Only a
            // subsequent, explicit 404 establishes absence.
            eventually(|| {
                self.client
                    .get(url(&format!("{kind}/{name}/json")))
                    .send()
                    .is_ok_and(|r| r.status().as_u16() == 404)
            });
            eprintln!("{kind}/{name}: 404");
        }
    }

    pub(super) fn listed(&self, kind: &str, label: &str, value: &str) -> Vec<Value> {
        let all = if kind == "containers" {
            "all=true&"
        } else {
            ""
        };
        let route =
            format!("{kind}/json?{all}filters=%7B%22label%22%3A%5B%22{label}%3D{value}%22%5D%7D");
        serde_json::from_reader(
            self.client
                .get(url(&route))
                .send()
                .unwrap()
                .error_for_status()
                .unwrap(),
        )
        .unwrap()
    }

    pub fn pending(&self, live: &Identity) -> Identity {
        let mut items = self.listed("containers", LABEL, &self.scope);
        items.retain(|v| v["Id"] != live.id);
        assert_eq!(items.len(), 1);
        self.identity(items[0]["Id"].as_str().unwrap(), false)
    }

    pub fn identity(&self, id: &str, running: bool) -> Identity {
        let c = self.inspect("containers", id).unwrap();
        assert_eq!(c["Config"]["Labels"][LABEL], self.scope);
        self.session_identity(id, running, &c)
    }

    pub(super) fn session_identity(&self, id: &str, running: bool, c: &Value) -> Identity {
        assert_eq!(c["Id"], id);
        assert_eq!(c["State"]["Running"], running);
        let session = c["Config"]["Labels"][SESSION].as_str().unwrap();
        assert_eq!(session.len(), 64);
        let named = |kind, key: &str, labels: &str| {
            let items = self.listed(kind, SESSION, session);
            assert_eq!(items.len(), 1);
            let name = items[0][key].as_str().unwrap();
            let ulid = name.strip_prefix("tc-").unwrap();
            assert_eq!(ulid.len(), 26);
            assert!(
                ulid.as_bytes()[0] <= b'7'
                    && ulid
                        .bytes()
                        .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
            );
            let object = self.inspect(kind, name).unwrap();
            assert_eq!(object[key], name);
            assert!(object[labels][SESSION] == session);
            (name.to_owned(), object)
        };
        let (network, net) = named("networks", "name", "labels");
        let network_id = net["id"].as_str().unwrap().to_owned();
        assert_eq!(network_id.len(), 64);
        let (volume, _) = named("volumes", "Name", "Labels");
        assert_ne!(volume, network);
        if running {
            assert!(c["NetworkSettings"]["Networks"][&network].is_object());
            assert!(c["Mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["Name"] == volume));
        }
        eprintln!("container={id} running={running} network={network} id={network_id} volume={volume} verified");
        Identity {
            id: id.to_owned(),
            session: session.to_owned(),
            network,
            network_id,
            volume,
        }
    }

    pub fn gone(&self, identity: &Identity) {
        for (kind, key) in [
            ("containers", &identity.id),
            ("networks", &identity.network),
            ("networks", &identity.network_id),
            ("volumes", &identity.volume),
        ] {
            eventually(|| {
                self.client
                    .get(url(&format!("{kind}/{key}/json")))
                    .send()
                    .is_ok_and(|r| r.status().as_u16() == 404)
            });
            eprintln!("{kind}/{key}: 404");
        }
    }

    pub fn await_named_cleanup(&self, trace: &Trace) {
        for path in trace.named_paths() {
            eventually(|| {
                self.client
                    .get(url(&format!("{path}/json")))
                    .send()
                    .is_ok_and(|r| r.status().as_u16() == 404)
            });
            eprintln!("{path}: 404");
        }
    }

    pub fn remove_explicit(&self, trace: &Trace) {
        for (kind, key, labels, status) in [
            ("networks", "name", "labels", 200),
            ("volumes", "Name", "Labels", 201),
        ] {
            assert!(trace.created(kind, status));
            let item = self.inspect(kind, &self.scope).unwrap();
            assert_eq!(item[key], self.scope);
            assert!(item[labels][SESSION].is_null());
            eprintln!(
                "{kind}/{} created by request, still caller-owned",
                self.scope
            );
            self.delete(&format!("{kind}/{}", self.scope));
            assert!(self.inspect(kind, &self.scope).is_none());
        }
    }

    pub fn create_external(&self) {
        let name = &self.scope;
        let labels = json!({(LABEL): name});
        for (kind, body) in [
            (
                "networks",
                json!({"name":name,"labels":labels,"driver":"bridge","dns_enabled":true}),
            ),
            ("volumes", json!({"Name":name,"Labels":labels})),
        ] {
            assert!(self.inspect(kind, name).is_none());
            self.client
                .post(url(&format!("{kind}/create")))
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .send()
                .unwrap()
                .error_for_status()
                .unwrap();
        }
    }

    pub fn duplicate_status(&self) {
        for (kind, body, status) in [
            ("networks", json!({"name":self.scope}), 409),
            ("volumes", json!({"Name":self.scope}), 500),
        ] {
            let reply = self
                .client
                .post(url(&format!("{kind}/create")))
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .send()
                .unwrap();
            let code = reply.status().as_u16();
            let error: Value = serde_json::from_reader(reply).unwrap();
            eprintln!("{kind} duplicate: {code} cause={}", error["cause"]);
            assert_eq!(code, status);
            assert_eq!(
                error["cause"],
                if kind == "networks" {
                    "network already exists"
                } else {
                    "volume already exists"
                }
            );
        }
    }

    pub fn check_external(&self, remove: bool) {
        for (kind, key) in [("networks", "labels"), ("volumes", "Labels")] {
            let object = self.inspect(kind, &self.scope).unwrap();
            assert_eq!(object[key][LABEL], self.scope);
            assert!(object[key][SESSION].is_null());
            eprintln!("{kind}/{} external ownership preserved", self.scope);
            if remove {
                let target = if kind == "networks" {
                    object["id"].as_str().unwrap()
                } else {
                    &self.scope
                };
                self.delete(&format!("{kind}/{target}"));
                assert!(self.inspect(kind, &self.scope).is_none());
            }
        }
    }

    pub fn untag(&self, id: &str, repo: &str, tag: &str) {
        self.client
            .post(url(&format!("images/{id}/untag?repo={repo}&tag={tag}")))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    pub fn delete(&self, route: &str) {
        self.client
            .delete(url(route))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
}
