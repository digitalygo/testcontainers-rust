use std::{
    io::{BufRead, BufReader},
    os::unix::net::UnixListener,
    sync::Arc,
    time::Instant,
};

use super::*;

#[test]
fn spawn_retries_only_text_busy_and_stops_after_six_attempts() {
    use rustix::io::Errno;

    for busy in 0..=6 {
        for terminal in [Ok(()), Err(Errno::ACCESS)] {
            let mut attempts = 0;
            let result = spawn_with_retry(|| {
                attempts += 1;
                if attempts <= busy {
                    Err(Errno::TXTBSY.into())
                } else {
                    terminal.map_err(io::Error::from)
                }
            });
            assert_eq!(attempts, (busy + 1).min(6));
            let expected = if busy == 6 {
                Err(Errno::TXTBSY)
            } else {
                terminal
            };
            assert_eq!(
                result.map_err(|e| e.raw_os_error().unwrap()),
                expected.map_err(Errno::raw_os_error)
            );
        }
    }
}

struct Recorder(UnixListener, std::path::PathBuf);

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.1);
    }
}

impl Recorder {
    async fn connect() -> (Self, Session) {
        Self::open(false).await
    }

    async fn open(project: bool) -> (Self, Session) {
        let mut nonce = [0; 8];
        File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut nonce)
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("tc-test-{:x}.sock", u64::from_ne_bytes(nonce)));
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let api = super::super::podman::transport::Transport::new(path.clone()).unwrap();
        let session = Session::launch_session(&api.socket, &api.pin, project)
            .await
            .unwrap();
        (Self(listener, path), session)
    }

    fn expect(&self, method: &str, path: &str) -> UnixStream {
        self.request(method, path).0
    }

    fn request(&self, method: &str, path: &str) -> (UnixStream, Vec<u8>) {
        let (stream, bytes, route) = self.next(method);
        assert_eq!(route, path);
        (stream, bytes)
    }

    fn next(&self, method: &str) -> (UnixStream, Vec<u8>, String) {
        let until = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match self.0.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("expected {method}: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = line
            .strip_prefix(&format!("{method} /v5.4.2/libpod/"))
            .unwrap()
            .strip_suffix(" HTTP/1.1\r\n")
            .unwrap()
            .to_owned();
        let mut tar = false;
        let mut len = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            tar |= line == "Content-Type: application/x-tar\r\n";
            if let Some(size) = line.strip_prefix("Content-Length: ") {
                len = size.trim().parse().unwrap();
            }
        }
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(tar, path.starts_with("build?"));
        (stream, bytes, path)
    }
}

