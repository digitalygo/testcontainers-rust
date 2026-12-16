use bollard::models::MountType;

use super::*;

// Libpod's publish_image_ports leaves HostIP unspecified. Merge image EXPOSE
// declarations with the runner's ports before building explicit mappings.
pub(super) fn include_image_ports(
    config: &mut ContainerCreateBody,
    metadata: &Value,
) -> io::Result<()> {
    match &metadata["Config"]["ExposedPorts"] {
        Value::Null => (),
        Value::Object(ports) => config
            .exposed_ports
            .get_or_insert_with(Vec::new)
            .extend(ports.keys().cloned()),
        _ => return Err(io::Error::other("invalid Libpod image exposed ports")),
    }
    Ok(())
}

/// Translate the runner's resolved settings to pkg/specgen.SpecGenerator,
/// not a Docker create body. In particular Env is a map and the two types
/// of mounts use different wire formats.
pub(super) fn generate(
    options: CreateContainerOptions,
    config: ContainerCreateBody,
) -> Result<Value, ClientError> {
    let host = config.host_config.unwrap_or_default();
    let mut env = HashMap::new();
    for entry in config.env.as_deref().unwrap_or_default() {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| io::Error::other("invalid environment entry"))?;
        env.insert(key, value);
    }
    let mut mounts = Vec::new();
    let mut volumes = Vec::new();
    for m in host.mounts.unwrap_or_default() {
        let mode = if m.read_only == Some(true) {
            "ro"
        } else {
            "rw"
        };
        match m.typ {
            Some(MountType::VOLUME) => volumes.push(json!({"Name":m.source,"Dest":m.target,"Options":[mode]})),
            Some(MountType::BIND) => mounts.push(json!({"type":"bind","source":m.source,"destination":m.target,"options":["rbind",mode]})),
            Some(MountType::TMPFS) => {
                let mut options = vec![mode.to_string()];
                if let Some(tmpfs) = m.tmpfs_options {
                    if let Some(size) = tmpfs.size_bytes { options.push(format!("size={size}")); }
                    if let Some(mode) = tmpfs.mode { options.push(format!("mode={mode:o}")); }
                }
                mounts.push(json!({"type":"tmpfs","source":"tmpfs","destination":m.target,"options":options}));
            }
            _ => return Err(ClientError::UnsupportedPodman("mount type")),
        }
    }
    let mut mappings = Vec::new();
    let bindings = host.port_bindings.unwrap_or_default();
    for port in config.exposed_ports.unwrap_or_default() {
        let (number, protocol) = port
            .split_once('/')
            .ok_or_else(|| io::Error::other("invalid exposed port"))?;
        let number = number.parse::<u16>().map_err(io::Error::other)?;
        let host_port = match bindings
            .get(&port)
            .and_then(Option::as_ref)
            .and_then(|b| b.first())
            .and_then(|b| b.host_port.as_ref())
        {
            Some(port) => port.parse::<u16>().map_err(io::Error::other)?,
            None if host.publish_all_ports == Some(true) => 0,
            None => continue,
        };
        let mapping = json!({"container_port":number,"host_ip":"127.0.0.1","host_port":host_port,"protocol":protocol,"range":1});
        if !mappings.contains(&mapping) {
            mappings.push(mapping);
        }
    }
    // A base image can carry labels too. Explicitly override any inherited
    // reuse opt-in, including when the reusable-containers feature is off.
    let mut labels = config.labels.unwrap_or_default();
    labels.entry(REUSE.into()).or_insert_with(|| "never".into());
    let mut spec = json!({
        "name":options.name, "image":config.image, "hostname":config.hostname,
        "command":config.cmd, "entrypoint":config.entrypoint, "env":env,
        "labels":labels, "stdin":config.open_stdin, "user":config.user,
        "work_dir":config.working_dir, "healthconfig":config.healthcheck,
        "mounts":mounts,"volumes":volumes,"shm_size":host.shm_size,
        "read_only_filesystem":host.readonly_rootfs,"privileged":false,
        "cap_add":host.cap_add,"cap_drop":host.cap_drop,"hostadd":host.extra_hosts,
        "portmappings":mappings,"publish_image_ports":false,
    });
    if let Some(network) = host.network_mode.filter(|n| n != "default") {
        spec["netns"] = json!({"nsmode":"bridge"});
        if network != "bridge" {
            let aliases = config
                .networking_config
                .and_then(|c| c.endpoints_config)
                .and_then(|mut e| e.remove(&network))
                .and_then(|e| e.aliases)
                .unwrap_or_default();
            spec["Networks"][network] = json!({"aliases":aliases});
        }
    }
    spec.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    Ok(spec)
}

/// Only project the subset consumed by the SDK. Libpod has additional states
/// (configured), mount types and host settings outside Bollard's enums.
pub(super) fn inspect(raw: Value) -> Result<ContainerInspectResponse, ClientError> {
    if !raw["State"]["Running"].is_boolean() {
        return Err(io::Error::other("missing Libpod container state").into());
    }
    let networks = &raw["NetworkSettings"]["Networks"];
    let mode = networks
        .as_object()
        .and_then(|map| map.keys().next())
        .map(String::as_str)
        .or_else(|| raw["HostConfig"]["NetworkMode"].as_str());
    let result = json!({
        "Id":raw["Id"],
        "State":{"Running":raw["State"]["Running"],"ExitCode":raw["State"]["ExitCode"],"Health":raw["State"]["Health"]},
        "HostConfig":{"NetworkMode":mode},
        "NetworkSettings":{"Ports":raw["NetworkSettings"]["Ports"],"Networks":networks}
    });
    serde_json::from_value(result)
        .map_err(|e| io::Error::other(format!("invalid Libpod inspect response: {e}")).into())
}
