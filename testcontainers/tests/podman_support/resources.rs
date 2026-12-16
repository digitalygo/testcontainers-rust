use super::*;

const PROJECT: &str = r#"services:
  web:
    image: docker.io/library/nginx:alpine
    volumes: ['cache:/shared:rw']
    networks: [front, back]
  peer:
    image: docker.io/library/nginx:alpine
    command: [sleep, '180']
    volumes: ['cache:/shared:ro']
    networks: [front]
  db:
    image: docker.io/library/nginx:alpine
    volumes: ['existing:/data']
    networks: [back, shared]
  visitor:
    image: docker.io/library/nginx:alpine
    command: [sleep, '180']
    volumes: ['existing:/data:ro']
    networks: [shared]
networks:
  front: {}
  back: {}
  shared: {external: true, name: '$EXTERNAL'}
volumes:
  cache: {}
  existing: {external: true, name: '$EXTERNAL'}
"#;

pub(crate) async fn resources(dir: &Path, mode: &str) -> anyhow::Result<()> {
    let mut stack = project(dir, PROJECT)
        .await?
        .with_env("EXTERNAL", env::var("TC_NATIVE_SCOPE")?)
        .with_wait_for_service("db", WaitFor::message_on_stderr("start worker processes"));
    match mode {
        "resources-preflight" | "resources-fail" => {
            let error = stack.up().await.unwrap_err();
            let stage = if mode == "resources-preflight" {
                "invalid or missing external"
            } else {
                "service creation"
            };
            assert!(error.to_string().contains(stage), "{error}");
        }
        "resources-cancel" => {
            tokio::select! {
                result = stack.up() => anyhow::bail!("expected cancellation, got {result:?}"),
                _ = async { while !dir.join("cancel").exists() { tokio::time::sleep(Duration::from_millis(20)).await; } } => ()
            }
            fs::write(dir.join("cancelled"), "ready")?;
        }
        _ => {
            stack.up().await?;
            let mut ids = Vec::new();
            for (name, check) in [
                ("web", "echo private >/shared/data"),
                ("peer", "grep -qx private /shared/data; if touch /shared/bad; then exit 1; fi; wget -T 5 -qO- http://web/ >/dev/null"),
                ("db", "echo external >/data/check; wget -T 5 -qO- http://web/ >/dev/null"),
                ("visitor", "grep -qx external /data/check; if touch /data/bad; then exit 1; fi; wget -T 5 -qO- http://db/ >/dev/null"),
            ] {
                let c = stack.service(name).unwrap();
                c.exec(ExecCommand::new(["sh", "-ec", check]).with_cmd_ready_condition(CmdWaitFor::exit_code(0))).await?;
                ids.push(c.id().to_owned());
            }
            fs::write(dir.join("ids.tmp"), ids.join("\n"))?;
            fs::rename(dir.join("ids.tmp"), dir.join("ids"))?;
            std::io::stdin().read_exact(&mut [0])?;
            if mode == "resources-drop" {
                drop(stack);
                return Ok(());
            }
            stack.down().await?;
            return Ok(());
        }
    }
    assert!(stack.services().is_empty());
    stack.down().await?;
    Ok(())
}

