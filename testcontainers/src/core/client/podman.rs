//! Linux rootless Libpod v5.4.2. Bollard models below are only the internal
//! interchange types shared with the runner and wait strategies.
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use bollard::{
    models::{ContainerCreateBody, ContainerInspectResponse, ExecInspectResponse, NetworkInspect},
    query_parameters::CreateContainerOptions,
};
use bytes::Bytes;
use http::Method;
use serde_json::{json, Value};
use tokio::sync::{Mutex, OnceCell};
use transport::{failure, query, Transport};

use super::{
    env,
    podman_cleanup::{Kind, Session, LABEL},
    Backend, Client, ClientError,
};
use crate::core::{ContainerRequest, Image, NetworkAttachment};

mod allocation;
mod images;
mod spec;
mod streams;
#[cfg(test)]
mod tests;
pub(super) mod transport;

const REUSE: &str = "org.testcontainers.rust.podman.reuse";
const DESCRIPTOR: &str = "org.testcontainers.rust.podman.image";
const SESSION_ID: &str = "org.testcontainers.session-id";

pub(super) struct Podman {
    api: Transport,
    #[cfg(feature = "docker-compose")]
    project: bool,
    session: OnceCell<Session>,
    allocation: Mutex<()>,
}

fn socket_path(host: Option<&str>, runtime: Option<&str>) -> io::Result<PathBuf> {
    if let Some(host) = host {
        let invalid = || {
            io::Error::other("CONTAINER_HOST must be an absolute unix:///path/to/podman.sock URL")
        };
        let path = host.strip_prefix("unix:///").ok_or_else(invalid)?;
        if path.contains(['?', '#', '%', '\\'])
            || path.chars().any(|c| c.is_control() || c.is_whitespace())
            || path.split('/').any(|p| matches!(p, "" | "." | ".."))
        {
            return Err(invalid());
        }
        return Ok(Path::new("/").join(path));
    }
    let base = match runtime {
        Some(dir) if Path::new(dir).is_absolute() => PathBuf::from(dir),
        Some(_) => return Err(io::Error::other("XDG_RUNTIME_DIR must be absolute")),
        None => PathBuf::from(format!("/run/user/{}", rustix::process::geteuid().as_raw())),
    };
    Ok(base.join("podman/podman.sock"))
}

fn validate_info(info: &Value) -> Result<(), &'static str> {
    if info["version"]["APIVersion"] != "5.4.2" || info["version"]["Version"] != "5.4.2" {
        return Err("not a supported Podman server: expected Libpod 5.4.2");
    }
    if info["host"]["security"]["rootless"] != true {
        return Err("Podman must be rootless");
    }
    Ok(())
}

fn variable(name: &str) -> io::Result<Option<String>> {
    std::env::var_os(name)
        .map(|s| {
            s.into_string()
                .map_err(|_| io::Error::other(format!("invalid {name}")))
        })
        .transpose()
}

fn endpoint() -> io::Result<PathBuf> {
    let host = variable("CONTAINER_HOST")?;
    let runtime = if host.is_none() {
        variable("XDG_RUNTIME_DIR")?
    } else {
        None
    };
    socket_path(host.as_deref(), runtime.as_deref())
}

pub(super) async fn client() -> Result<Arc<Client>, ClientError> {
    static CACHE: Mutex<Weak<Client>> = Mutex::const_new(Weak::new());
    let path = endpoint()?;
    let config = env::Config::podman()?;
    let mut cache = CACHE.lock().await;
    if let Some(client) = cache.upgrade() {
        if matches!(&client.backend, Backend::Podman(p) if p.api.socket.path == path)
            && client.config.command() == config.command()
            && client.config.host_override() == config.host_override()
        {
            return Ok(client);
        }
    }
    let client = connect(path, config, false)
        .await
        .map_err(|(_, cause)| cause)?;
    *cache = Arc::downgrade(&client);
    Ok(client)
}

