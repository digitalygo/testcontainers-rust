use super::*;

#[cfg(feature = "docker-compose")]
#[test]
fn compose_pins_image_and_rejects_anonymous_volumes() {
    let id = "a".repeat(64);
    let mut image = json!({"Id":id,"Config":{}});
    assert_eq!(project_image_config(&image).unwrap(), (id.clone(), false));
    image["Healthcheck"] = json!({"Test":["CMD","true"]});
    assert_eq!(project_image_config(&image).unwrap(), (id, true));
    image["Config"]["Volumes"] = json!({"/data":{}});
    assert!(project_image_config(&image).is_err());
    image["Config"] = Value::Null;
    assert!(project_image_config(&image).is_err());
}

#[cfg(feature = "docker-compose")]
#[test]
fn compose_projects_native_health_reports() {
    use bollard::models::HealthStatusEnum::{HEALTHY, STARTING, UNHEALTHY};

    for (status, expected) in [
        ("starting", STARTING),
        ("healthy", HEALTHY),
        ("unhealthy", UNHEALTHY),
    ] {
        let raw = json!({"State":{"Running":true,"Health":{"Status":status}}});
        let state = spec::inspect(raw).unwrap().state.unwrap();
        assert_eq!(state.health.unwrap().status, Some(expected));
    }
}

#[test]
fn rejects_ambiguous_socket_urls() {
    for value in [
        "",
        "tcp://localhost:9000",
        "unix://remote/socket",
        "unix:///",
        "unix:///run/a?x",
        "unix:///run/a#x",
        "unix:///run/%2f",
        "unix:///run/../socket",
    ] {
        assert!(socket_path(Some(value), None).is_err(), "{value}");
    }
    assert_eq!(
        socket_path(Some("unix:///tmp/podman"), Some("/run")).unwrap(),
        Path::new("/tmp/podman")
    );
    assert_eq!(
        socket_path(None, Some("/run/user/5")).unwrap(),
        Path::new("/run/user/5/podman/podman.sock")
    );
    assert!(socket_path(None, None).unwrap().starts_with("/run/user"));
}

#[test]
fn requires_verified_rootless_version() {
    let mut info = json!({"host":{"security":{"rootless":true}},"version":{"APIVersion":"5.4.2","Version":"5.4.2"}});
    validate_info(&info).unwrap();
    info["host"]["security"]["rootless"] = json!(false);
    assert!(validate_info(&info).is_err());
    info["host"]["security"]["rootless"] = json!(true);
    info["version"]["APIVersion"] = json!("4.9.0");
    assert!(validate_info(&info).is_err());
    assert!(validate_info(&json!({})).is_err());
}

