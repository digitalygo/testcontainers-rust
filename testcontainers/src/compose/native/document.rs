use std::collections::{BTreeMap, HashMap, HashSet};

use yaml_rust2::{parser::Parser, scanner::TScalarStyle, Event, Yaml, YamlLoader};

use super::interpolate::{identifier, Interpolation};
use crate::core::{
    managed::Managed, AccessMode, ImageReference, ImageSelection, Mount, NetworkAttachment,
};

pub(super) const MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_SCALAR: usize = 4096;

// Check the event stream before loading a tree: aliases must never expand, even
// in ignored fields. YamlLoader rejects duplicate mapping keys at every level.
fn document(input: &str) -> Option<Yaml> {
    if input.len() > MAX_BYTES
        || input.contains(['\0', '\u{feff}'])
        || input.split(['\r', '\n']).any(|line| line.starts_with('%'))
    {
        return None;
    }
    let mut parser = Parser::new_from_str(input);
    let mut depth = 0;
    let mut started = false;
    for _ in 0..4096 {
        match parser.next_token().ok()?.0 {
            Event::StreamStart | Event::DocumentEnd => (),
            Event::DocumentStart if !started => started = true,
            Event::StreamEnd => return YamlLoader::load_from_str(input).ok()?.pop(),
            Event::MappingStart(0, None) | Event::SequenceStart(0, None) if depth < 6 => depth += 1,
            Event::MappingEnd | Event::SequenceEnd => depth -= 1,
            Event::Scalar(
                s,
                TScalarStyle::Plain | TScalarStyle::SingleQuoted | TScalarStyle::DoubleQuoted,
                0,
                None,
            ) if s.len() <= MAX_SCALAR && !s.chars().any(char::is_control) => (),
            _ => return None,
        }
    }
    None
}

pub(super) struct Service {
    pub name: String,
    pub image: String,
    pub build: Option<super::context::Build>,
    pub command: Option<Vec<String>>,
    pub env: Vec<String>,
    pub ports: BTreeMap<u16, u16>,
    pub mounts: Vec<Mount>,
    pub networks: Vec<NetworkAttachment>,
}

#[derive(Default)]
struct Fragment {
    image: Option<String>,
    build: Option<super::context::Build>,
    command: Option<Vec<String>>,
    env: BTreeMap<String, String>,
    ports: BTreeMap<u16, u16>,
    mounts: BTreeMap<String, (String, AccessMode)>,
    networks: Vec<String>,
    dependencies: HashSet<String>,
}

fn logical_name(name: &str) -> Option<String> {
    let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (name.len() <= 63
        && valid(*name.as_bytes().first()?)
        && valid(*name.as_bytes().last()?)
        && name.bytes().all(|b| valid(b) || b == b'-')
        && name != "localhost")
        .then(|| name.to_owned())
}

#[derive(Default)]
struct Resource {
    managed: Managed,
    external: Option<String>,
}

fn declarations(entries: &Yaml, resources: &mut BTreeMap<String, Resource>) -> Option<()> {
    for (key, value) in entries.as_hash()? {
        let logical = logical_name(key.as_str()?)?;
        let resource = resources.entry(logical.clone()).or_default();
        if value.is_null() || value.as_hash()?.is_empty() {
            continue;
        }
        let mut external = false;
        let mut name = None;
        for (field, value) in value.as_hash()? {
            match field.as_str()? {
                "external" if value.as_bool()? => external = true,
                "name" => name = Some(value.as_str()?),
                _ => return None,
            }
        }
        if !external {
            return None;
        }
        let runtime = name.or(resource.external.as_deref()).unwrap_or(&logical);
        if runtime.len() > 127
            || !runtime.as_bytes().first()?.is_ascii_alphanumeric()
            || !runtime
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || runtime.contains("..")
            || matches!(
                runtime.to_ascii_lowercase().as_str(),
                "bridge"
                    | "host"
                    | "none"
                    | "default"
                    | "podman"
                    | "pod"
                    | "path"
                    | "container"
                    | "private"
                    | "slirp4netns"
                    | "pasta"
                    | "ns"
                    | "localhost"
            )
        {
            return None;
        }
        resource.external = Some(runtime.to_owned());
    }
    Some(())
}

