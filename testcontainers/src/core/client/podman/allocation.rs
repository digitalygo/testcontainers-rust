use std::{fs::File, io::Read, time::SystemTime};

use ferroid::{base32::Base32Ext, id::ULID};

use super::*;
use crate::core::{
    client::podman_cleanup::COLLISION,
    managed::{Allocation, Managed},
    Mount, MountType,
};

fn generated_name() -> io::Result<String> {
    let ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    if ms >= 1 << 48 {
        return Err(io::Error::other("ULID timestamp out of range"));
    }
    let mut bytes = (ms << 80).to_be_bytes();
    File::open("/dev/urandom")?.read_exact(&mut bytes[6..])?;
    Ok(format!(
        "tc-{}",
        ULID::from_raw(u128::from_be_bytes(bytes)).encode()
    ))
}

impl Client {
    pub(crate) async fn check_managed_attachments<I: Image>(
        self: &Arc<Self>,
        req: &ContainerRequest<I>,
    ) -> Result<(), ClientError> {
        let handles: Vec<_> = req
            .networks()
            .iter()
            .filter_map(|n| n.managed.as_ref())
            .chain(req.mounts().filter_map(|m| m.managed.as_ref()))
            .collect();
        for handle in handles {
            handle.0.lock().await.check_owner(self)?;
        }
        Ok(())
    }

    pub(crate) async fn prepare_podman_networks(
        self: &Arc<Self>,
        networks: &mut [NetworkAttachment],
    ) -> Result<(), ClientError> {
        if let Backend::Podman(p) = &self.backend {
            for network in networks {
                if let Some(handle) = &network.managed {
                    network.name = p.resolve(self, Kind::Network, handle).await?;
                } else if !matches!(network.name(), "bridge" | "default") {
                    p.ensure(Kind::Network, network.name()).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn prepare_podman_mounts(
        self: &Arc<Self>,
        mounts: Vec<&Mount>,
    ) -> Result<(Vec<bollard::models::Mount>, Vec<String>), ClientError> {
        let mut result = Vec::new();
        let mut explicit = Vec::new();
        if let Backend::Podman(p) = &self.backend {
            for mount in mounts {
                let mut wire = bollard::models::Mount::from(mount);
                if let Some(handle) = &mount.managed {
                    wire.source = Some(p.resolve(self, Kind::Volume, handle).await?);
                } else if mount.mount_type() == MountType::Volume {
                    explicit.push(mount.source().unwrap_or_default().to_owned());
                }
                result.push(wire);
            }
        }
        Ok((result, explicit))
    }
}

impl Allocation {
    fn check_owner(&self, client: &Arc<Client>) -> io::Result<()> {
        match self {
            Self::Ready { client: owner, .. } if !Arc::ptr_eq(client, owner) => Err(
                io::Error::other("managed attachment belongs to another Podman session"),
            ),
            Self::Unresolved => Err(io::Error::other("unresolved Podman allocation")),
            _ => Ok(()),
        }
    }
}

impl Podman {
    async fn resolve(
        &self,
        client: &Arc<Client>,
        kind: Kind,
        handle: &Managed,
    ) -> io::Result<String> {
        let mut state = handle.0.lock().await;
        state.check_owner(client)?;
        let session = self
            .session
            .get_or_try_init(|| Session::spawn(&self.api.socket, &self.api.pin))
            .await?;
        if let Allocation::Ready {
            name, network_id, ..
        } = &*state
        {
            let valid = if let Some(id) = network_id {
                let item = self.api.get(&format!("/networks/{name}/json")).await?;
                item["name"] == *name
                    && item["id"] == *id
                    && item["labels"][LABEL] == session.label()
            } else {
                let item = self.api.get(&format!("/volumes/{name}/json")).await?;
                item["Name"] == *name && item["Labels"][LABEL] == session.label()
            };
            if !valid {
                return Err(io::Error::other("managed attachment identity mismatch"));
            }
            return Ok(name.clone());
        }
        // Dropping this future must not let a clone submit a second allocation.
        *state = Allocation::Unresolved;
        let (name, network_id) = session.allocate_named(kind).await?;
        *state = Allocation::Ready {
            client: client.clone(),
            name: name.clone(),
            network_id,
        };
        Ok(name)
    }
}

impl Session {
    pub(in crate::core::client) async fn allocate_named(
        &self,
        kind: Kind,
    ) -> io::Result<(String, Option<String>)> {
        for _ in 0..3 {
            let name = generated_name()?;
            let spec = match kind {
                Kind::Network => {
                    json!({"name":name,"driver":"bridge","dns_enabled":true,"labels":{(LABEL):self.label()}})
                }
                Kind::Volume => json!({"Name":name,"Labels":{(LABEL):self.label()}}),
                Kind::Container => unreachable!(),
            };
            let (status, body) = self.create(kind, serde_json::to_vec(&spec)?).await?;
            if status == COLLISION {
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(io::Error::other(format!(
                    "managed {kind:?} create failed: HTTP {status}"
                )));
            }
            let item: Value = serde_json::from_slice(&body)?;
            let network_id = if kind == Kind::Network {
                Some(
                    item["id"]
                        .as_str()
                        .ok_or_else(|| io::Error::other("missing network ID"))?
                        .to_owned(),
                )
            } else {
                None
            };
            return Ok((name, network_id));
        }
        Err(io::Error::other(
            "managed Podman name collision limit reached",
        ))
    }
}
