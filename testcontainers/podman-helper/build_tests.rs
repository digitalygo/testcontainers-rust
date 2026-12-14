use std::os::unix::{fs::MetadataExt, net::UnixListener};

use super::*;

#[test]
fn bounded_native_stream_only() {
    let id = "a".repeat(64);
    let event = format!("{{\"stream\":\"{id}\\n\"}}\n");
    assert_eq!(output(event.as_bytes()), Some(id.as_str()));
    for suffix in [
        "\n",
        "{}\n",
        "{\"error\":\"secret\"}\n",
        "{\"errorDetail\":{}}\n",
        "{\"stream\":\"test\",\"error\":null}\n",
        "{\"stream\":1}\n",
        "{\"stream\":\"x\"}",
    ] {
        assert_eq!(output(format!("{event}{suffix}").as_bytes()), None);
    }
    assert_eq!(output(b"{\"stream\":\"abc123\"}\n"), None);
    assert_eq!(output(event.repeat(4097).as_bytes()), None);
    assert_eq!(
        output(format!("{event}{{\"stream\":\"{}\"}}\n", "x".repeat(65536)).as_bytes()),
        None
    );
}

#[test]
fn exact_authority_and_batch_receipt() {
    let id = "a".repeat(64);
    let record = Intent {
        tag: "private".into(),
        marker: "marker".into(),
        id: Some(id.clone()),
        ..Default::default()
    };
    let image = format!(
        r#"{{"Id":"{id}","Labels":{{"{IMAGE_SESSION}":"token","{MARKER}":"marker"}},"RepoTags":["private"]}}"#
    );
    assert!(record.identity(image.as_bytes(), "token").is_some());
    for invalid in [
        image.replace(&id, &"b".repeat(64)),
        image.replace("token", "other"),
        image.replace("marker", "x"),
        image.replace("private", "other"),
        image.replace("private", "private\",\"extra"),
        image.replace("RepoTags", "Missing"),
    ] {
        assert!(record.identity(invalid.as_bytes(), "token").is_none());
    }
    let report =
        format!(r#"{{"ExitCode":0,"Errors":[],"Deleted":["{id}"],"Untagged":["private"]}}"#);
    assert!(record.reported(report.as_bytes()));
    for invalid in [
        report.replace(":0", ":1"),
        report.replace("[]", "[\"busy\"]"),
        report.replace("Errors", "Missing"),
        report.replace("Deleted", "Missing"),
        report.replace("private", "extra"),
        report.replace(&id, &"b".repeat(64)),
        report.replace(&id, &format!("{id}\",\"extra")),
    ] {
        assert!(!record.reported(invalid.as_bytes()));
    }
}

#[test]
fn incomplete_build_never_means_absent() {
    let path = env::temp_dir().join(format!("tc-build-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let socket = Endpoint {
        uid: std::fs::metadata(&path).unwrap().uid(),
        pin: path.clone(),
        path,
    };
    let end = Instant::now() + Duration::from_secs(5);
    let mut ledger = Ledger {
        project: true,
        ..Default::default()
    };
    for frame in ["../escape\n", "file?\n", "partial"] {
        assert!(ledger.build(&socket, "token", frame.as_bytes()).is_err());
    }
    assert!(ledger.builds.is_empty());
    ledger.builds.push(Intent {
        tag: "private".into(),
        marker: "marker".into(),
        ..Default::default()
    });
    let peer = thread::spawn(move || {
        let id = "d".repeat(64);
        let image = format!(
            r#"{{"Id":"{id}","RepoTags":["private"],"Labels":{{"{IMAGE_SESSION}":"token","{MARKER}":"marker"}}}}"#
        );
        let route = "GET images/private/json".to_owned();
        crate::tests::serve(
            listener,
            end,
            [
                (route.clone(), 404, Some("{}".into())),
                (route.clone(), 200, Some(String::new())),
                (route.clone(), 200, Some(image.replace("marker", "foreign"))),
                (
                    route.clone(),
                    200,
                    Some(image.replace("private", "private\",\"extra")),
                ),
                (route, 200, Some(image.clone())),
                (format!("GET images/{id}/json"), 200, Some(image)),
                (
                    format!("DELETE images/remove?images={id}&noprune=true&force=false"),
                    200,
                    Some(r#"{"ExitCode":2,"Errors":["busy"]}"#.into()),
                ),
            ],
        );
    });
    for _ in 0..5 {
        ledger.sweep(&socket, "token", end);
        assert_eq!(ledger.builds.len(), 1);
    }
    peer.join().unwrap();
    assert!(matches!(ledger.builds[0].removal, Removal::Uncertain));
    assert!(ledger.cleanup(&socket, "token", Instant::now()).is_err());
    std::fs::remove_file(socket.path).unwrap();
}
