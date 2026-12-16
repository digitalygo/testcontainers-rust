//! One project, one private Libpod client. No label discovery or shared runner cache.
mod context;
#[cfg(test)]
mod context_tests;
mod document;
mod interpolate;
#[cfg(test)]
mod tests;

use std::{io, time::Duration};

use bollard::models::{ContainerCreateBody, HealthStatusEnum, HostConfig, PortBinding};
use tokio::{
    io::AsyncReadExt,
    time::{sleep, timeout},
};

use super::*;
use crate::core::client::ClientError;

pub(super) fn unsupported() -> ComposeError {
    ClientError::UnsupportedPodman("Compose requires matching file lists, remove mode, default volume removal, no forced pull/image removal or project directory").into()
}

fn failure(stage: &'static str) -> ComposeError {
    ClientError::Podman(io::Error::other(stage)).into()
}

pub(super) fn project(
    local: LocalComposeOptions,
    containerised: ContainerisedComposeOptions,
) -> Result<DockerCompose> {
    if !(1..=8).contains(&local.compose_files.len())
        || local
            .compose_files
            .iter()
            .any(|path| path.as_os_str().is_empty())
        || !local
            .compose_files
            .iter()
            .map(|p| p.as_os_str())
            .eq(containerised.compose_files.iter().map(|p| p.as_os_str()))
        || containerised.project_directory.is_some()
    {
        return Err(unsupported());
    }
    Ok(DockerCompose::new(Arc::new(client::ComposeClient::Native(
        local.compose_files,
    ))))
}

async fn read_plan(
    paths: &[PathBuf],
    vars: &HashMap<String, String>,
) -> Result<Vec<document::Service>> {
    let invalid = || failure("invalid or unsupported native Compose document or file");
    let mut remaining = document::MAX_BYTES;
    let mut files = Vec::new();
    let mut first = None;
    for path in paths {
        // O_NONBLOCK prevents a FIFO from wedging the filesystem worker before fstat.
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(path)
            .await
            .map_err(|_| invalid())?;
        if !file.metadata().await.map_err(|_| invalid())?.is_file() {
            return Err(invalid());
        }
        let mut text = String::new();
        (&mut file)
            .take(remaining as u64 + 1)
            .read_to_string(&mut text)
            .await
            .map_err(|_| invalid())?;
        remaining = remaining.checked_sub(text.len()).ok_or_else(invalid)?;
        if first.is_none() {
            first = Some(file.into_std().await);
        }
        files.push(text);
    }
    let plan = document::parse(&files, vars).ok_or_else(invalid)?;
    if !plan.iter().any(|s| s.build.is_some()) {
        return Ok(plan);
    }
    let first = first.ok_or_else(invalid)?;
    tokio::task::spawn_blocking(move || context::prepare(first, plan))
        .await
        .map_err(|_| invalid())?
        .map_err(|_| invalid())
}

type Project = (Arc<Client>, HashMap<String, RawContainer>);

pub(super) type Completion = io::Result<tokio::sync::oneshot::Receiver<io::Result<()>>>;

// On error or cancellation start cleanup immediately. Keep only the receipt so
// a later explicit down can still observe failure or wait for actual removal.
struct Startup<'a> {
    client: Option<&'a Client>,
    receipt: &'a mut Option<Completion>,
}

impl Drop for Startup<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.client {
            *self.receipt = Some(client.close_project());
        }
    }
}

