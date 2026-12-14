//! A session is the sole owner of one close-on-exec socket. Dropping a Tokio
//! future cannot interrupt framing or transfer responsibility back to the caller.
mod protocol;

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    process::{Command, Stdio},
    thread,
    time::Duration,
};

#[cfg(feature = "docker-compose")]
pub(super) use protocol::IMAGE_SESSION;
pub(crate) use protocol::{Endpoint, Kind, COLLISION, LABEL};
use tokio::sync::{mpsc, oneshot};

type Reply = io::Result<(u16, Vec<u8>)>;
struct Create(u16, Vec<u8>, oneshot::Sender<Reply>);

struct Queue {
    commands: mpsc::Sender<Create>,
    #[cfg(feature = "docker-compose")]
    completion: oneshot::Receiver<io::Result<()>>,
}

pub(crate) struct Session {
    token: String,
    queue: std::sync::Mutex<Option<Queue>>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

// Keep the opened inode pinned through exec. Never execute by a writable
// directory entry, even in a caller-supplied temporary directory.
fn executable() -> io::Result<File> {
    let mut nonce = [0; 24];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let name = nonce.map(|b| format!("{b:02x}")).concat();
    let path = std::env::temp_dir().join(format!("tc-podman-{name}"));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o700)
        .open(&path)?;
    fs::remove_file(path)?;
    file.write_all(include_bytes!(concat!(env!("OUT_DIR"), "/podman-cleanup")))?;
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn disconnected(_: impl fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "Podman cleanup helper disconnected",
    )
}

impl Session {
    pub(crate) async fn spawn(socket: &Endpoint, pin: &File) -> io::Result<Self> {
        Self::launch_session(socket, pin, false).await
    }

    pub(super) async fn launch_session(
        socket: &Endpoint,
        pin: &File,
        project: bool,
    ) -> io::Result<Self> {
        socket.verify()?;
        let socket = socket.clone();
        let pin = pin.try_clone()?;
        let (commands, mut queue) = mpsc::channel::<Create>(1);
        #[cfg(feature = "docker-compose")]
        let (finished, completion) = oneshot::channel();
        let (ready, handshake) = oneshot::channel();
        // This thread owns the only parent endpoint and reaps exactly its child,
        // independent of the lifetime of the Tokio runtime that created it.
        thread::Builder::new()
            .name("podman-cleanup".into())
            .spawn(move || {
                let (mut child, control) = match launch(&socket, pin, project) {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let token = protocol::receive(&control).and_then(|(code, bytes)| {
                    if code != 100 || bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit)
                    {
                        return Err(io::Error::other("invalid Podman cleanup handshake"));
                    }
                    String::from_utf8(bytes).map_err(io::Error::other)
                });
                if ready.send(token).is_ok() {
                    while let Some(Create(kind, body, result)) = queue.blocking_recv() {
                        let reply = protocol::send(&control, kind, &body)
                            .and_then(|()| protocol::receive(&control));
                        let disconnected = reply.is_err();
                        let _ = result.send(reply);
                        if disconnected {
                            break;
                        }
                    }
                }
                drop(control);
                let _status = child.wait();
                #[cfg(feature = "docker-compose")]
                let _ = finished.send(_status.and_then(|status| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other("Podman project cleanup incomplete"))
                    }
                }));
            })?;
        let token = handshake.await.map_err(disconnected)??;
        Ok(Self {
            token,
            queue: std::sync::Mutex::new(Some(Queue {
                commands,
                #[cfg(feature = "docker-compose")]
                completion,
            })),
        })
    }

    #[cfg(feature = "docker-compose")]
    pub(super) fn begin_close(&self) -> io::Result<oneshot::Receiver<io::Result<()>>> {
        // Synchronous so Drop can close even if an ExecResult retains the client.
        let queue = self
            .queue
            .lock()
            .map_err(disconnected)?
            .take()
            .ok_or_else(|| disconnected("closed"))?;
        Ok(queue.completion)
    }

    pub(crate) fn label(&self) -> &str {
        &self.token
    }

    pub(crate) async fn create(&self, kind: Kind, body: Vec<u8>) -> Reply {
        self.submit(kind as u16, body).await
    }

    #[cfg(feature = "docker-compose")]
    pub(super) async fn build(&self, frame: Vec<u8>) -> io::Result<String> {
        let (status, id) = self.submit(protocol::BUILD, frame).await?;
        if status != 200 || id.len() != 64 || !id.iter().all(u8::is_ascii_hexdigit) {
            return Err(io::Error::other("unverified private image"));
        }
        String::from_utf8(id).map_err(io::Error::other)
    }

    async fn submit(&self, kind: u16, body: Vec<u8>) -> Reply {
        if body.len() > protocol::MAX {
            return Err(io::Error::other("Podman create request too large"));
        }
        let (result, response) = oneshot::channel();
        // Reserve capacity without the lock, then serialize acceptance with close.
        // Never hold a sender while awaiting a reply or the helper cannot see EOF.
        {
            let commands = self
                .queue
                .lock()
                .map_err(disconnected)?
                .as_ref()
                .ok_or_else(|| disconnected("closed"))?
                .commands
                .clone();
            let permit = commands.reserve().await.map_err(disconnected)?;
            let queue = self.queue.lock().map_err(disconnected)?;
            if queue.is_none() {
                return Err(disconnected("closed"));
            }
            permit.send(Create(kind, body, result));
        }
        let (code, body) = response.await.map_err(disconnected)??;
        if code == 0 {
            return Err(io::Error::other(format!(
                "Podman managed create failed: {}",
                String::from_utf8_lossy(&body)
            )));
        }
        Ok((code, body))
    }
}

// A concurrent fork can hold the image's writable FD until exec. ETXTBSY
// means no helper started; never retry a successful spawn or its handshake.
fn spawn_with_retry<T>(mut spawn: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..5 {
        match spawn() {
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::TXTBSY.raw_os_error()) => {
                thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
    spawn()
}

fn launch(
    socket: &Endpoint,
    pin: File,
    project: bool,
) -> io::Result<(std::process::Child, UnixStream)> {
    let image = executable()?;
    let (parent, child) = UnixStream::pair()?;
    parent.set_read_timeout(Some(Duration::from_secs(75)))?;
    parent.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut command = Command::new(format!("/proc/self/fd/{}", image.as_raw_fd()));
    command
        .arg(&socket.path)
        .arg(socket.uid.to_string())
        .env_clear()
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(child.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(child)))
        // FD 2 is intentionally not writable. Transfer only the O_PATH pin
        // for the peer authenticated by /info, not a connected service FD.
        .stderr(Stdio::from(pin));
    if project {
        command.arg("project");
    }
    let child = spawn_with_retry(|| command.spawn())?;
    Ok((child, parent))
}

#[cfg(test)]
mod tests;