fn respond(mut stream: UnixStream, code: u16, body: &str) {
    write!(
        stream,
        "HTTP/1.1 {code} Reply\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

mod allocations;
#[cfg(feature = "docker-compose")]
mod builds;

#[cfg(feature = "docker-compose")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_close_requires_readback_and_rejects_lost_ownership() {
    for foreign in [false, true] {
        let (api, session) = Recorder::open(true).await;
        let token = session.label().to_owned();
        let spec = format!(r#"{{"labels":{{"{LABEL}":"{token}"}}}}"#);
        let session = Arc::new(session);
        let pending = tokio::spawn({
            let session = session.clone();
            async move { session.create(Kind::Container, spec.into_bytes()).await }
        });
        let post = api.expect("POST", "containers/create");
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let mut closing = session.begin_close().unwrap();
        assert!(session.begin_close().is_err());
        assert!(session.create(Kind::Container, vec![]).await.is_err());
        let id = "a".repeat(64);
        respond(post, 201, &format!(r#"{{"Id":"{id}"}}"#));
        let inspect = || api.expect("GET", &format!("containers/{id}/json"));
        let owner = if foreign { "other" } else { &token };
        respond(
            inspect(),
            200,
            &format!(r#"{{"Id":"{id}","Config":{{"Labels":{{"{LABEL}":"{owner}"}}}}}}"#),
        );
        if !foreign {
            respond(
                api.expect("DELETE", &format!("containers/{id}?force=true&timeout=1")),
                200,
                "[]",
            );
            respond(inspect(), 500, "{}");
            let confirm = inspect();
            assert!(matches!(
                closing.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            respond(confirm, 404, "{}");
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), closing)
                .await
                .unwrap()
                .unwrap()
                .is_err(),
            foreign
        );
        assert!(session.create(Kind::Container, vec![]).await.is_err());
    }
}

#[tokio::test]
async fn replaced_socket_never_receives_managed_create() {
    let (api, session) = Recorder::connect().await;
    fs::remove_file(&api.1).unwrap();
    let replacement = UnixListener::bind(&api.1).unwrap();
    replacement.set_nonblocking(true).unwrap();
    let body = format!(r#"{{"labels":{{"{LABEL}":"{}"}}}}"#, session.label());
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        session.create(Kind::Container, body.into_bytes()),
    )
    .await;
    assert_eq!(
        replacement.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(result.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_create_is_registered_before_eof() {
    let (api, session) = Recorder::connect().await;
    assert!(session
        .create(Kind::Container, b"{}".to_vec())
        .await
        .is_err());
    let token = session.label().to_owned();
    let spec = format!(r#"{{"labels":{{"{LABEL}":"{token}"}}}}"#);
    let session = Arc::new(session);
    let pending =
        tokio::spawn(async move { session.create(Kind::Container, spec.into_bytes()).await });
    let create = api.expect("POST", "containers/create");
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    let id = "a".repeat(64);
    respond(create, 201, &format!(r#"{{"Id":"{id}"}}"#));
    let inspect = format!(r#"{{"Id":"{id}","Config":{{"Labels":{{"{LABEL}":"{token}"}}}}}}"#);
    for code in [500, 200] {
        respond(
            api.expect("GET", &format!("containers/{id}/json")),
            200,
            &inspect,
        );
        respond(
            api.expect("DELETE", &format!("containers/{id}?force=true&timeout=1")),
            code,
            "[]",
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_is_checked_before_non_forcing_delete() {
    let (api, session) = Recorder::connect().await;
    let token = session.label().to_owned();
    let id = "b".repeat(64);
    let network = format!(
        r#"{{"name":"tc-01ARZ3NDEKTSV4RRFFQ69G5FAV","id":"{id}","labels":{{"{LABEL}":"{token}"}}}}"#
    );
    let volume =
        format!(r#"{{"Name":"tc-01ARZ3NDEKTSV4RRFFQ69G5FAW","Labels":{{"{LABEL}":"{token}"}}}}"#);
    let n = network.clone();
    let v = volume.clone();
    let client = tokio::spawn(async move {
        assert_eq!(
            session
                .create(Kind::Volume, v.into_bytes())
                .await
                .unwrap()
                .0,
            201
        );
        assert_eq!(
            session
                .create(Kind::Network, n.into_bytes())
                .await
                .unwrap()
                .0,
            200
        );
    });
    respond(api.expect("POST", "volumes/create"), 201, &volume);
    respond(
        api.expect("GET", "volumes/tc-01ARZ3NDEKTSV4RRFFQ69G5FAW/json"),
        200,
        &volume,
    );
    respond(api.expect("POST", "networks/create"), 200, &network);
    respond(
        api.expect("GET", "networks/tc-01ARZ3NDEKTSV4RRFFQ69G5FAV/json"),
        200,
        &network,
    );
    client.await.unwrap();
    respond(
        api.expect("GET", "networks/tc-01ARZ3NDEKTSV4RRFFQ69G5FAV/json"),
        200,
        &network.replace(&token, "foreign"),
    );
    for code in [409, 204] {
        respond(
            api.expect("GET", "volumes/tc-01ARZ3NDEKTSV4RRFFQ69G5FAW/json"),
            200,
            &volume,
        );
        respond(
            api.expect("DELETE", "volumes/tc-01ARZ3NDEKTSV4RRFFQ69G5FAW"),
            code,
            "",
        );
    }
}