async fn connect(
    path: PathBuf,
    config: env::Config,
    project: bool,
) -> Result<Arc<Client>, (&'static str, io::Error)> {
    // Compose exposes only the static stage, never socket paths or daemon text.
    let api = Transport::new(path).map_err(|e| ("missing or unsafe rootless Podman socket", e))?;
    let bytes = api
        .send(Method::GET, "/info", Bytes::new())
        .await
        .map_err(|e| ("cannot verify rootless Podman peer or read server info", e))?;
    let info = serde_json::from_slice(&bytes).map_err(|e| {
        (
            "invalid Podman server response",
            io::Error::other(format!("invalid Libpod response: {e}")),
        )
    })?;
    validate_info(&info).map_err(|stage| (stage, io::Error::other(stage)))?;
    let session = if project {
        OnceCell::new_with(Some(
            Session::launch_session(&api.socket, &api.pin, true)
                .await
                .map_err(|e| ("cannot start Podman cleanup helper", e))?,
        ))
    } else {
        OnceCell::new()
    };
    Ok(Arc::new(Client {
        config,
        backend: Backend::Podman(Podman {
            api,
            #[cfg(feature = "docker-compose")]
            project,
            session,
            allocation: Mutex::new(()),
        }),
    }))
}

#[cfg(feature = "docker-compose")]
impl Client {
    pub(crate) fn is_podman_project(&self) -> bool {
        matches!(&self.backend, Backend::Podman(p) if p.project)
    }

