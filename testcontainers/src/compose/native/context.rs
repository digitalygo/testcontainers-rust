//! Assemble a bounded snapshot from pinned descriptors, never a recursive host tar.
use std::{
    fs::File,
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
};

use rustix::fs::{openat2, Dir, Mode, OFlags, ResolveFlags, CWD};
use yaml_rust2::Yaml;

use super::document::Service;

const MAX_FILE: u64 = 4 << 20;
const MAX_FRAME: usize = 8 << 20;
const MAX_TOTAL: usize = 16 << 20;
const MAX_IGNORE: u64 = 16 << 10;
const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

pub(super) struct Build {
    context: String,
    recipe: String,
    pub frame: Vec<u8>,
}

fn simple(path: &str) -> bool {
    path.len() <= 99
        && path.split('/').count() <= 12
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        })
}

impl Build {
    pub fn parse(value: &Yaml) -> Option<Self> {
        let mut recipe = "Dockerfile";
        let context = if let Some(path) = value.as_str() {
            path
        } else {
            let mut context = None;
            for (key, value) in value.as_hash()? {
                match key.as_str()? {
                    "context" => context = Some(value.as_str()?),
                    "dockerfile" => recipe = value.as_str()?,
                    _ => return None,
                }
            }
            context?
        };
        let context = context.strip_prefix("./").unwrap_or(context);
        let recipe = recipe.strip_prefix("./").unwrap_or(recipe);
        if !(context == "." || simple(context))
            || !simple(recipe)
            || recipe == "-"
            || recipe.ends_with(".in")
        {
            return None;
        }
        Some(Self {
            context: context.into(),
            recipe: recipe.into(),
            frame: Vec::new(),
        })
    }

    fn prepare(&mut self, project: &File, remaining: &mut usize) -> io::Result<()> {
        let root = pin(project, &self.context, true)?;
        let ignored = exclusions(&root, &self.recipe)?;
        // Header, padded payload and two terminal blocks fit before reading each file.
        let mut budget = (*remaining)
            .min(MAX_FRAME)
            .checked_sub(1024 + self.recipe.len() + 1)
            .ok_or(INVALID)?;
        let mut entries = 512;
        let mut frame = self.recipe.as_bytes().to_vec();
        frame.push(b'\n');
        // Validate the entire manifest (including its aggregate size) before
        // reading any regular payload. Keep only the bounded descriptors.
        let mut manifest = Vec::new();
        let mut found = false;
        let mut dirs = vec![(String::new(), root)];
        while let Some((prefix, dir)) = dirs.pop() {
            let listing = rustix::fs::openat(
                &dir,
                ".",
                OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            for entry in Dir::new(listing)? {
                let entry = entry?;
                let name = entry.file_name().to_str().map_err(|_| INVALID)?;
                if matches!(name, "." | "..") {
                    continue;
                }
                let path = format!("{prefix}{name}");
                if entries == 0
                    || !simple(&path)
                    || (!matches!(name, ".dockerignore" | ".containerignore")
                        && (name.ends_with(".dockerignore") || name.ends_with(".containerignore")))
                {
                    return Err(INVALID.into());
                }
                entries -= 1;
                if ignored.contains(&path) {
                    continue;
                }
                let file = pin(&dir, name, false)?;
                let stat = file.metadata()?;
                let mut header = tar::Header::new_ustar();
                let data = if stat.is_dir() {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_mode(0o755);
                    dirs.push((format!("{path}/"), file));
                    budget = budget.checked_sub(512).ok_or(INVALID)?;
                    None
                } else {
                    let size = regular_size(&file, MAX_FILE)?;
                    budget = budget
                        .checked_sub(512 + size.next_multiple_of(512))
                        .ok_or(INVALID)?;
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_mode(stat.mode() & 0o777);
                    found |= path == self.recipe;
                    Some((file, size))
                };
                manifest.push((path, header, data));
            }
        }
        if !found {
            return Err(INVALID.into());
        }
        let mut archive = tar::Builder::new(frame);
        for (path, mut header, data) in manifest {
            let data = match data {
                Some((file, size)) => read(&file, size)?,
                None => Vec::new(),
            };
            header.set_size(data.len() as u64);
            archive.append_data(&mut header, path, &data[..])?;
        }
        self.frame = archive.into_inner()?;
        *remaining -= self.frame.len();
        Ok(())
    }
}

// O_PATH never activates a device or opens a FIFO for reading. Reopen only an
// already checked regular inode via procfs. No mount, link or parent traversal.
fn pin(dir: &File, path: &str, directory: bool) -> io::Result<File> {
    let mut flags = OFlags::PATH | OFlags::CLOEXEC;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    Ok(openat2(
        dir,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn regular_size(file: &File, max: u64) -> io::Result<usize> {
    let m = file.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.len() > max {
        return Err(INVALID.into());
    }
    Ok(m.len() as usize)
}

fn read(file: &File, size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; size];
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?.read_exact(&mut bytes)?;
    if regular_size(file, size as u64)? != size {
        return Err(INVALID.into());
    }
    Ok(bytes)
}

fn exclusions(root: &File, recipe: &str) -> io::Result<Vec<String>> {
    let mut rules = Vec::new();
    let mut selected = None;
    for name in [".dockerignore", ".containerignore"] {
        match pin(root, name, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(file) if selected.is_none() && name != recipe => selected = Some(file),
            _ => return Err(INVALID.into()),
        }
    }
    if let Some(file) = selected {
        let bytes = read(&file, regular_size(&file, MAX_IGNORE)?)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| INVALID)?;
        if text.lines().any(|line| line.chars().any(char::is_control)) {
            return Err(INVALID.into());
        }
        for rule in text.lines() {
            if rule.is_empty() || rule.starts_with('#') {
                continue;
            }
            if !simple(rule) || matches!(rule, ".dockerignore" | ".containerignore") {
                return Err(INVALID.into());
            }
            rules.push(rule.to_owned());
        }
    }
    Ok(rules)
}

pub(super) fn prepare(first: File, mut plan: Vec<Service>) -> io::Result<Vec<Service>> {
    let path = std::fs::canonicalize(format!("/proc/self/fd/{}", first.as_raw_fd()))?;
    let project: File = openat2(
        CWD,
        path.parent().ok_or(INVALID)?,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into();
    let original = first.metadata()?;
    let current = pin(
        &project,
        path.file_name().ok_or(INVALID)?.to_str().ok_or(INVALID)?,
        false,
    )?
    .metadata()?;
    if original.nlink() != 1 || original.dev() != current.dev() || original.ino() != current.ino() {
        return Err(INVALID.into());
    }
    let mut remaining = MAX_TOTAL;
    for build in plan.iter_mut().filter_map(|s| s.build.as_mut()) {
        build.prepare(&project, &mut remaining)?;
    }
    Ok(plan)
}
