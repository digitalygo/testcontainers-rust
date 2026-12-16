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
        serve(listener, end, replies.into_iter().map(|(r, b)| (r, 200, b)));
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
fn unresolved_project_expires_without_touching_dependencies() {
    use std::os::unix::fs::MetadataExt;
    let path = env::temp_dir().join(format!("tc-expiry-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let socket = Endpoint {
        uid: std::fs::metadata(&path).unwrap().uid(),
        pin: path.clone(),
        path,
    };
    listener.set_nonblocking(true).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let peer = thread::spawn(move || {
        let list = format!(
            "GET containers/json?all=true&filters=%7B%22label%22%3A%5B%22{LABEL}%3Dtc%22%5D%7D"
        );
        serve(
            listener,
            end,
            [
                ("POST containers/create".into(), 200, None),
                (list.clone(), 200, Some("[]".into())),
                (list, 503, Some("{}".into())),
            ],
        );
    });
    let mut ledger = Ledger {
        project: true,
        ..Ledger::default()
    };
    for kind in [Kind::Network, Kind::Volume] {
        ledger
            .objects
            .insert((kind, format!("tc-{}", "0".repeat(26)), None));
    }
    let body = format!(r#"{{"labels":{{"{LABEL}":"tc"}}}}"#);
    for _ in 0..2 {
        assert!(ledger
            .create(&socket, "tc", Kind::Container, body.as_bytes())
            .is_err());
    }
    ledger.sweep(&socket, "tc", end);
    ledger.sweep(&socket, "tc", end);
    std::fs::remove_file(&socket.path).unwrap();
    peer.join().unwrap();
    assert_eq!(ledger.objects.len(), 2);
    assert!(ledger.uncertain.contains(&(Kind::Container, String::new())));
    assert!(ledger.cleanup(&socket, "tc", Instant::now()).is_err());
}

pub(super) fn serve(
    listener: UnixListener,
    end: Instant,
    replies: impl IntoIterator<Item = (String, u16, Option<String>)>,
) {
    for (request, code, reply) in replies {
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
                "HTTP/1.1 {code} Reply\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    }
}

#[test]
fn reservations_survive_lost_replies_and_pin_network_ids() {
    use std::os::unix::fs::MetadataExt;
    let path = env::temp_dir().join(format!("tc-reserve-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let socket = Endpoint {
        uid: std::fs::metadata(&path).unwrap().uid(),
        pin: path.clone(),
        path,
    };
    let end = Instant::now() + Duration::from_secs(10);
    let name = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let id = "a".repeat(64);
    let net = format!(r#"{{"name":"{name}","id":"{id}","labels":{{"{LABEL}":"mine"}}}}"#);
    let vol = format!(r#"{{"Name":"{name}","Labels":{{"{LABEL}":"mine"}}}}"#);
    let vget = format!("GET volumes/{name}/json");
    let nget = format!("GET networks/{name}/json");
    let foreign = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let sibling = vol.replace(name, foreign);
    let interrupted = net.replace(name, foreign);
    let inspect = format!("GET networks/{foreign}/json");
    let script = [
        (
            "POST volumes/create".into(),
            500,
            Some(r#"{"cause":"volume already exists"}"#.to_owned()),
        ),
        (
            format!("GET volumes/{foreign}/json"),
            200,
            Some(sibling.replace("mine", "foreign")),
        ),
        ("POST networks/create".into(), 200, Some(net.clone())),
        (nget.clone(), 200, Some(net.clone())),
        (
            "POST networks/create".into(),
            200,
            Some(interrupted.clone()),
        ),
        (inspect.clone(), 0, None),
        ("POST volumes/create".into(), 0, None),
        (vget.clone(), 404, Some("{}".into())),
        (nget, 200, Some(net.replace(&id, &"b".repeat(64)))),
        (
            inspect,
            200,
            Some(interrupted.replace(&id, &"b".repeat(64))),
        ),
        (vget.clone(), 200, Some(vol.clone())),
        (vget, 200, Some(vol.clone())),
        (format!("DELETE volumes/{name}"), 204, Some(String::new())),
    ];
    let peer = thread::spawn(move || serve(listener, end, script));
    let mut ledger = Ledger::default();
    assert_eq!(
        ledger
            .create(&socket, "mine", Kind::Volume, sibling.as_bytes())
            .unwrap()
            .0,
        protocol::COLLISION
    );
    assert!(ledger.uncertain.is_empty() && ledger.objects.is_empty());
    ledger
        .create(&socket, "mine", Kind::Network, net.as_bytes())
        .unwrap();
    assert_eq!(
        ledger
            .create(&socket, "mine", Kind::Network, net.as_bytes())
            .unwrap()
            .0,
        protocol::COLLISION
    );
    // A verified POST followed by lost readback is pinned, but unresolved.
    for _ in 0..2 {
        assert!(ledger
            .create(&socket, "mine", Kind::Network, interrupted.as_bytes())
            .is_err());
    }
    assert!(ledger
        .create(&socket, "mine", Kind::Volume, vol.as_bytes())
        .is_err());
    ledger.sweep(&socket, "mine", end);
    assert_eq!(ledger.uncertain.len(), 1);
    ledger.sweep(&socket, "mine", end);
    std::fs::remove_file(socket.path).unwrap();
    peer.join().unwrap();
    assert!(ledger.uncertain.is_empty() && ledger.objects.is_empty());
}

#[test]
fn partial_inspects_preserve_reservation_and_pinned_identity() {
    use std::os::unix::fs::MetadataExt;
    let path = env::temp_dir().join(format!("tc-partial-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let socket = Endpoint {
        uid: std::fs::metadata(&path).unwrap().uid(),
        pin: path.clone(),
        path,
    };
    let end = Instant::now() + Duration::from_secs(10);
    let name = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let id = "a".repeat(64);
    let net = format!(r#"{{"name":"{name}","id":"{id}","labels":{{"{LABEL}":"mine"}}}}"#);
    let get = format!("GET networks/{name}/json");
    let script = [
        ("POST networks/create".into(), 0, None),
        (get.clone(), 200, Some(net.replace(&id, "short"))),
        (get.clone(), 200, Some(net.replace("\"mine\"", "false"))),
        (get.clone(), 200, Some(net.clone())),
        (
            get.clone(),
            200,
            Some(net.replace(&format!(r#""id":"{id}","#), "")),
        ),
        (get.clone(), 200, Some(net.replace("\"mine\"", "[]"))),
        (get, 200, Some(net.clone())),
        (format!("DELETE networks/{name}"), 204, Some(String::new())),
    ];
    let peer = thread::spawn(move || serve(listener, end, script));
    let mut ledger = Ledger::default();
    for _ in 0..2 {
        assert!(ledger
            .create(&socket, "mine", Kind::Network, net.as_bytes())
            .is_err());
    }
    let mut counts = Vec::new();
    for _ in 0..5 {
        ledger.sweep(&socket, "mine", end);
        counts.push((ledger.uncertain.len(), ledger.objects.len()));
    }
    std::fs::remove_file(socket.path).unwrap();
    assert_eq!(counts, [(1, 0), (1, 0), (0, 1), (0, 1), (0, 0)]);
    peer.join().unwrap();
}

#[test]
fn only_generated_names_can_be_reserved() {
    for name in [
        "caller-owned",
        "tc-80000000000000000000000000",
        "tc-01ARZ3NDEKTSV4RRFFQ69G5FAI",
        "tc-01ARZ3NDEKTSV4RRFFQ69G5FA",
    ] {
        assert!(!is_name(name), "accepted {name}");
    }
    assert!(is_name("tc-01ARZ3NDEKTSV4RRFFQ69G5FAV"));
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
    let name = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let network = format!(r#"{{"name":"{name}","id":"{id}","labels":{{"{LABEL}":"mine"}}}}"#);
    let inspected = json::parse(network.as_bytes()).unwrap();
    assert!(owned(Kind::Network, &inspected, name, "mine", Some(&id)));
    assert!(!owned(
        Kind::Network,
        &inspected,
        name,
        "mine",
        Some("other")
    ));
    assert!(!owned(Kind::Network, &inspected, "other", "mine", None));
}

#[test]
fn missing_or_null_external_labels_are_not_malformed_maps() {
    let name = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV";
    for (field, expected) in [
        (String::new(), Ownership::Foreign),
        (r#", "Labels":null"#.into(), Ownership::Foreign),
        (r#", "Labels":{}"#.into(), Ownership::Foreign),
        (r#", "Labels":false"#.into(), Ownership::Unknown),
        (r#", "Labels":[]"#.into(), Ownership::Unknown),
        (
            format!(r#", "Labels":{{"{LABEL}":null}}"#),
            Ownership::Unknown,
        ),
        (
            format!(r#", "Labels":{{"{LABEL}":"mine","bad":1}}"#),
            Ownership::Unknown,
        ),
    ] {
        let body = format!(r#"{{"Name":"{name}"{field}}}"#);
        let item = json::parse(body.as_bytes()).unwrap();
        assert_eq!(
            ownership(Kind::Volume, &item, name, "mine", None),
            expected,
            "{body}"
        );
    }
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