#[test]
fn external_preflight_is_read_only() {
    for (kind, missing) in [
        ("networks", true),
        ("volumes", true),
        ("networks", false),
        ("volumes", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.sock");
        let mut reply = json!({"version":{"Version":"5.4.2","APIVersion":"5.4.2"},"host":{"security":{"rootless":true}},
            "name":"existing", "driver":"bridge", "dns_enabled":true,"internal":false,"id":"a".repeat(64),
            "Name":"existing", "Labels":{},"Mountpoint":"/data", "Driver":"local", "Scope":"local","Options":{},"CreatedAt":"2026-01-01T00:00:00Z"});
        reply[if kind == "networks" { "name" } else { "Name" }] = json!("existing-prefix");
        let trace = podman_support::Trace::listen(&path, Some(reply.to_string()));
        if missing {
            *trace.fail_read.lock().unwrap() = Some((format!("/{kind}/existing/json"), 0));
        }
        let endpoint = format!("unix://{}", path.display());
        assert!(command("resources-preflight")
            .env("TC_NATIVE_DIR", dir.path())
            .env("TC_NATIVE_SCOPE", "existing")
            .env("CONTAINER_HOST", &endpoint)
            .env("DOCKER_HOST", &endpoint)
            .status()
            .unwrap()
            .success());
        trace.check();
        assert_eq!(trace.count("/info"), 1);
        assert_eq!(trace.count("/networks/existing/json"), 1);
        assert_eq!(
            trace.count("/volumes/existing/json"),
            usize::from(kind == "volumes")
        );
        assert_eq!(trace.count(""), 2 + usize::from(kind == "volumes"));
    }
}

#[test]
#[ignore = "native Podman acceptance"]
fn named_and_external_resources() {
    for mode in [
        "resources-down",
        "resources-drop",
        "resources-fail",
        "resources-cancel",
    ] {
        let host = Host::new();
        let control = Host::new();
        let identity = |h: &Host| {
            let network = h.inspect("networks", &h.scope).unwrap();
            let volume = h.inspect("volumes", &h.scope).unwrap();
            assert_eq!(network["name"], h.scope);
            assert_eq!(volume["Name"], h.scope);
            json!([
                network["id"],
                network["labels"],
                volume["CreatedAt"],
                volume["Labels"],
                volume["Mountpoint"]
            ])
        };
        host.create_external();
        control.create_external();
        let pins = [identity(&host), identity(&control)];
        let (trace, socket) = host.proxy(None);
        if mode == "resources-fail" {
            // Two preflight reads succeed. Fail the next read after web and peer start.
            *trace.fail_read.lock().unwrap() = Some((format!("/networks/{}/json", host.scope), 2));
        }
        // Cancel after Libpod accepted the first service using both externals.
        *trace.skip_creates.lock().unwrap() = 2;
        *trace.pause.lock().unwrap() = mode == "resources-cancel";
        let mut child = host.launch(mode, &socket, "");
        let path = |name| host.dir.path().join(name);
        if mode == "resources-cancel" {
            eventually(|| {
                assert!(child.try_wait().unwrap().is_none());
                *trace.paused.lock().unwrap()
            });
            fs::write(path("cancel"), "cancel").unwrap();
            eventually(|| {
                assert!(child.try_wait().unwrap().is_none());
                path("cancelled").exists()
            });
            *trace.pause.lock().unwrap() = false;
        } else if mode != "resources-fail" {
            eventually(|| {
                assert!(child.try_wait().unwrap().is_none());
                path("ids").exists()
            });
            let ids = fs::read_to_string(path("ids")).unwrap();
            let containers: Vec<_> = ids
                .lines()
                .map(|id| host.inspect("containers", id).unwrap())
                .collect();
            let networks = |i: usize| {
                containers[i]["NetworkSettings"]["Networks"]
                    .as_object()
                    .unwrap()
            };
            assert_eq!(networks(0).len(), 2);
            assert_eq!(networks(1).len(), 1);
            assert_eq!(networks(2).len(), 2);
            assert_eq!(networks(3).len(), 1);
            let front = networks(1).keys().next().unwrap();
            let back = networks(2).keys().find(|k| **k != host.scope).unwrap();
            assert_ne!(front, back);
            assert!(networks(0).contains_key(front) && networks(0).contains_key(back));
            assert!(networks(2).contains_key(&host.scope) && networks(3).contains_key(&host.scope));
            assert!(containers[2..].iter().all(|c| c["Mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["Name"] == host.scope && m["Destination"] == "/data")));
            let session =
                &containers[0]["Config"]["Labels"]["org.testcontainers.rust.podman.session"];
            assert_eq!(session.as_str().unwrap().len(), 64);
            for resource in trace.named_paths() {
                let (kind, key) = resource.split_once('/').unwrap();
                let obj = host.inspect(kind, key).unwrap();
                assert_eq!(
                    &obj[if kind == "networks" {
                        "labels"
                    } else {
                        "Labels"
                    }]["org.testcontainers.rust.podman.session"],
                    session
                );
            }
            child.stdin.take().unwrap().write_all(&[1]).unwrap();
        }
        assert!(child.wait().unwrap().success());
        let count = match mode {
            "resources-cancel" => 3,
            "resources-fail" => 2,
            _ => 4,
        };
        eventually(|| trace.started_or_deleted_containers().len() == count);
        assert_eq!(trace.named_paths().len(), 3);
        host.await_named_cleanup(&trace);
        for id in trace.started_or_deleted_containers() {
            assert!(host.inspect("containers", &id).is_none());
        }
        assert_eq!(pins, [identity(&host), identity(&control)]);
        host.check_external(true);
        control.check_external(true);
        trace.check_resources(&host.scope);
        trace.check();
    }
}