    pub(crate) async fn podman_project() -> Result<Arc<Self>, &'static str> {
        let invalid = "invalid native Podman configuration: Compose requires remove mode";
        super::require_managed_podman(false).map_err(|_| invalid)?;
        let config = env::Config::podman().map_err(|_| invalid)?;
        if config.command() != env::Command::Remove {
            return Err(invalid);
        }
        let path = endpoint()
            .map_err(|_| "invalid CONTAINER_HOST or XDG_RUNTIME_DIR for native Podman")?;
        connect(path, config, true)
            .await
            .map_err(|(stage, _)| stage)
    }

    // Pin the inspected image before allocating attachments. Libpod can create
    // anonymous volumes for image VOLUME declarations outside our ledger.
    pub(crate) async fn project_image(&self, image: &str) -> Result<(String, bool), ClientError> {
        let Backend::Podman(p) = &self.backend else {
            return Err(ClientError::UnsupportedPodman("not a Podman project"));
        };
        if !p.image_exists(image).await? {
            p.pull(image, None).await?;
        }
        let metadata = p.image_metadata(image).await?;
        Ok(project_image_config(&metadata)?)
    }

    pub(crate) async fn project_build(
        &self,
        frame: Vec<u8>,
    ) -> Result<(String, bool), ClientError> {
        let Backend::Podman(p) = &self.backend else {
            return Err(ClientError::UnsupportedPodman("not a Podman project"));
        };
        let session = p
            .session
            .get()
            .ok_or_else(|| io::Error::other("missing project session"))?;
        let id = session.build(frame).await?;
        // Never pull a missing build, nor resolve the service through a mutable tag.
        let metadata = p.image_metadata(&id).await?;
        let result = project_image_config(&metadata)?;
        if result.0 != id
            || metadata["Labels"][super::podman_cleanup::IMAGE_SESSION] != session.label()
        {
            return Err(io::Error::other("private image changed").into());
        }
        Ok(result)
    }

    // A native inspect can resolve an ID or a prefix. Never accept that as
    // proof that the exact named object exists. Volumes have no immutable ID.
    pub(crate) async fn project_external(
        &self,
        name: &str,
        network: bool,
    ) -> Result<String, ClientError> {
        let Backend::Podman(p) = &self.backend else {
            return Err(ClientError::UnsupportedPodman("not a Podman project"));
        };
        let collection = if network { "networks" } else { "volumes" };
        let invalid = || ClientError::UnsupportedPodman("invalid external Compose resource");
        let response = p
            .api
            .request(
                Method::GET,
                &format!("/{collection}/{name}/json"),
                Bytes::new(),
            )
            .await?;
        if response.status() != http::StatusCode::OK {
            return Err(invalid());
        }
        let body = transport::collect(response.into_body()).await?;
        if network {
            #[derive(serde::Deserialize)]
            struct Bridge {
                name: String,
                id: String,
                driver: String,
                dns_enabled: bool,
                internal: bool,
                labels: Option<HashMap<String, String>>,
                options: Option<HashMap<String, String>>,
                routes: Option<Vec<serde::de::IgnoredAny>>,
            }
            let item: Bridge = serde_json::from_slice(&body).map_err(|_| invalid())?;
            if item.name != name
                || item.id.len() != 64
                || !item.id.bytes().all(|b| b.is_ascii_hexdigit())
                || item.driver != "bridge"
                || !item.dns_enabled
                || item.internal
                || item.labels.is_some_and(|m| m.contains_key(LABEL))
                || item.options.is_some_and(|m| !m.is_empty())
                || item.routes.is_some_and(|routes| !routes.is_empty())
            {
                return Err(invalid());
            }
            Ok(item.id)
        } else {
            #[derive(serde::Deserialize)]
            struct NamedVolume {
                #[serde(rename = "Anonymous", default)]
                anonymous: bool,
                #[serde(flatten)]
                volume: bollard::models::Volume,
            }
            let item: NamedVolume = serde_json::from_slice(&body).map_err(|_| invalid())?;
            let volume = item.volume;
            if item.anonymous
                || volume.name != name
                || volume.driver != "local"
                || volume.scope != Some(bollard::models::VolumeScopeEnum::LOCAL)
                || !volume.options.is_empty()
                || volume.labels.contains_key(LABEL)
                || !Path::new(&volume.mountpoint).is_absolute()
            {
                return Err(invalid());
            }
            Ok(volume.created_at.ok_or_else(invalid)?.to_string())
        }
    }

    pub(crate) async fn create_project_service(
        &self,
        config: ContainerCreateBody,
        networks: &[NetworkAttachment],
    ) -> Result<String, ClientError> {
        let Backend::Podman(p) = &self.backend else {
            return Err(ClientError::UnsupportedPodman("not a Podman project"));
        };
        // Submit all endpoints together, never briefly start on a fallback
        // network or publish a container awaiting a second connect.
        let mut spec = spec::generate(Default::default(), config)?;
        spec["netns"] = json!({"nsmode":"bridge"});
        for network in networks {
            spec["Networks"][network.name()] = json!({"aliases":network.aliases()});
        }
        p.create_from_spec(spec, true, &[]).await
    }

    pub(crate) fn close_project(
        &self,
    ) -> io::Result<tokio::sync::oneshot::Receiver<io::Result<()>>> {
        if let Backend::Podman(p) = &self.backend {
            if let Some(session) = p.session.get() {
                return session.begin_close();
            }
        }
        Err(io::Error::other("missing project session"))
    }
}

#[cfg(feature = "docker-compose")]
fn project_image_config(metadata: &Value) -> io::Result<(String, bool)> {
    let config = &metadata["Config"];
    if !config.is_object()
        || !(config["Volumes"].is_null()
            || config["Volumes"].as_object().is_some_and(|v| v.is_empty()))
    {
        return Err(io::Error::other(
            "native Compose does not support image volumes",
        ));
    }
    let health = [&metadata["Healthcheck"], &config["Healthcheck"]]
        .iter()
        .any(|h| !h.is_null() && h["Test"][0] != "NONE");
    Ok((id(metadata)?.to_owned(), health))
}

fn id(value: &Value) -> io::Result<&str> {
    value["Id"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("missing or invalid full Libpod ID"))
}

