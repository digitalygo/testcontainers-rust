use std::sync::{Arc, OnceLock, Weak};

use tokio::sync::Mutex;

use crate::core::{
    client::{Client, ClientError},
    env::{self, ConfigurationError},
};

pub(crate) fn podman_selected() -> Result<bool, ClientError> {
    match std::env::var("TESTCONTAINERS_PROVIDER") {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(value) if value == "docker" => Ok(false),
        Ok(value) if value == "podman" => Ok(true),
        _ => Err(ConfigurationError::InvalidProvider.into()),
    }
}

pub(crate) fn require_managed_podman(reusable: bool) -> Result<(), ClientError> {
    if !podman_selected()? || reusable {
        return Err(ClientError::UnsupportedPodman(
            "managed attachments require native Podman without reuse",
        ));
    }
    #[cfg(target_os = "linux")]
    if super::env::Config::podman()?.command() != super::env::Command::Remove {
        return Err(ClientError::UnsupportedPodman(
            "managed attachments require remove mode",
        ));
    }
    Ok(())
}

pub(crate) fn require_docker(operation: &'static str) -> Result<(), ClientError> {
    if podman_selected()? {
        return Err(ClientError::UnsupportedPodman(operation));
    }
    Ok(())
}

// We use `Weak` in order not to prevent `Drop` of being called.
// Instead, we re-create the client if it was dropped and asked one more time.
// This way we provide on `Drop` guarantees and avoid unnecessary instantiation at the same time.
static DOCKER_CLIENT: OnceLock<Mutex<Weak<Client>>> = OnceLock::new();

impl Client {
    /// Returns a client instance, reusing already created or initializing a new one.
    pub(crate) async fn lazy_client() -> Result<Arc<Client>, ClientError> {
        if podman_selected()? {
            #[cfg(target_os = "linux")]
            return super::podman::client().await;
            #[cfg(not(target_os = "linux"))]
            return Err(ClientError::UnsupportedPodman("non-Linux host"));
        }
        let (client, ()) = Self::lazy_docker_client(|_| Ok(())).await?;
        Ok(client)
    }

    /// Validate or prepare a Docker-only operation against the same configuration used by
    /// the client, before negotiating a new connection.
    pub(crate) async fn lazy_docker_client<T>(
        prepare: impl FnOnce(&env::Config) -> Result<T, ClientError>,
    ) -> Result<(Arc<Self>, T), ClientError> {
        let mut guard = DOCKER_CLIENT
            .get_or_init(|| Mutex::new(Weak::new()))
            .lock()
            .await;

        if let Some(client) = guard.upgrade() {
            let prepared = prepare(&client.config)?;
            Ok((client, prepared))
        } else {
            let mut config = env::Config::load::<env::Os>().await?;
            config.resolve_docker_host();
            let prepared = prepare(&config)?;
            let client = Arc::new(Client::new_with_config(config).await?);
            *guard = Arc::downgrade(&client);
            Ok((client, prepared))
        }
    }
}

/// Returns a configured Docker client instance.
///
/// This function provides access to the underlying Docker client ([`bollard`]).
/// While this method is publicly exposed, it is not intended for frequent use.
/// It can be useful in scenarios where you need to interact with the Docker API directly using an already configured client.
///
/// This method returns a lazily-created client, reusing an existing one if available.
pub async fn docker_client_instance() -> Result<bollard::Docker, ClientError> {
    require_docker("raw Docker client")?;
    Client::lazy_client().await?.docker().cloned()
}
