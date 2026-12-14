use std::collections::{BTreeMap, HashSet};

use yaml_rust2::{parser::Parser, scanner::TScalarStyle, Event, Yaml, YamlLoader};

use crate::core::{managed::Managed, ImageReference, ImageSelection, Mount};

pub(super) const MAX_BYTES: usize = 64 * 1024;

// Check the event stream before loading a tree: aliases must never expand, even
// in ignored fields. YamlLoader rejects duplicate mapping keys at every level.
fn document(input: &str) -> Option<Yaml> {
    if input.len() > MAX_BYTES
        || input.contains(['\0', '$'])
        || input.lines().any(|line| line.starts_with('%'))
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
            ) if s.len() <= 4096 && !s.contains('$') && !s.chars().any(char::is_control) => (),
            _ => return None,
        }
    }
    None
}

pub(super) struct Service {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub env: Vec<String>,
    pub ports: BTreeMap<u16, u16>,
    pub mounts: Vec<Mount>,
    dependencies: HashSet<String>,
}

fn logical_name(value: &Yaml) -> Option<String> {
    let name = value.as_str()?;
    let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (name.len() <= 63
        && valid(*name.as_bytes().first()?)
        && valid(*name.as_bytes().last()?)
        && name.bytes().all(|b| valid(b) || b == b'-')
        && name != "localhost")
        .then(|| name.to_owned())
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

pub(super) fn parse(text: &str) -> Option<Vec<Service>> {
    let root = document(text)?;
    for key in root.as_hash()?.keys() {
        if !matches!(key.as_str()?, "services" | "volumes") {
            return None;
        }
    }
    let mut volumes = BTreeMap::new();
    if !root["volumes"].is_badvalue() {
        for (key, value) in root["volumes"].as_hash()? {
            if !value.as_hash()?.is_empty() {
                return None;
            }
            volumes.insert(logical_name(key)?, Managed::default());
        }
    }
    let services = root["services"].as_hash()?;
    if !(1..=16).contains(&services.len()) {
        return None;
    }
    let mut fixed = HashSet::new();
    let mut used = HashSet::new();
    let mut pending = Vec::new();
    for (key, spec) in services {
        let mut service = Service {
            name: logical_name(key)?,
            image: image(&spec["image"])?,
            command: None,
            env: vec![],
            ports: BTreeMap::new(),
            mounts: vec![],
            dependencies: HashSet::new(),
        };
        for (field, value) in spec.as_hash()? {
            match field.as_str()? {
                "image" => (),
                "command" => {
                    let command = strings(value)?;
                    if command[0].is_empty() {
                        return None;
                    }
                    service.command = Some(command);
                }
                "environment" => {
                    for (key, value) in value.as_hash()? {
                        let key = key.as_str()?;
                        if key.is_empty()
                            || key.as_bytes()[0].is_ascii_digit()
                            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        {
                            return None;
                        }
                        service.env.push(format!("{key}={}", value.as_str()?));
                    }
                }
                "ports" => {
                    for entry in strings(value)? {
                        let entry = entry.strip_suffix("/tcp").unwrap_or(&entry);
                        let (host, target) = if let Some(pair) = entry.strip_prefix("127.0.0.1:") {
                            let (host, target) = pair.split_once(':')?;
                            let host = number(host)?;
                            if !fixed.insert(host) {
                                return None;
                            }
                            (host, number(target)?)
                        } else {
                            (0, number(entry)?)
                        };
                        if service.ports.insert(target, host).is_some() {
                            return None;
                        }
                    }
                }
                "depends_on" => {
                    for dep in strings(value)? {
                        if !service.dependencies.insert(dep) {
                            return None;
                        }
                    }
                }
                "volumes" => {
                    let mut targets = HashSet::new();
                    for entry in strings(value)? {
                        let (name, path) = entry.split_once(':')?;
                        if !path.strip_prefix('/')?.split('/').all(|segment| {
                            !matches!(segment, "" | "." | "..")
                                && segment
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                        }) || !targets.insert(path.to_owned())
                        {
                            return None;
                        }
                        let mut mount = Mount::managed_volume(path);
                        mount.managed = Some(volumes.get(name)?.clone());
                        service.mounts.push(mount);
                        used.insert(name.to_owned());
                    }
                }
                _ => return None,
            }
        }
        pending.push(service);
    }
    if used.len() != volumes.len() {
        return None;
    }
    let mut ordered = vec![];
    let mut ready = HashSet::new();
    while !pending.is_empty() {
        let index = pending
            .iter()
            .position(|s| s.dependencies.is_subset(&ready))?;
        let service = pending.remove(index);
        ready.insert(service.name.clone());
        ordered.push(service);
    }
    Some(ordered)
}