fn name_ok(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

impl Client {
    pub(crate) fn validate_podman_request<I: Image>(
        &self,
        req: &ContainerRequest<I>,
    ) -> Result<(), ClientError> {
        if !self.is_podman() {
            return Ok(());
        }
        let unsupported = |what| Err(ClientError::UnsupportedPodman(what));
        if req.host_config_modifier().is_some() {
            return unsupported("Docker host config modifier");
        }
        if [LABEL, REUSE, DESCRIPTOR, SESSION_ID]
            .iter()
            .any(|key| req.labels().contains_key(*key))
        {
            return unsupported("reserved Podman label");
        }
        if req.platform().is_some() {
            return unsupported("platform override");
        }
        if req.userns_mode().is_some() {
            return unsupported("user namespace override");
        }
        if req.cgroupns_mode().is_some() {
            return unsupported("cgroup namespace override");
        }
        if req.security_opts().is_some() {
            return unsupported("Docker security options");
        }
        if req.ulimits.is_some() {
            return unsupported("ulimits");
        }
        if req.privileged() {
            return unsupported("privileged containers");
        }
        if req
            .health_check()
            .is_some_and(|h| h.start_interval().is_some())
        {
            return unsupported("health check start interval");
        }
        #[cfg(feature = "device-requests")]
        if req.device_requests().is_some() {
            return unsupported("device requests");
        }
        if req.networks().iter().any(|n| {
            n.managed.is_none() && (!name_ok(n.name()) || matches!(n.name(), "host" | "none"))
        }) {
            return unsupported("network mode or name");
        }
        for mount in req.mounts() {
            use crate::core::MountType;
            if !mount.target().is_some_and(|s| Path::new(s).is_absolute()) {
                return unsupported("relative mount target");
            }
            match mount.mount_type() {
                MountType::Volume
                    if mount.managed.is_none() && !mount.source().is_some_and(name_ok) =>
                {
                    return unsupported("invalid volume name")
                }
                MountType::Bind if !mount.source().is_some_and(|s| Path::new(s).is_absolute()) => {
                    return unsupported("relative bind source")
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[cfg(feature = "reusable-containers")]
    pub(crate) fn podman_reuse_labels<I: Image>(
        &self,
        req: &ContainerRequest<I>,
        mut labels: HashMap<String, String>,
    ) -> HashMap<String, String> {
        if self.is_podman() {
            let scope = match req.reuse() {
                crate::ReuseDirective::Always => "always",
                crate::ReuseDirective::CurrentSession => "session",
                crate::ReuseDirective::Never => return labels,
            };
            labels.insert(REUSE.into(), scope.into());
            labels.insert(DESCRIPTOR.into(), req.descriptor());
        }
        labels
    }
}

impl Podman {
    // Managed creation is issued by the helper itself so cancellation cannot
    // lose an accepted allocation. Existing resources never enter its ledger.
    async fn allocate(&self, kind: Kind, mut spec: Value, managed: bool) -> io::Result<Value> {
        let route = match kind {
            Kind::Container => "/containers/create",
            Kind::Volume => "/volumes/create",
            Kind::Network => "/networks/create",
        };
        let body = if managed {
            let session = self
                .session
                .get_or_try_init(|| Session::spawn(&self.api.socket, &self.api.pin))
                .await?;
            let field = if kind == Kind::Volume {
                "Labels"
            } else {
                "labels"
            };
            spec[field][LABEL] = json!(session.label());
            let (status, body) = session.create(kind, serde_json::to_vec(&spec)?).await?;
            if !(200..300).contains(&status) {
                return Err(failure(status, &body, route));
            }
            Bytes::from(body)
        } else {
            self.api
                .send(Method::POST, route, serde_json::to_vec(&spec)?)
                .await?
        };
        Ok(serde_json::from_slice(&body)?)
    }

    async fn ensure(&self, kind: Kind, name: &str) -> io::Result<()> {
        let _lock = self.allocation.lock().await;
        let (collection, body) = match kind {
            Kind::Network => (
                "networks",
                json!({"name":name,"driver":"bridge","dns_enabled":true}),
            ),
            Kind::Volume => ("volumes", json!({"Name":name})),
            Kind::Container => unreachable!(),
        };
        if !self
            .api
            .exists(&format!("/{collection}/{name}/exists"))
            .await?
        {
            // Even if missing, an explicit name remains caller-owned.
            self.allocate(kind, body, false).await?;
        }
        Ok(())
    }

    pub(super) async fn create(
        &self,
        options: CreateContainerOptions,
        mut config: ContainerCreateBody,
        managed: bool,
        explicit_volumes: &[String],
    ) -> Result<String, ClientError> {
        if managed {
            self.session
                .get_or_try_init(|| Session::spawn(&self.api.socket, &self.api.pin))
                .await?;
        }
        let image = config
            .image
            .as_deref()
            .ok_or_else(|| io::Error::other("missing image"))?;
        if !self.image_exists(image).await? {
            self.pull(image, None).await?;
        }
        if config
            .host_config
            .as_ref()
            .and_then(|host| host.publish_all_ports)
            == Some(true)
        {
            let metadata = self.image_metadata(image).await?;
            spec::include_image_ports(&mut config, &metadata)?;
        }
        let spec = spec::generate(options, config)?;
        self.create_from_spec(spec, managed, explicit_volumes).await
    }

    async fn create_from_spec(
        &self,
        spec: Value,
        managed: bool,
        explicit_volumes: &[String],
    ) -> Result<String, ClientError> {
        // Caller-owned volumes persist, so defer creation until image and spec checks pass.
        for name in explicit_volumes {
            self.ensure(Kind::Volume, name).await?;
        }
        let response = self.allocate(Kind::Container, spec, managed).await?;
        Ok(id(&response)?.to_owned())
    }

    pub(super) async fn connect(
        &self,
        network: &str,
        container: &str,
        aliases: &[String],
    ) -> Result<(), ClientError> {
        let body = json!({"container":container,"aliases":aliases});
        self.api
            .send(
                Method::POST,
                &format!("/networks/{network}/connect"),
                body.to_string(),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn inspect_network(&self, name: &str) -> Result<NetworkInspect, ClientError> {
        if !name_ok(name) {
            return Err(ClientError::UnsupportedPodman("network name"));
        }
        let network = self.api.get(&format!("/networks/{name}/json")).await?;
        Ok(NetworkInspect {
            driver: network["driver"].as_str().map(str::to_owned),
            ..Default::default()
        })
    }

    pub(super) async fn inspect(
        &self,
        container: &str,
    ) -> Result<ContainerInspectResponse, ClientError> {
        let raw = self
            .api
            .get(&format!("/containers/{container}/json"))
            .await?;
        if id(&raw)? != container {
            return Err(io::Error::other("Libpod inspect ID mismatch").into());
        }
        spec::inspect(raw)
    }

    pub(super) async fn action(&self, container: &str, action: &str) -> Result<(), ClientError> {
        let path = format!("/containers/{container}/{action}");
        let res = self.api.request(Method::POST, &path, Bytes::new()).await?;
        if res.status() == 304 || res.status().is_success() {
            return Ok(());
        }
        let status = res.status().as_u16();
        let body = transport::collect(res.into_body()).await?;
        Err(failure(status, &body, &path).into())
    }

    pub(super) async fn stop(
        &self,
        container: &str,
        seconds: Option<i32>,
    ) -> Result<(), ClientError> {
        let route = match seconds {
            Some(t) if t < 0 => {
                return Err(ClientError::UnsupportedPodman("negative stop timeout"))
            }
            Some(t) => format!("stop?timeout={t}"),
            None => "stop".into(),
        };
        self.action(container, &route).await
    }

    pub(super) async fn remove(&self, container: &str, automatic: bool) -> Result<(), ClientError> {
        let raw = self
            .api
            .get(&format!("/containers/{container}/json"))
            .await?;
        let owner = raw["Config"]["Labels"][LABEL].as_str();
        if id(&raw)? != container
            || (automatic || owner.is_some())
                && (owner.is_none() || owner != self.session.get().map(Session::label))
        {
            return Err(io::Error::other("refusing to remove unverified Podman container").into());
        }
        self.api
            .send(
                Method::DELETE,
                &format!("/containers/{container}?force=true&timeout=1"),
                Bytes::new(),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn upload(&self, container: &str, tar: Bytes) -> Result<(), ClientError> {
        self.api
            .send(
                Method::PUT,
                &format!("/containers/{container}/archive?path=/"),
                tar,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn download(
        &self,
        container: &str,
        path: &str,
    ) -> Result<impl tokio::io::AsyncRead + Unpin, ClientError> {
        let body = self
            .api
            .success(
                Method::GET,
                &format!("/containers/{container}/archive?path={}", query(path)),
                Bytes::new(),
            )
            .await?;
        Ok(transport::reader(body))
    }

    #[cfg(feature = "reusable-containers")]
    pub(super) async fn reusable(
        &self,
        name: Option<&str>,
        network: Option<&str>,
        labels: &HashMap<String, String>,
    ) -> Result<Option<super::ContainerInfo>, ClientError> {
        let filters =
            json!({"label":labels.iter().map(|(k,v)|format!("{k}={v}")).collect::<Vec<_>>()});
        let list = self
            .api
            .get(&format!(
                "/containers/json?all=true&filters={}",
                query(&filters.to_string())
            ))
            .await?;
        let entries = list
            .as_array()
            .ok_or_else(|| io::Error::other("invalid Libpod container list"))?;
        let matches = |values: &Value, key: &str| {
            values
                .as_array()
                .is_some_and(|xs| xs.iter().any(|v| v == key))
        };
        let Some(descriptor) = labels.get(DESCRIPTOR) else {
            return Ok(None);
        };
        let session = match labels.get(REUSE).map(String::as_str) {
            Some("always") => None,
            Some("session") if labels.contains_key(SESSION_ID) => labels.get(SESSION_ID),
            _ => return Ok(None),
        };
        let compatible = |actual: &Value| {
            actual[LABEL].is_null()
                && actual[SESSION_ID].as_str() == session.map(String::as_str)
                && labels.iter().all(|(k, v)| actual[k] == *v)
        };
        let candidates = entries
            .iter()
            .filter(|item| {
                name.is_none_or(|n| matches(&item["Names"], n))
                    && network.is_none_or(|n| matches(&item["Networks"], n))
                    && compatible(&item["Labels"])
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() || !self.image_exists(descriptor).await? {
            return Ok(None);
        }
        // Tags can move. Compare both reports against the current local image
        // ID, not just the request descriptor recorded at creation.
        let metadata = self.image_metadata(descriptor).await?;
        // Libpod inherits image labels. Neither container report can distinguish
        // inherited reuse markers from an explicit opt-in.
        if !metadata["Config"].is_object() {
            return Ok(None);
        }
        for source in [&metadata["Config"]["Labels"], &metadata["Labels"]] {
            if !source.is_null()
                && (!source.is_object()
                    || [REUSE, DESCRIPTOR, SESSION_ID]
                        .iter()
                        .any(|key| source.get(*key).is_some()))
            {
                return Ok(None);
            }
        }
        let image = &metadata["Id"];
        for item in candidates {
            if item["ImageID"] != *image {
                continue;
            }
            let key = id(item)?.to_owned();
            let raw = self.api.get(&format!("/containers/{key}/json")).await?;
            if id(&raw)? != key
                || raw["Image"] != *image
                || name.is_some_and(|n| raw["Name"] != n)
                || !compatible(&raw["Config"]["Labels"])
            {
                continue;
            }
            let is_running = spec::inspect(raw)?
                .state
                .is_some_and(|s| s.running == Some(true));
            return Ok(Some(super::ContainerInfo {
                id: key,
                is_running,
            }));
        }
        Ok(None)
    }
}