pub(super) async fn up(stack: &mut DockerCompose, paths: &[PathBuf]) -> Result<Project> {
    if stack.docker_client.is_some() || stack.native_cleanup.is_some() {
        return Err(failure("native Compose project already started or closing"));
    }
    if stack.pull || stack.remove_images || !stack.remove_volumes {
        return Err(unsupported());
    }
    let deadline = Duration::from_secs(60);
    for wait in stack.wait_strategies.values() {
        if matches!(wait, WaitFor::Exit(_) if stack.wait)
            || matches!(wait, WaitFor::Duration { length } if *length >= deadline)
        {
            return Err(failure(
                "native Compose wait conflicts with running state or startup timeout",
            ));
        }
    }
    timeout(deadline, async {
        let mut plan = read_plan(paths, &stack.env_vars).await?;
        if stack.build && !plan.iter().any(|s| s.build.is_some()) {
            return Err(unsupported());
        }
        if stack
            .wait_strategies
            .keys()
            .any(|key| !plan.iter().any(|service| service.name == *key))
        {
            return Err(failure("native Compose wait references an unknown service"));
        }
        // Keep all ownership local until the last wait succeeds. Dropping this
        // future closes the private queue; the sequencer settles accepted creates.
        let client = Client::podman_project().await.map_err(failure)?;
        let mut startup = Startup {
            client: Some(&client),
            receipt: &mut stack.native_cleanup,
        };
        let mut external = Externals::default();
        for service in &plan {
            external
                .check(&client, service)
                .await
                .map_err(|_| failure("invalid or missing external Compose resource"))?;
        }
        let mut images = HashMap::new();
        let mut health_checks = std::collections::HashSet::new();
        for service in &mut plan {
            if let Some(build) = service.build.take() {
                let (id, health) = client
                    .project_build(build.frame)
                    .await
                    .map_err(|_| failure("native Compose private image build failed"))?;
                if health {
                    health_checks.insert(service.name.clone());
                }
                service.image = id;
                continue;
            }
            if !images.contains_key(&service.image) {
                let resolved = client.project_image(&service.image).await.map_err(|_| {
                    failure(
                        "native Compose image unavailable, invalid or declares unsupported volumes",
                    )
                })?;
                images.insert(service.image.clone(), resolved);
            }
            let (id, health) = &images[&service.image];
            if *health {
                health_checks.insert(service.name.clone());
            }
            service.image.clone_from(id);
        }
        let mut services = HashMap::new();
        for service in plan {
            let name = service.name.clone();
            let raw = start(&client, service, &mut external)
                .await
                .map_err(|_| failure("native Compose service creation or start failed"))?;
            services.insert(name, raw);
        }
        for (name, wait) in &stack.wait_strategies {
            let service = &services[name];
            wait.clone()
                .wait_until_ready(&client, service)
                .await
                .map_err(|_| failure("native Compose service wait failed"))?;
        }
        if stack.wait {
            loop {
                let mut ready = true;
                for (name, service) in &services {
                    let state = client
                        .inspect(service.id())
                        .await
                        .ok()
                        .and_then(|i| i.state)
                        .filter(|s| s.running == Some(true))
                        .ok_or_else(|| failure("native Compose service not running"))?;
                    ready &= healthy(state.health.map(|h| h.status), health_checks.contains(name))?;
                }
                if ready {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
        startup.client = None;
        drop(startup);
        Ok((client, services))
    })
    .await
    .map_err(|_| failure("native Compose startup timed out"))?
}

fn healthy(report: Option<Option<HealthStatusEnum>>, required: bool) -> Result<bool> {
    match report {
        None | Some(Some(HealthStatusEnum::NONE)) if !required => Ok(true),
        Some(Some(HealthStatusEnum::HEALTHY)) => Ok(true),
        Some(Some(HealthStatusEnum::STARTING)) => Ok(false),
        _ => Err(failure("native Compose service health check failed")),
    }
}

#[derive(Default)]
struct Externals {
    networks: HashMap<String, String>,
    volumes: HashMap<String, String>,
}

impl Externals {
    async fn check(
        &mut self,
        client: &Client,
        service: &document::Service,
    ) -> std::result::Result<(), ClientError> {
        let networks = service
            .networks
            .iter()
            .filter(|n| n.managed.is_none())
            .map(|n| (true, n.name()));
        let volumes = service
            .mounts
            .iter()
            .filter_map(|m| m.source().map(|name| (false, name)));
        for (network, name) in networks.chain(volumes) {
            let identity = client.project_external(name, network).await?;
            self.pin(network, name, identity)?;
        }
        Ok(())
    }

    fn pin(
        &mut self,
        network: bool,
        name: &str,
        identity: String,
    ) -> std::result::Result<(), ClientError> {
        let pins = if network {
            &mut self.networks
        } else {
            &mut self.volumes
        };
        if let Some(previous) = pins.get(name) {
            if *previous != identity {
                return Err(ClientError::UnsupportedPodman(
                    "external Compose resource changed",
                ));
            }
        } else {
            if network && pins.values().any(|id| *id == identity) {
                return Err(ClientError::UnsupportedPodman(
                    "ambiguous external Compose network",
                ));
            }
            pins.insert(name.to_owned(), identity);
        }
        Ok(())
    }
}

async fn start(
    client: &Arc<Client>,
    mut service: document::Service,
    external: &mut Externals,
) -> std::result::Result<RawContainer, ClientError> {
    // Never pass external names to the generic runner's ensure paths.
    for network in &mut service.networks {
        if network.managed.is_some() {
            client
                .prepare_podman_networks(std::slice::from_mut(network))
                .await?;
        }
    }
    let (mounts, _) = client
        .prepare_podman_mounts(service.mounts.iter().collect())
        .await?;
    external.check(client, &service).await?;
    let bindings: HashMap<_, _> = service
        .ports
        .into_iter()
        .map(|(target, host)| {
            (
                format!("{target}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".into()),
                    host_port: Some(host.to_string()),
                }]),
            )
        })
        .collect();
    let config = ContainerCreateBody {
        image: Some(service.image),
        cmd: service.command,
        env: Some(service.env),
        exposed_ports: Some(bindings.keys().cloned().collect()),
        host_config: Some(HostConfig {
            mounts: Some(mounts),
            port_bindings: Some(bindings),
            publish_all_ports: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let id = client
        .create_project_service(config, &service.networks)
        .await?;
    client.start_container(&id).await?;
    Ok(RawContainer::new(id, client.clone()))
}

pub(super) async fn down(receipt: Completion) -> Result<()> {
    let incomplete = |_| failure("native Compose cleanup incomplete");
    let completion = receipt.map_err(incomplete)?;
    timeout(Duration::from_secs(75), completion)
        .await
        .map_err(|_| failure("native Compose cleanup timed out"))?
        .map_err(|_| failure("native Compose cleanup helper disconnected"))?
        .map_err(incomplete)
}
