use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
};

use super::*;

#[test]
fn lost_create_discovers_late_candidates_but_inspects_each_exact_id() {
    let socket = env::temp_dir().join(format!("tc-ledger-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&socket).unwrap();
    use std::os::unix::fs::MetadataExt;
    let socket = Endpoint {
        uid: std::fs::metadata(&socket).unwrap().uid(),
        pin: socket.clone(),
        path: socket,
    };
    listener.set_nonblocking(true).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let peer = thread::spawn(move || {
        let foreign = "a".repeat(64);
        let mine = "b".repeat(64);
        let list = format!(
            "GET containers/json?all=true&filters=%7B%22label%22%3A%5B%22{LABEL}%3Dtc%22%5D%7D"
        );
        let replies = [
            ("POST containers/create".to_owned(), None),
            (list.clone(), Some("[]".to_owned())),
            (
                list,
                Some(format!(r#"[{{"Id":"{foreign}"}},{{"Id":"{mine}"}}]"#)),
            ),
            (
                format!("GET containers/{foreign}/json"),
                Some(format!(
                    r#"{{"Id":"{foreign}","Config":{{"Labels":{{"{LABEL}":"other"}}}}}}"#
                )),
            ),
            (
                format!("GET containers/{mine}/json"),
                Some(format!(
                    r#"{{"Id":"{mine}","Config":{{"Labels":{{"{LABEL}":"tc"}}}}}}"#
                )),
            ),
            (
                format!("DELETE containers/{mine}?force=true&timeout=1"),
                Some("[]".to_owned()),
            ),
        ];
        for (request, reply) in replies {
            let mut socket = loop {
                if let Ok((socket, _)) = listener.accept() {
                    break socket;
                }
                assert!(Instant::now() < end, "missing {request}");
                thread::sleep(Duration::from_millis(5));
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                line,
                format!(
                    "{} HTTP/1.1\r\n",
                    request.replacen(' ', " /v5.4.2/libpod/", 1)
                )
            );
            let mut size = 0;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.strip_prefix("Content-Length: ") {
                    size = n.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; size]).unwrap();
            if let Some(body) = reply {
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        }
    });
    let mut ledger = Ledger::default();
    let body = format!(r#"{{"labels":{{"{LABEL}":"tc"}}}}"#);
    assert!(ledger
        .create(&socket, "tc", Kind::Container, body.as_bytes())
        .is_err());
    ledger.sweep(&socket, "tc", end);
    ledger.sweep(&socket, "tc", end);
    std::fs::remove_file(socket.path).unwrap();
    peer.join().unwrap();
    assert!(ledger.objects.is_empty());
}

#[test]
fn inspect_is_the_authority() {
    let id = "a".repeat(64);
    let record = format!(
        r#"{{"Id":"{id}","Config":{{"Labels":{{"{LABEL}":"mine"}}}},"Other":[1,null,"\"}}",false]}}"#
    );
    let inspected = json::parse(record.as_bytes()).unwrap();
    assert!(owned(Kind::Container, &inspected, &id, "mine", None));
    assert!(!owned(Kind::Container, &inspected, &id, "other", None));
    assert!(!owned(Kind::Container, &inspected, "a", "mine", None));
    assert!(!owned(Kind::Volume, &inspected, &id, "mine", None));
    let network = format!(r#"{{"name":"net","id":"{id}","labels":{{"{LABEL}":"mine"}}}}"#);
    let inspected = json::parse(network.as_bytes()).unwrap();
    assert!(owned(Kind::Network, &inspected, "net", "mine", Some(&id)));
    assert!(!owned(
        Kind::Network,
        &inspected,
        "net",
        "mine",
        Some("other")
    ));
    assert!(!owned(Kind::Network, &inspected, "other", "mine", None));
}

#[test]
fn reject_truncated_ambiguous_or_malformed_json() {
    for input in [
        r#"{"Id":"abc""#,
        r#"{"Id":"a","Id":"b"}"#,
        "[1,]",
        "[] null",
        "{bad}",
        r#""\x""#,
        "01",
        "1.",
        "--3",
    ] {
        assert!(json::parse(input.as_bytes()).is_none(), "{input}");
    }
}
