use super::*;

fn missing(key: &str) -> String {
    format!(
        r#"{{"cause":"failed to find image {key}","message":"failed to find image {key}","response":404}}"#
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_build_ownership_and_cancellation() {
    for mode in ["collision", "malformed", "success", "lost", "error"] {
        let (api, session) = Recorder::open(true).await;
        let session = Arc::new(session);
        let task = tokio::spawn({
            let session = session.clone();
            async move { session.build(b"nested/Web\narchive".to_vec()).await }
        });
        let (get, _, route) = api.next("GET");
        let tag = route
            .strip_prefix("images/localhost/tc-")
            .unwrap()
            .strip_suffix(":private/exists")
            .unwrap();
        assert_eq!(tag.len(), 64);
        assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()));
        let tag = format!("localhost/tc-{tag}:private");
        if matches!(mode, "collision" | "malformed") {
            respond(get, if mode == "collision" { 204 } else { 404 }, "{}");
            assert!(task.await.unwrap().is_err());
            session.begin_close().unwrap().await.unwrap().unwrap();
            continue;
        }
        respond(get, 404, &missing(&tag));
        let (post, archive, route) = api.next("POST");
        assert_eq!(archive, b"archive");
        let token = session.label();
        assert!(route.starts_with(&format!("build?t={tag}&dockerfile=%5B%22nested/Web%22%5D&pullpolicy=missing&layers=false&rm=true&forcerm=true&outputformat=application%2Fvnd.docker.distribution.manifest.v2%2Bjson&labels=%7B%22{IMAGE_SESSION}%22%3A%22{token}%22%2C")));
        let marker = route
            .split_once("%22org.testcontainers.rust.podman.build%22%3A%22")
            .unwrap()
            .1
            .strip_suffix("%22%7D")
            .unwrap();
        assert_eq!(marker.len(), 64);
        assert_ne!(token, marker);
        let id = "b".repeat(64);
        let image = format!(
            r#"{{"Id":"{id}","Labels":{{"{IMAGE_SESSION}":"{token}","org.testcontainers.rust.podman.build":"{marker}"}},"RepoTags":["{tag}"]}}"#
        );
        let inspect = |key: &str| api.expect("GET", &format!("images/{key}/json"));
        if mode == "lost" {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            drop(post);
        } else if mode == "error" {
            respond(post, 200, "{\"error\":\"private-data\"}\n");
            assert!(!task
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("private-data"));
        } else {
            respond(post, 200, &format!("{{\"stream\":\"{id}\\n\"}}\n"));
            respond(inspect(&tag), 200, &image);
            respond(inspect(&id), 200, &image);
            assert_eq!(task.await.unwrap().unwrap(), id);
            let container = "c".repeat(64);
            let spec = format!(r#"{{"labels":{{"{LABEL}":"{token}"}}}}"#);
            let create = tokio::spawn({
                let session = session.clone();
                async move { session.create(Kind::Container, spec.into_bytes()).await }
            });
            respond(
                api.expect("POST", "containers/create"),
                201,
                &format!(r#"{{"Id":"{container}"}}"#),
            );
            create.await.unwrap().unwrap();
        }
        let mut closing = session.begin_close().unwrap();
        if mode == "success" {
            let container = "c".repeat(64);
            let get = || api.expect("GET", &format!("containers/{container}/json"));
            respond(
                get(),
                200,
                &format!(r#"{{"Id":"{container}","Config":{{"Labels":{{"{LABEL}":"{token}"}}}}}}"#),
            );
            respond(
                api.expect(
                    "DELETE",
                    &format!("containers/{container}?force=true&timeout=1"),
                ),
                200,
                "[]",
            );
            respond(get(), 404, "{}");
        } else {
            respond(inspect(&tag), 404, "{}");
            respond(inspect(&tag), 503, "{}");
        }
        respond(inspect(&tag), 200, &image);
        respond(inspect(&id), 200, &image);
        let delete = api.expect(
            "DELETE",
            &format!("images/remove?images={id}&noprune=true&force=false"),
        );
        respond(
            delete,
            200,
            &format!(r#"{{"ExitCode":0,"Errors":null,"Deleted":["{id}"],"Untagged":["{tag}"]}}"#),
        );
        for key in [&id, &tag] {
            let get = api.expect("GET", &format!("images/{key}/exists"));
            assert!(matches!(
                closing.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            respond(get, 404, &missing(key));
        }
        closing.await.unwrap().unwrap();
    }
}
