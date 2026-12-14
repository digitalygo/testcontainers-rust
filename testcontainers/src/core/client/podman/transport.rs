//! One HTTP/1 connection per request. No proxy, redirects, TLS fallback or Docker negotiation.
use std::{fs::File, io, os::fd::AsRawFd, path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::TryStreamExt;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::{io::AsyncRead, net::UnixStream, time::timeout};
use tokio_util::io::StreamReader;

use super::super::podman_cleanup::Endpoint;

const PREFIX: &str = "/v5.4.2/libpod";
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_JSON: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(in crate::core::client) struct Transport {
    pub(in crate::core::client) socket: Endpoint,
    pub(in crate::core::client) pin: Arc<File>,
}

pub(super) fn query(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

pub(super) fn failure(status: u16, body: &[u8], operation: &str) -> io::Error {
    let error = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let message = error["message"]
        .as_str()
        .unwrap_or("unexpected Libpod response");
    // A build error may quote the entire request URL, including build args.
    let message = if operation == "/build" {
        "image build failed"
    } else {
        message
    };
    let kind = if status == 404 {
        io::ErrorKind::UnexpectedEof
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, format!("{operation}: HTTP {status}: {message}"))
}

pub(super) fn reader(body: Incoming) -> impl AsyncRead + Unpin {
    StreamReader::new(body.into_data_stream().map_err(io::Error::other))
}

pub(super) async fn collect(body: Incoming) -> io::Result<Bytes> {
    let body = timeout(TIMEOUT, Limited::new(body, MAX_JSON).collect()).await?;
    Ok(body.map_err(io::Error::other)?.to_bytes())
}

impl Transport {
    pub(in crate::core::client) fn new(path: PathBuf) -> io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};
        let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let fd = open(&path, flags, Mode::empty()).map_err(|e| {
            io::Error::new(
                io::Error::from(e).kind(),
                format!("opening Podman socket {}: {e}", path.display()),
            )
        })?;
        let socket = Endpoint {
            path,
            pin: format!("/proc/self/fd/{}", fd.as_raw_fd()).into(),
            uid: rustix::process::geteuid().as_raw(),
        };
        socket.verify()?;
        Ok(Self {
            socket,
            pin: Arc::new(fd.into()),
        })
    }

    pub(super) async fn request(
        &self,
        method: Method,
        route: &str,
        body: Bytes,
    ) -> io::Result<Response<Incoming>> {
        let operation = route.split('?').next().unwrap_or(route);
        let upgrade = operation.starts_with("/exec/") && operation.ends_with("/start");
        let tar = operation == "/build" || operation.ends_with("/archive");
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{route}"))
            .header("Host", "localhost")
            .header(
                "Content-Type",
                if tar {
                    "application/x-tar"
                } else {
                    "application/json"
                },
            );
        if upgrade {
            builder = builder
                .header("Connection", "Upgrade")
                .header("Upgrade", "tcp");
        }
        let request = builder.body(Full::new(body)).map_err(io::Error::other)?;
        self.socket.verify()?;
        let socket = timeout(
            Duration::from_secs(5),
            UnixStream::connect(&self.socket.pin),
        )
        .await?
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "connecting to Unix socket {}: {e}",
                    self.socket.path.display()
                ),
            )
        })?;
        self.socket.verify()?;
        if socket.peer_cred()?.uid() != self.socket.uid {
            return Err(io::Error::other("unexpected Podman service UID"));
        }
        let (mut sender, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(io::Error::other)?;
        // Dropping the sender and response body closes the single-use connection.
        tokio::spawn(connection.with_upgrades());
        let limit = if operation == "/images/pull" || operation == "/build" {
            Duration::from_secs(600)
        } else {
            TIMEOUT
        };
        timeout(limit, sender.send_request(request))
            .await?
            .map_err(|e| io::Error::other(format!("{operation}: {e}")))
    }

    pub(super) async fn success(
        &self,
        method: Method,
        route: &str,
        body: Bytes,
    ) -> io::Result<Incoming> {
        let response = self.request(method, route, body).await?;
        let status = response.status();
        if !status.is_success() {
            let bytes = collect(response.into_body()).await?;
            return Err(failure(
                status.as_u16(),
                &bytes,
                route.split('?').next().unwrap_or(route),
            ));
        }
        Ok(response.into_body())
    }

    pub(super) async fn exists(&self, route: &str) -> io::Result<bool> {
        let response = self.request(Method::GET, route, Bytes::new()).await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(io::Error::other(format!(
                "{route}: unexpected HTTP {status}"
            ))),
        }
    }

    pub(super) async fn send(
        &self,
        method: Method,
        route: &str,
        body: impl Into<Bytes>,
    ) -> io::Result<Bytes> {
        collect(self.success(method, route, body.into()).await?).await
    }

    pub(super) async fn get(&self, route: &str) -> io::Result<Value> {
        let bytes = self.send(Method::GET, route, Bytes::new()).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::other(format!("invalid Libpod response: {e}")))
    }
}