#[test]
fn converts_non_docker_wire_fields() {
    use bollard::models::{HostConfig, Mount, MountTmpfsOptions, MountType, PortBinding};
    let config = ContainerCreateBody {
        env: Some(vec!["KEY=a=b".into()]),
        exposed_ports: Some(vec!["100/udp".into(), "100/udp".into()]),
        host_config: Some(HostConfig {
            port_bindings: Some(HashMap::from([(
                "100/udp".into(),
                Some(vec![PortBinding {
                    host_ip: None,
                    host_port: Some("4000".into()),
                }]),
            )])),
            mounts: Some(vec![Mount {
                typ: Some(MountType::TMPFS),
                target: Some("/tmp".into()),
                tmpfs_options: Some(MountTmpfsOptions {
                    size_bytes: Some(1024),
                    mode: Some(0o700),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let spec = spec::generate(Default::default(), config).unwrap();
    assert_eq!(spec["env"]["KEY"], "a=b");
    assert_eq!(spec["labels"][REUSE], "never");
    assert_eq!(spec["publish_image_ports"], false);
    assert_eq!(
        spec["portmappings"],
        json!([{"host_ip":"127.0.0.1","host_port":4000,"protocol":"udp","range":1,"container_port":100}])
    );
    assert_eq!(
        spec["mounts"][0]["options"],
        json!(["rw", "size=1024", "mode=700"])
    );
}

#[test]
fn merges_image_and_requested_ports_without_wildcards() {
    let mut config = ContainerCreateBody {
        exposed_ports: Some(vec!["80/tcp".into()]),
        host_config: Some(bollard::models::HostConfig {
            publish_all_ports: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    spec::include_image_ports(
        &mut config,
        &json!({"Config":{"ExposedPorts":{"80/tcp":{},"53/udp":{}}}}),
    )
    .unwrap();
    let spec = spec::generate(Default::default(), config).unwrap();
    assert_eq!(spec["publish_image_ports"], false);
    assert_eq!(
        spec["portmappings"],
        json!([
            {"host_ip":"127.0.0.1","host_port":0,"container_port":80,"protocol":"tcp","range":1},
            {"host_ip":"127.0.0.1","host_port":0,"container_port":53,"protocol":"udp","range":1}
        ])
    );
}

// A fresh Unix listener for each script also catches accidental redirects,
// credential forwarding and attempts to issue a second destructive request.
async fn reply(
    expected: String,
    status: u16,
    value: Value,
) -> (Podman, tokio::task::JoinHandle<()>) {
    script(vec![(expected, status, value)])
}

fn script(replies: Vec<(String, u16, Value)>) -> (Podman, tokio::task::JoinHandle<()>) {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("podman.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let _dir = dir;
        for (expected, status, value) in replies {
            let (socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&expected), "{line}");
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                assert!(!line.to_ascii_lowercase().starts_with("x-registry-"));
            }
            if status == 101 {
                reader.get_mut().write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n").await.unwrap();
                continue;
            }
            let body = if expected.contains("/logs?") {
                value.as_str().unwrap().to_owned()
            } else if status == 204 {
                String::new()
            } else {
                value.to_string()
            };
            let data = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(data.as_bytes()).await.unwrap();
        }
    });
    (
        Podman {
            api: Transport::new(path).unwrap(),
            #[cfg(feature = "docker-compose")]
            project: false,
            session: OnceCell::new(),
            allocation: Mutex::new(()),
        },
        server,
    )
}

#[cfg(feature = "docker-compose")]
#[tokio::test]
async fn compose_external_inspect_requires_exact_local_identity() {
    let network = json!({"name":"shared", "driver":"bridge", "dns_enabled":true,"internal":false,"id":"a".repeat(64)});
    let volume = json!({"Name":"shared", "Driver":"local", "Scope":"local","Options":{},"Labels":{},"Mountpoint":"/data","CreatedAt":"2026-01-01T00:00:00.123456789Z"});
    for (is_network, valid, corruptions) in [
        (
            true,
            network,
            vec![
                ("name", json!("other")),
                ("driver", json!("macvlan")),
                ("id", json!("abc")),
                ("internal", json!(true)),
                ("dns_enabled", json!(false)),
                ("options", json!({"mtu":"1500"})),
                (
                    "routes",
                    json!([{"destination":"10.21.0.0/24","gateway":"10.19.12.250"}]),
                ),
                ("routes", json!({})),
                ("routes", json!([null])),
                ("labels", json!({(LABEL):"sibling"})),
            ],
        ),
        (
            false,
            volume,
            vec![
                ("Name", json!("other")),
                ("Driver", json!("plugin")),
                ("Anonymous", json!(true)),
                ("CreatedAt", json!("wrong")),
                ("Scope", json!("global")),
                ("Options", json!({"device":"/"})),
                ("Labels", json!({(LABEL):"sibling"})),
            ],
        ),
    ] {
        let collection = if is_network { "networks" } else { "volumes" };
        let route = format!("GET /v5.4.2/libpod/{collection}/shared/json ");
        let mut replies = vec![(route.clone(), 200, valid.clone())];
        if is_network {
            for routes in [json!(null), json!([])] {
                let mut item = valid.clone();
                item["routes"] = routes;
                replies.push((route.clone(), 200, item));
            }
        }
        let accepted = replies.len();
        replies.extend([
            (route.clone(), 201, valid.clone()),
            (route.clone(), 200, json!([valid, valid])),
            (route.clone(), 404, json!({})),
        ]);
        for (field, value) in corruptions {
            let mut item = valid.clone();
            item[field] = value;
            replies.push((route.clone(), 200, item));
        }
        let count = replies.len();
        let (p, server) = script(replies);
        let client = Client {
            config: env::Config::podman().unwrap(),
            backend: Backend::Podman(p),
        };
        for n in 0..count {
            let result = client.project_external("shared", is_network).await;
            assert_eq!(result.is_ok(), n < accepted, "{collection} {n}: {result:?}");
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn cloned_attachments_reject_unresolved_or_foreign_session_before_creation() {
    use crate::{
        core::{managed::Allocation, Mount, NetworkAttachment},
        GenericImage, ImageExt,
    };
    let client = || {
        let (p, _server) = script(vec![]);
        Arc::new(Client {
            config: env::Config::podman().unwrap(),
            backend: Backend::Podman(p),
        })
    };
    let owner = client();
    let network = NetworkAttachment::managed();
    let volume = Mount::managed_volume("/data");
    let req = GenericImage::new("example", "latest")
        .with_network(network.clone().with_alias("one"))
        .add_network(network.clone().with_alias("two"))
        .add_network(NetworkAttachment::managed())
        .with_mount(volume.clone());
    assert_eq!(req.networks().len(), 2);
    assert_eq!(req.networks()[0].aliases(), &["one", "two"]);
    assert!(req.networks()[0].name().is_empty());
    assert!(volume.source().is_none());
    owner.check_managed_attachments(&req).await.unwrap();
    *network.managed.unwrap().0.lock().await = Allocation::Ready {
        client: owner.clone(),
        name: "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        network_id: Some("a".repeat(64)),
    };
    assert!(client()
        .check_managed_attachments(&req)
        .await
        .unwrap_err()
        .to_string()
        .contains("another Podman session"));
    *volume.managed.unwrap().0.lock().await = Allocation::Unresolved;
    assert!(owner
        .check_managed_attachments(&req)
        .await
        .unwrap_err()
        .to_string()
        .contains("unresolved"));
}

#[test]
fn rejects_unsafe_socket_metadata() {
    use std::{
        fs,
        os::unix::{
            fs::{symlink, PermissionsExt},
            net::UnixListener,
        },
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let api = Transport::new(path.clone()).unwrap();
    let mut wrong_user = api.socket.clone();
    wrong_user.uid = 0;
    assert!(wrong_user.verify().is_err());
    wrong_user.uid = api.socket.uid.wrapping_add(1);
    assert!(wrong_user.verify().is_err());
    let link = dir.path().join("symlink");
    symlink(&path, &link).unwrap();
    assert!(Transport::new(link).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(api.socket.verify().is_err());
}

#[tokio::test]
async fn replaced_socket_never_receives_build() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service.sock");
    let original = tokio::net::UnixListener::bind(&path).unwrap();
    let api = Transport::new(path.clone()).unwrap();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut client, _) = original.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .await
            .unwrap();
        assert!(line.starts_with("GET /v5.4.2/libpod/info "));
        let body = json!({"version":{"APIVersion":"5.4.2","Version":"5.4.2"},"host":{"security":{"rootless":true}}}).to_string();
        client
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        original
    });
    validate_info(&api.get("/info").await.unwrap()).unwrap();
    let original = server.await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let replacement = UnixListener::bind(&path).unwrap();
    replacement.set_nonblocking(true).unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        api.send(Method::POST, "/build", "payload"),
    )
    .await;
    assert_eq!(
        replacement.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(result.unwrap().is_err());
    drop(original);
}

#[tokio::test]
async fn explicit_volume_waits_for_image_and_spec() {
    use crate::core::Mount;
    let name = "tc-01ARZ3NDEKTSV4RRFFQ69G5FAV";
    for case in ["pull", "spec", "success"] {
        let mut replies = vec![(
            "GET /v5.4.2/libpod/images/demo/exists ".into(),
            if case == "pull" { 404 } else { 204 },
            Value::Null,
        )];
        if case == "pull" {
            replies.push((
                "POST /v5.4.2/libpod/images/pull?".into(),
                403,
                json!({"message":"registry denied"}),
            ));
        } else if case == "success" {
            replies.extend([
                (
                    format!("GET /v5.4.2/libpod/volumes/{name}/exists "),
                    404,
                    Value::Null,
                ),
                (
                    "POST /v5.4.2/libpod/volumes/create ".into(),
                    201,
                    json!({"Name":name}),
                ),
                (
                    "POST /v5.4.2/libpod/containers/create ".into(),
                    201,
                    json!({"Id":"a".repeat(64)}),
                ),
            ]);
        }
        let (p, server) = script(replies);
        let client = Arc::new(Client {
            config: env::Config::podman().unwrap(),
            backend: Backend::Podman(p),
        });
        let (mut mounts, explicit) = client
            .prepare_podman_mounts(vec![&Mount::volume_mount(name, "/data")])
            .await
            .unwrap();
        if case == "spec" {
            mounts.push(Default::default());
        }
        let config = ContainerCreateBody {
            image: Some("demo".into()),
            host_config: Some(bollard::models::HostConfig {
                mounts: Some(mounts),
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = client
            .create_container(None, config, false, &explicit)
            .await;
        server.await.unwrap();
        match case {
            "pull" => assert!(result.unwrap_err().to_string().contains("registry denied")),
            "spec" => assert!(matches!(
                result,
                Err(ClientError::UnsupportedPodman("mount type"))
            )),
            _ => assert_eq!(result.unwrap(), "a".repeat(64)),
        }
    }
}

#[tokio::test]
async fn quiet_pull_honors_in_band_errors_and_http_errors() {
    for (status, report) in [
        (200, json!({"error":"registry denied"})),
        (403, json!({"message":"registry denied"})),
    ] {
        let (podman, server) =
            reply("POST /v5.4.2/libpod/images/pull?".into(), status, report).await;
        let err = podman
            .pull("example.invalid/image:tag", None)
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(err.to_string().contains("registry denied"));
    }
}

#[cfg(feature = "docker-compose")]
#[tokio::test]
async fn raw_exec_container_readiness_discards_only_project_logs() {
    use crate::core::{
        error::{TestcontainersError, WaitContainerError},
        logs::WaitLogError,
        ExecCommand, RawContainer, WaitFor,
    };

    for project in [false, true] {
        let exec = "a".repeat(64);
        let (recorder, server) = script(vec![
            ("GET /v5.4.2/libpod/info ".into(), 200, json!({
                "host":{"security":{"rootless":true}},
                "version":{"APIVersion":"5.4.2","Version":"5.4.2"}
            })),
            ("POST /v5.4.2/libpod/containers/web/exec ".into(), 201, json!({"Id":exec})),
            (format!("POST /v5.4.2/libpod/exec/{exec}/start "), 101, Value::Null),
            (
                "GET /v5.4.2/libpod/containers/web/logs?stdout=true&stderr=false&follow=true&tail=all ".into(),
                200,
                json!("\x01\0\0\0\0\0\0\x07fixture"),
            ),
        ]);
        let client = connect(
            recorder.api.socket.path.clone(),
            env::Config::podman().unwrap(),
            project,
        )
        .await
        .unwrap();
        let raw = RawContainer::new("web".into(), client.clone());
        let result = raw
            .exec(
                ExecCommand::new(["true"])
                    .with_container_ready_conditions(vec![WaitFor::message_on_stdout("missing")]),
            )
            .await;
        server.await.unwrap();
        if project {
            client.close_project().unwrap().await.unwrap().unwrap();
        }
        let Err(TestcontainersError::WaitContainer(WaitContainerError::WaitLog(
            WaitLogError::EndOfStream(frames),
        ))) = result
        else {
            panic!("expected container log EOF");
        };
        if project {
            assert!(frames.is_empty());
        } else {
            assert_eq!(frames, [Bytes::from_static(b"fixture")]);
        }
    }
}

#[tokio::test]
async fn running_exec_does_not_report_premature_success() {
    let (podman, server) = reply(
        "GET /v5.4.2/libpod/exec/test/json ".into(),
        200,
        json!({"Running":true,"ExitCode":0}),
    )
    .await;
    assert_eq!(podman.inspect_exec("test").await.unwrap().exit_code, None);
    server.await.unwrap();
}

#[tokio::test]
async fn cleanup_refuses_unowned_or_replaced_containers() {
    let container = "a".repeat(64);
    for raw in [
        json!({"Id":container}),
        json!({"Id":container,"Config":{"Labels":{(LABEL):"other"}}}),
        json!({"Id":"b".repeat(64)}),
    ] {
        let (podman, server) = reply(
            format!("GET /v5.4.2/libpod/containers/{container}/json "),
            200,
            raw,
        )
        .await;
        let error = podman.remove(&container, true).await.unwrap_err();
        server.await.unwrap();
        assert!(error.to_string().contains("unverified"));
    }
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reuse_stops_before_candidate_inspect_for_reserved_image_labels() {
    let labels = HashMap::from([
        (REUSE.into(), "always".into()),
        (DESCRIPTOR.into(), "demo".into()),
    ]);
    let image = "a".repeat(64);
    for metadata in [
        json!({"Id":image,"Config":{"Labels":{(REUSE):"always"}}}),
        json!({"Id":image,"Config":{},"Labels":{(DESCRIPTOR):"demo"}}),
        json!({"Id":image,"Config":{"Labels":{(SESSION_ID):"session"}}}),
        json!({"Id":image,"Config":{"Labels":[]}}),
        json!({"Id":image}),
    ] {
        // The recorder ends at image inspect. Any further request fails the lookup.
        let (podman, server) = script(vec![
            (
                "GET /v5.4.2/libpod/containers/json?all=true".into(),
                200,
                json!([{"Id":"c".repeat(64),"Labels":labels,"ImageID":image}]),
            ),
            (
                "GET /v5.4.2/libpod/images/demo/exists ".into(),
                204,
                Value::Null,
            ),
            ("GET /v5.4.2/libpod/images/demo/json ".into(), 200, metadata),
        ]);
        assert!(podman
            .reusable(None, None, &labels)
            .await
            .unwrap()
            .is_none());
        server.await.unwrap();
    }
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reuse_rechecks_label_scope_and_current_image_id() {
    let labels = HashMap::from([
        (REUSE.into(), "always".into()),
        (DESCRIPTOR.into(), "demo".into()),
    ]);
    let image = "a".repeat(64);
    let stale = "b".repeat(64);
    let key = "c".repeat(64);
    let changed = "d".repeat(64);
    let list = json!([
        {"Labels":labels, "ImageID":stale},
        {"Id":key, "Labels":labels, "ImageID":image},
        {"Id":changed, "Labels":labels, "ImageID":image}
    ]);
    let (podman, server) = script(vec![
        (
            "GET /v5.4.2/libpod/containers/json?all=true".into(),
            200,
            list,
        ),
        (
            "GET /v5.4.2/libpod/images/demo/exists ".into(),
            204,
            Value::Null,
        ),
        (
            "GET /v5.4.2/libpod/images/demo/json ".into(),
            200,
            json!({"Id":image,"Config":{"Labels":{"example":"ordinary"}}}),
        ),
        (
            format!("GET /v5.4.2/libpod/containers/{key}/json "),
            200,
            json!({"Id":key,"Image":stale,"Config":{"Labels":labels}}),
        ),
        (
            format!("GET /v5.4.2/libpod/containers/{changed}/json "),
            200,
            json!({"Id":changed,"Image":image,"Config":{"Labels":{}}}),
        ),
    ]);
    assert!(podman
        .reusable(None, None, &labels)
        .await
        .unwrap()
        .is_none());
    server.await.unwrap();
}

#[cfg(feature = "reusable-containers")]
#[tokio::test]
async fn reusable_lookup_skips_managed_containers_and_inexact_names() {
    let labels = HashMap::from([
        (REUSE.into(), "always".into()),
        (DESCRIPTOR.into(), "nginx:alpine".into()),
    ]);
    let list = json!([
        {"Names":["test"],"Labels":{(REUSE):"always",(DESCRIPTOR):"nginx:alpine",(LABEL):"another"}},
        {"Names":["other-test"],"Labels":labels},
        {"Names":["test"],"Labels":{}},
        {"Names":["test"],"Labels":{(REUSE):"session",(DESCRIPTOR):"nginx:alpine",(SESSION_ID):"foreign"}},
        {"Names":["test"],"Labels":{(REUSE):"always",(DESCRIPTOR):"alpine:3.23"}},
        {"Names":["test"],"Labels":{(REUSE):"always",(DESCRIPTOR):"nginx:alpine",(SESSION_ID):"foreign"}}
    ]);
    let (podman, server) = reply(
        "GET /v5.4.2/libpod/containers/json?all=true".into(),
        200,
        list,
    )
    .await;
    assert!(podman
        .reusable(Some("test"), None, &labels)
        .await
        .unwrap()
        .is_none());
    server.await.unwrap();
}
