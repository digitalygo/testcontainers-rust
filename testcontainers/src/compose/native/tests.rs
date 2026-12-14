use super::document::parse;

#[test]
fn accepts_tracked_fixture_and_literal_project() {
    let tracked = parse(include_str!("../../../tests/test-compose.yml")).unwrap();
    assert_eq!(
        tracked[0].image,
        "docker.io/testcontainers/helloworld:1.3.0"
    );
    assert_eq!(tracked[0].ports[&8080], 0);
    assert!(tracked[0].mounts.is_empty());
    let plan = parse(
        r#"
services:
  app:
    image: docker.io/library/alpine:3.23
    command: ["sleep", "120"]
    environment: {MODE: "safe"}
    volumes: ["cache:/data"]
    depends_on: [web]
  web:
    image: docker.io/library/nginx:alpine
    ports: ["127.0.0.1:18080:80/tcp"]
    volumes: ["cache:/data"]
volumes: {cache: {}}
"#,
    )
    .unwrap();
    assert_eq!(plan[0].name, "web");
    assert_eq!(plan[0].ports[&80], 18080);
    assert_eq!(plan[1].env, ["MODE=safe"]);
    assert!(plan[1].ports.is_empty());
}

#[tokio::test]
async fn late_cleanup_options_cannot_override_a_pending_receipt() {
    for complete in [true, false] {
        let mut stack = super::DockerCompose::new(std::sync::Arc::new(
            super::client::ComposeClient::Native("project.yml".into()),
        ));
        let (send, receipt) = tokio::sync::oneshot::channel();
        stack.native_cleanup = Some(Ok(receipt));
        stack.with_remove_volumes(false).with_remove_images(true);
        assert!(stack.remove_volumes && !stack.remove_images);
        send.send(if complete {
            Ok(())
        } else {
            Err(std::io::Error::other("lost ownership"))
        })
        .unwrap();
        let result = stack.down().await;
        if complete {
            result.unwrap();
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("cleanup incomplete"));
        }
    }
}

#[test]
fn default_wait_requires_an_authoritative_health_result() {
    use super::{healthy, HealthStatusEnum::*};
    assert!(healthy(None, false).unwrap());
    assert!(healthy(Some(Some(NONE)), false).unwrap());
    assert!(healthy(Some(Some(HEALTHY)), true).unwrap());
    assert!(!healthy(Some(Some(STARTING)), true).unwrap());
    for invalid in [
        None,
        Some(None),
        Some(Some(NONE)),
        Some(Some(EMPTY)),
        Some(Some(UNHEALTHY)),
    ] {
        assert!(healthy(invalid, true).is_err());
    }
}

#[test]
fn rejects_oversized_and_deep_inputs() {
    let base = "services: {web: {image: docker.io/library/nginx:alpine}}";
    assert!(parse(&format!(
        "{base}\n#{}",
        "x".repeat(super::document::MAX_BYTES)
    ))
    .is_none());
    assert!(parse(&format!("{base}\n{}", "[".repeat(5000))).is_none());
    assert!(parse(&format!("%YAML 1.2\n---\n{base}")).is_none());
    assert!(
        parse("services: {web: &a {image: docker.io/library/nginx:alpine}, peer: *a}").is_none()
    );
}

#[test]
fn rejects_ambiguous_documents_and_unsafe_options() {
    let image = "image: docker.io/library/alpine:3.23";
    let base = format!("services:\n  app:\n    {image}\n");
    for extra in [
        "---\nservices: {}",
        "services: {}",
        "include: file",
        "  app: {}",
        "    image: other",
        "    'image': bad",
        "    container_name: shared",
        "    build: .",
        "    privileged: true",
        "    ports: [\"80:80\"]",
        "    ports: [\"80/udp\"]",
        "    ports: [\"0\"]",
        "    ports: [\"80\", \"80\"]",
        "    command: echo",
        "    command: [\"$SECRET\"]",
        "    command: &anchor [echo]",
        "    command: !!seq [echo]",
        "    environment: {A: b, A: c}",
        "    environment: {A: null}",
        "    volumes: [\"/host:/data\"]",
        "    volumes: [\"missing:/data\"]",
        "volumes: {cache: {external: true}}",
        "    depends_on: [app]",
        "    depends_on: [missing]",
        "    <<: {}",
    ] {
        assert!(parse(&format!("{base}{extra}")).is_none(), "{extra}");
    }
    assert!(parse(&format!(
        "{base}    depends_on: [b]\n  b:\n    {image}\n    depends_on: [app]"
    ))
    .is_none());
    for bad in [
        "alpine:3.23",
        "docker.io/library/alpine",
        "docker.io/bad:1@digest",
        "https://bad.io/x:1",
        "user:pass@example.org/x:1",
    ] {
        assert!(parse(&format!("services: {{app: {{image: '{bad}'}}}}")).is_none());
    }
}