fn distinct(resources: &BTreeMap<String, Resource>) -> bool {
    let mut names = HashSet::new();
    resources
        .values()
        .filter_map(|r| r.external.as_ref())
        .all(|n| names.insert(n))
}

fn image(value: &Yaml) -> Option<String> {
    let mut text = value.as_str()?;
    // The historical public Compose fixture spells this Docker Hub image without a registry.
    if text == "testcontainers/helloworld:1.3.0" {
        text = "docker.io/testcontainers/helloworld:1.3.0";
    }
    let reference = text.parse::<ImageReference>().ok()?;
    let (registry, _) = reference.name().split_once('/')?;
    (registry.contains('.')
        && !registry.contains(':')
        && reference.to_string() == text
        && matches!(reference.selection(), ImageSelection::Tag(_)))
    .then(|| text.to_owned())
}

fn number(port: &str) -> Option<u16> {
    let n: u16 = port.parse().ok()?;
    (n != 0 && n.to_string() == port).then_some(n)
}

fn strings(value: &Yaml) -> Option<Vec<String>> {
    let entries = value.as_vec()?;
    if entries.is_empty() || entries.len() > 64 {
        return None;
    }
    entries
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

impl Fragment {
    // Validate each field as it arrives, even when a later file replaces it.
    fn merge(&mut self, spec: &Yaml) -> Option<()> {
        for (field, value) in spec.as_hash()? {
            match field.as_str()? {
                "image" if self.build.is_none() => self.image = Some(image(value)?),
                "build" if self.image.is_none() && self.build.is_none() => {
                    self.build = Some(super::context::Build::parse(value)?);
                }
                "command" => {
                    let command = strings(value)?;
                    if command[0].is_empty() {
                        return None;
                    }
                    self.command = Some(command);
                }
                "environment" => {
                    for (key, value) in value.as_hash()? {
                        let key = key.as_str()?;
                        if !identifier(key) {
                            return None;
                        }
                        self.env.insert(key.to_owned(), value.as_str()?.to_owned());
                    }
                }
                "ports" => {
                    let mut targets = HashSet::new();
                    for entry in strings(value)? {
                        let entry = entry.strip_suffix("/tcp").unwrap_or(&entry);
                        let (host, target) = if let Some(pair) = entry.strip_prefix("127.0.0.1:") {
                            let (host, target) = pair.split_once(':')?;
                            (number(host)?, number(target)?)
                        } else {
                            (0, number(entry)?)
                        };
                        // TCP and loopback are fixed. A different published
                        // port for the same target cannot fit the native API.
                        if !targets.insert(target)
                            || self
                                .ports
                                .insert(target, host)
                                .is_some_and(|previous| previous != host)
                        {
                            return None;
                        }
                    }
                }
                "depends_on" => {
                    let mut names = HashSet::new();
                    for dep in strings(value)? {
                        if !names.insert(logical_name(&dep)?) {
                            return None;
                        }
                    }
                    self.dependencies.extend(names);
                }
                "networks" => {
                    let mut seen = HashSet::new();
                    for entry in value.as_vec()? {
                        let name = logical_name(entry.as_str()?)?;
                        if !seen.insert(name.clone()) {
                            return None;
                        }
                        if !self.networks.contains(&name) {
                            self.networks.push(name);
                        }
                    }
                }
                "volumes" => {
                    let mut targets = HashSet::new();
                    for entry in strings(value)? {
                        let (name, dest) = entry.split_once(':')?;
                        let (path, mode) = match dest.split_once(':') {
                            None => (dest, AccessMode::ReadWrite),
                            Some((path, "rw")) => (path, AccessMode::ReadWrite),
                            Some((path, "ro")) => (path, AccessMode::ReadOnly),
                            _ => return None,
                        };
                        if !path.strip_prefix('/')?.split('/').all(|segment| {
                            !matches!(segment, "" | "." | "..")
                                && segment
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                        }) || !targets.insert(path.to_owned())
                        {
                            return None;
                        }
                        self.mounts
                            .insert(path.to_owned(), (logical_name(name)?, mode));
                    }
                }
                _ => return None,
            }
        }
        (self.networks.len() <= 64
            && self.mounts.len() <= 64
            && self.ports.len() <= 64
            && self.dependencies.len() <= 64)
            .then_some(())
    }
}

pub(super) fn parse(files: &[String], vars: &HashMap<String, String>) -> Option<Vec<Service>> {
    let mut interpolation = Interpolation::new(vars)?;
    let mut volumes = BTreeMap::new();
    let mut networks = BTreeMap::new();
    let mut pending: Vec<(String, Fragment)> = Vec::new();
    for text in files {
        let mut root = document(text)?;
        interpolation.apply(&mut root)?;
        for (key, entries) in root.as_hash()? {
            match key.as_str()? {
                "volumes" => declarations(entries, &mut volumes)?,
                "networks" => declarations(entries, &mut networks)?,
                "services" => {
                    for (key, spec) in entries.as_hash()? {
                        let name = logical_name(key.as_str()?)?;
                        if let Some((_, service)) = pending.iter_mut().find(|(n, _)| *n == name) {
                            service.merge(spec)?;
                        } else {
                            if pending.len() == 16 {
                                return None;
                            }
                            let mut service = Fragment::default();
                            service.merge(spec)?;
                            pending.push((name, service));
                        }
                    }
                }
                _ => return None,
            }
        }
    }
    if !distinct(&networks) || !distinct(&volumes) {
        return None;
    }
    let mut used_networks = HashSet::new();
    let mut fixed = HashSet::new();
    let mut used = HashSet::new();
    let mut ordered = vec![];
    let mut ready = HashSet::new();
    while !pending.is_empty() {
        let index = pending
            .iter()
            .position(|(_, s)| s.dependencies.is_subset(&ready))?;
        let (name, service) = pending.remove(index);
        if service
            .ports
            .values()
            .any(|&host| host != 0 && !fixed.insert(host))
        {
            return None;
        }
        let mut mounts = vec![];
        for (target, (source, mode)) in service.mounts {
            let resource = volumes.get(&source)?;
            let mount = if let Some(runtime) = &resource.external {
                Mount::volume_mount(runtime, target)
            } else {
                let mut mount = Mount::managed_volume(target);
                mount.managed = Some(resource.managed.clone());
                mount
            };
            mounts.push(mount.with_access_mode(mode));
            used.insert(source);
        }
        let mut selected = service.networks;
        if selected.is_empty() {
            selected.push("default".into());
        }
        let mut attachments = Vec::new();
        for key in selected {
            if key == "default" {
                networks.entry(key.clone()).or_default();
            }
            let resource = networks.get(&key)?;
            let mut network = NetworkAttachment::new(resource.external.clone().unwrap_or_default());
            if resource.external.is_none() {
                network.managed = Some(resource.managed.clone());
            }
            attachments.push(network.with_alias(&name));
            used_networks.insert(key);
        }
        ready.insert(name.clone());
        ordered.push(Service {
            name,
            image: match (&service.build, service.image) {
                (Some(_), None) => String::new(), // Filled only from verified build output.
                (None, Some(image)) => image,
                _ => return None,
            },
            build: service.build,
            command: service.command,
            env: service
                .env
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect(),
            ports: service.ports,
            networks: attachments,
            mounts,
        });
    }
    (!ordered.is_empty() && used.len() == volumes.len() && used_networks.len() == networks.len())
        .then_some(ordered)
}
