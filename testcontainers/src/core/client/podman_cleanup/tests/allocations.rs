use serde_json::{json, Value};

use super::*;

struct Post {
    stream: UnixStream,
    item: Value,
    name: String,
    route: String,
    success: u16,
    conflict: u16,
    cause: &'static str,
    labels: &'static str,
}

impl Post {
    fn next(api: &Recorder, kind: Kind) -> Self {
        let (collection, key, labels, success, conflict, cause) = match kind {
            Kind::Network => (
                "networks",
                "name",
                "labels",
                200,
                409,
                "network already exists",
            ),
            Kind::Volume => (
                "volumes",
                "Name",
                "Labels",
                201,
                500,
                "volume already exists",
            ),
            Kind::Container => unreachable!(),
        };
        let (stream, bytes) = api.request("POST", &format!("{collection}/create"));
        let mut item: Value = serde_json::from_slice(&bytes).unwrap();
        if kind == Kind::Network {
            item["id"] = json!("a".repeat(64));
        }
        let name = item[key].as_str().unwrap().to_owned();
        let route = format!("{collection}/{name}");
        Self {
            stream,
            item,
            name,
            route,
            success,
            conflict,
            cause,
            labels,
        }
    }

    fn collision(mut self, api: &Recorder) {
        self.item[self.labels][LABEL] = json!("sibling");
        respond(
            self.stream,
            self.conflict,
            &json!({"cause": self.cause}).to_string(),
        );
        respond(
            api.expect("GET", &format!("{}/json", self.route)),
            200,
            &self.item.to_string(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_ulid_only_after_exact_foreign_collision() {
    for kind in [Kind::Volume, Kind::Network] {
        for exhaust in [false, true] {
            let (api, session) = Recorder::connect().await;
            let request = tokio::spawn(async move { session.allocate_named(kind).await });
            let mut names = std::collections::HashSet::new();
            for _ in 0..if exhaust { 3 } else { 2 } {
                let post = Post::next(&api, kind);
                assert!(names.insert(post.name.clone()));
                post.collision(&api);
            }
            if exhaust {
                assert!(request
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("limit"));
            } else {
                let post = Post::next(&api, kind);
                assert!(names.insert(post.name.clone()));
                let body = post.item.to_string();
                let route = format!("{}/json", post.route);
                respond(post.stream, post.success, &body);
                respond(api.expect("GET", &route), 200, &body);
                assert_eq!(request.await.unwrap().unwrap().0, post.name);
                respond(api.expect("GET", &route), 200, &body);
                respond(api.expect("DELETE", &post.route), 204, "");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_named_reply_survives_cancellation_and_late_commit() {
    for kind in [Kind::Volume, Kind::Network] {
        let (api, session) = Recorder::connect().await;
        let request = tokio::spawn(async move { session.allocate_named(kind).await });
        let post = Post::next(&api, kind);
        let route = format!("{}/json", post.route);
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        drop(post.stream);
        for status in [404, 500, 200, 200] {
            respond(api.expect("GET", &route), status, &post.item.to_string());
        }
        respond(api.expect("DELETE", &post.route), 204, "");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_status_and_mismatches_never_retry_or_adopt() {
    for kind in [Kind::Volume, Kind::Network] {
        for case in [
            "unrelated error",
            "inspect lost",
            "malformed labels",
            "idempotent",
            "wrong identity",
            "transient",
        ] {
            let (api, session) = Recorder::connect().await;
            let request = tokio::spawn(async move { session.allocate_named(kind).await });
            let post = Post::next(&api, kind);
            let route = format!("{}/json", post.route);
            let mut foreign = post.item.clone();
            foreign[post.labels][LABEL] = json!("another session");
            match case {
                "unrelated error" => {
                    respond(post.stream, post.conflict, r#"{"cause":"unavailable"}"#)
                }
                "inspect lost" | "malformed labels" => {
                    respond(
                        post.stream,
                        post.conflict,
                        &json!({"cause":post.cause}).to_string(),
                    );
                    let inspect = api.expect("GET", &route);
                    if case == "malformed labels" {
                        let mut malformed = post.item.clone();
                        malformed[post.labels] = json!([]);
                        respond(inspect, 200, &malformed.to_string());
                    }
                }
                "idempotent" => respond(post.stream, post.success, &foreign.to_string()),
                _ => {
                    respond(post.stream, post.success, &post.item.to_string());
                    let mut wrong = post.item.clone();
                    wrong[if kind == Kind::Network { "id" } else { "Name" }] =
                        json!("b".repeat(64));
                    respond(
                        api.expect("GET", &route),
                        if case == "transient" { 503 } else { 200 },
                        &wrong.to_string(),
                    );
                }
            }
            assert!(request.await.unwrap().is_err());
            respond(api.expect("GET", &route), 200, &foreign.to_string());
            thread::sleep(Duration::from_millis(20));
            assert_eq!(
                api.0.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }
}
