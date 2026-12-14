//! Project-only builds. A missing reply is never permission to resubmit or forget.
use protocol::IMAGE_SESSION;

use super::*;

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;

const MARKER: &str = "org.testcontainers.rust.podman.build";

#[derive(Default)]
enum Removal {
    #[default]
    Pending,
    Uncertain,
    Reported,
}

#[derive(Default)]
pub(super) struct Intent {
    tag: String,
    marker: String,
    id: Option<String>,
    removal: Removal,
}

// ImageExists also maps lookup errors to 404. Accept only the explicit false
// branch, not a wrapped error or a generic router response.
fn absent(socket: &Endpoint, key: &str) -> bool {
    let Ok((404, bytes)) = request(socket, "GET", &format!("images/{key}/exists"), &[]) else {
        return false;
    };
    let expected = format!("failed to find image {key}");
    json::parse(&bytes)
        .is_some_and(|v| v.text("message") == Some(&expected) && v.text("cause") == Some(&expected))
}

// Libpod doesn't send Docker's aux.ID. Its bindings use the final ID stream.
fn output(bytes: &[u8]) -> Option<&str> {
    let mut last = None;
    for (n, line) in bytes
        .strip_suffix(b"\n")?
        .split(|b| *b == b'\n')
        .enumerate()
    {
        if n >= 4096 || line.len() > 65536 {
            return None;
        }
        let event = json::parse(line)?;
        if !matches!(&event, Value::Object(map) if map.len() == 1) {
            return None;
        }
        let stream = event.text("stream")?;
        let candidate = stream.strip_suffix("\\n").unwrap_or(stream);
        if is_id(candidate) {
            last = Some(candidate);
        }
    }
    last
}

impl Ledger {
    pub(super) fn build(
        &mut self,
        socket: &Endpoint,
        token: &str,
        body: &[u8],
    ) -> io::Result<http::Reply> {
        let invalid = io::ErrorKind::InvalidData;
        let sep = body.iter().position(|b| *b == b'\n').ok_or(invalid)?;
        let recipe = std::str::from_utf8(&body[..sep]).map_err(|_| invalid)?;
        if !self.project
            || self.builds.len() >= 16
            || recipe.len() > 99
            || recipe.split('/').any(|p| {
                matches!(p, "" | "." | "..")
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
            })
        {
            return Err(invalid.into());
        }
        let tag = format!("localhost/tc-{}:private", random_id()?);
        let marker = random_id()?;
        if self.builds.iter().any(|b| b.tag == tag) || !absent(socket, &tag) {
            return Err(invalid.into());
        }
        // Use the Docker manifest format to preserve HEALTHCHECK. Libpod
        // accepts a JSON array of recipe paths and a JSON map of labels.
        let route = format!(
            "build?t={tag}&dockerfile=%5B%22{recipe}%22%5D\
             &pullpolicy=missing&layers=false&rm=true&forcerm=true\
             &outputformat=application%2Fvnd.docker.distribution.manifest.v2%2Bjson\
             &labels=%7B%22{IMAGE_SESSION}%22%3A%22{token}%22%2C%22{MARKER}%22%3A%22{marker}%22%7D"
        );
        self.builds.push(Intent {
            tag,
            marker,
            ..Default::default()
        });
        let intent = self.builds.last_mut().ok_or(invalid)?;
        let (200, bytes) = request(socket, "POST", &route, &body[sep + 1..])? else {
            return Err(invalid.into());
        };
        let id = output(&bytes).ok_or(invalid)?;
        intent.id = Some(id.to_owned());
        if !intent.confirm(socket, token) {
            return Err(invalid.into());
        }
        Ok((200, id.as_bytes().to_vec()))
    }
}

impl Intent {
    fn identity<'a>(&self, bytes: &'a [u8], token: &str) -> Option<&'a str> {
        let image = json::parse(bytes)?;
        let id = image.text("Id").filter(|s| is_id(s))?;
        let labels = image.field("Labels");
        let Value::Array(tags) = image.field("RepoTags") else {
            return None;
        };
        (matches!(tags.as_slice(), [Value::String(tag)] if *tag == self.tag)
            && labels.text(IMAGE_SESSION) == Some(token)
            && labels.text(MARKER) == Some(&self.marker)
            && self.id.as_deref().is_none_or(|expected| id == expected))
        .then_some(id)
    }

    fn confirm(&mut self, socket: &Endpoint, token: &str) -> bool {
        let inspect = |key: &str| request(socket, "GET", &format!("images/{key}/json"), &[]);
        let Ok((200, bytes)) = inspect(&self.tag) else {
            return false;
        };
        let Some(id) = self.identity(&bytes, token) else {
            return false;
        };
        self.id = Some(id.to_owned());
        matches!(inspect(id), Ok((200, data)) if self.identity(&data, token).is_some())
    }

    fn reported(&self, bytes: &[u8]) -> bool {
        let Some(report) = json::parse(bytes) else {
            return false;
        };
        let Value::Array(deleted) = report.field("Deleted") else {
            return false;
        };
        let Value::Object(fields) = &report else {
            return false;
        };
        let errors = match report.field("Errors") {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            _ => true,
        };
        !errors && matches!(report.field("ExitCode"), Value::Zero)
            && matches!(deleted.as_slice(), [Value::String(id)] if Some(*id) == self.id.as_deref())
            && fields.get("Untagged").is_none_or(|v| matches!(v, Value::Array(tags) if matches!(tags.as_slice(), [Value::String(tag)] if *tag == self.tag)))
    }

    pub(super) fn removed(&mut self, socket: &Endpoint, token: &str, end: Instant) -> bool {
        if matches!(self.removal, Removal::Pending) {
            if !self.confirm(socket, token) || Instant::now() >= end {
                return false;
            }
            let Some(id) = &self.id else {
                return false;
            };
            // No retries after an unacknowledged mutation. Neither a missing
            // tag nor a later 404 can stand in for the batch report.
            self.removal = Removal::Uncertain;
            let route = format!("images/remove?images={id}&noprune=true&force=false");
            if let Ok((200, bytes)) = request(socket, "DELETE", &route, &[]) {
                if self.reported(&bytes) {
                    self.removal = Removal::Reported;
                }
            }
        }
        matches!(self.removal, Removal::Reported)
            && self.id.as_deref().is_some_and(|id| absent(socket, id))
            && absent(socket, &self.tag)
    }
}
