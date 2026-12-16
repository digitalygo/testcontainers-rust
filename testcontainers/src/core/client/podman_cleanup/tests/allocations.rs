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

#[cfg(feature = "docker-compose")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_lost_reply_blocks_dependencies_until_late_container_readback() {
    let (api, session) = Recorder::open(true).await;
    let session = Arc::new(session);
    let mut dependencies = Vec::new();
    for kind in [Kind::Network, Kind::Volume] {
        let client = session.clone();
        let task = tokio::spawn(async move { client.allocate_named(kind).await });
        let post = Post::next(&api, kind);
        let body = post.item.to_string();
        respond(post.stream, post.success, &body);
        respond(
            api.expect("GET", &format!("{}/json", post.route)),
            200,
            &body,
        );
        task.await.unwrap().unwrap();
        dependencies.push((post.route, body));
    }
    let prior = "a".repeat(64);
    let foreign = "b".repeat(64);
    let late = "c".repeat(64);
    let token = session.label();
    let spec = json!({"labels":{(LABEL):token}}).to_string();
    for known in [true, false] {
        let client = session.clone();
        let body = spec.clone().into_bytes();
        let task = tokio::spawn(async move { client.create(Kind::Container, body).await });
        let post = api.expect("POST", "containers/create");
        if known {
            respond(post, 201, &json!({"Id":prior}).to_string());
        } else {
            drop(post);
        }
        assert_eq!(task.await.unwrap().is_ok(), known);
    }
    let closing = session.begin_close().unwrap();
    let list = format!(
        "containers/json?all=true&filters=%7B%22label%22%3A%5B%22{LABEL}%3D{token}%22%5D%7D"
    );
    let scan = |items: Value| respond(api.expect("GET", &list), 200, &items.to_string());
    let inspect = |id: &str| api.expect("GET", &format!("containers/{id}/json"));
    let owned = |id: &str| json!({"Id":id,"Config":{"Labels":{(LABEL):token}}}).to_string();
    let delete = |id: &str| {
        respond(
            api.expect("DELETE", &format!("containers/{id}?force=true&timeout=1")),
            204,
            "",
        )
    };
    scan(json!([]));
    respond(inspect(&prior), 200, &owned(&prior));
    delete(&prior);
    scan(json!([{"Id":prior}]));
    respond(inspect(&prior), 404, "{}");
    scan(json!([]));
    let mismatch = "d".repeat(64);
    scan(json!([{"Id":prior},{"Id":mismatch},{"Id":foreign,"Labels":{(LABEL):token}}]));
    respond(inspect(&mismatch), 200, &owned(&prior));
    respond(
        inspect(&foreign),
        200,
        &json!({"Id":foreign,"Config":{"Labels":{(LABEL):"other"}}}).to_string(),
    );
    scan(json!([{"Id":late}]));
    respond(inspect(&late), 200, &owned(&late));
    respond(inspect(&late), 200, &owned(&late));
    delete(&late);
    respond(inspect(&late), 404, "{}");
    for (route, body) in &dependencies {
        respond(api.expect("GET", &format!("{route}/json")), 200, body);
        respond(api.expect("DELETE", route), 204, "");
    }
    for (route, _) in dependencies {
        respond(api.expect("GET", &format!("{route}/json")), 404, "{}");
    }
    tokio::time::timeout(Duration::from_secs(3), closing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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
