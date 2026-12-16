use std::io::Write;

use testcontainers::compose::{AutoComposeOptions, ContainerisedComposeOptions, DockerCompose};

use super::*;

#[path = "builds.rs"]
mod build_tests;
pub(super) use build_tests::builds;

#[path = "resources.rs"]
mod resource_tests;
pub(super) use resource_tests::resources;

pub(super) async fn preflight() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("project.yml");
    let secret = "not-for-diagnostics";
    fs::write(
        &path,
        format!("services: {{web: {{image: bad, secret: {secret}}}}}"),
    )?;
    let auto = || DockerCompose::with_auto_client(vec![path.clone()]);
    let mut stack = auto().await?.with_env("TOKEN", secret);
    let err = stack.up().await.unwrap_err();
    assert!(err.to_string().contains("document"));
    assert!(!format!("{err:?} {err}").contains(secret));
    assert!(stack.services().is_empty());
    stack.down().await?;
    for options in [
        AutoComposeOptions::new(&[&path, &path])
            .with_containerised_options(ContainerisedComposeOptions::new(&[&path])),
        AutoComposeOptions::new(&[&path; 9]),
        AutoComposeOptions::new(&[&path])
            .with_containerised_options(ContainerisedComposeOptions::new(&["other"])),
        AutoComposeOptions::from_containerised(
            ContainerisedComposeOptions::new(&[&path]).with_project_directory(dir.path()),
        ),
    ] {
        assert!(DockerCompose::with_auto_client(options).await.is_err());
    }
    fs::write(&path, include_str!("../test-compose.yml"))?;
    let mut images = auto().await?;
    images.with_remove_images(true);
    let mut volumes = auto().await?;
    volumes.with_remove_volumes(false);
    for mut stack in [
        images,
        volumes,
        auto().await?.with_build(true),
        auto().await?.with_pull(true),
    ] {
        assert!(!format!("{stack:?}").contains(secret));
        assert!(stack
            .up()
            .await
            .unwrap_err()
            .to_string()
            .contains("requires matching file lists"));
    }
    let extra = dir.path().join("extra.yml");
    fs::write(
        &path,
        format!("services: {{web: {{image: '${{MISSING:?{secret}}}'}}}}"),
    )?;
    fs::write(
        &extra,
        "services: {web: {image: docker.io/library/nginx:alpine}}",
    )?;
    let mut stack = DockerCompose::with_auto_client(vec![path.clone(), extra])
        .await?
        .with_env("TOKEN", secret);
    let error = stack.up().await.unwrap_err();
    assert!(error.to_string().contains("document"));
    assert!(!format!("{stack:?} {error:?} {error}").contains(secret));
    assert!(stack.services().is_empty());
    stack.down().await?;
    fs::write(&path, include_str!("../test-compose.yml"))?;
    let mut unknown = auto()
        .await?
        .with_wait_for_service("missing", WaitFor::Nothing);
    assert!(unknown
        .up()
        .await
        .unwrap_err()
        .to_string()
        .contains("unknown service"));
    Ok(())
}

const FILE: &str = r#"services:
  peer:
    image: docker.io/library/nginx:alpine
    command: ["sleep", "180"]
    environment: {MODE: "verified"}
    volumes: ["cache:/shared"]
    depends_on: [web]
  web:
    image: docker.io/library/nginx:alpine
    ports: ["80"]
    volumes: ["cache:/shared"]
volumes: {cache: {}}
"#;

async fn project(dir: &Path, file: &str) -> anyhow::Result<DockerCompose> {
    let path = dir.join("project.yml");
    fs::write(&path, file)?;
    Ok(DockerCompose::with_auto_client(vec![path])
        .await?
        .with_project_name("same")
        .with_wait_for_service("web", WaitFor::message_on_stderr("start worker processes")))
}

pub(super) async fn initialization_error(dir: &Path, category: &str) -> anyhow::Result<()> {
    let mut stack = project(dir, FILE).await?;
    let err = stack.up().await.unwrap_err();
    assert!(err.to_string().contains(category), "{err}");
    let diagnostic = format!("{err:?} {err}");
    for private in ["not-for-diagnostics", "unix://", "tcp://", "password"] {
        assert!(!diagnostic.contains(private));
    }
    assert!(stack.services().is_empty());
    stack.down().await?;
    Ok(())
}

const IMAGE: &str = "docker.io/library/nginx:alpine";

#[test]
fn interpolation_ignores_process_environment() {
    interpolation_fixture(false);
}

#[test]
fn interpolation_ignores_dotenv() {
    interpolation_fixture(true);
}

fn interpolation_fixture(dotenv: bool) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("probe.sock");
    let probe = podman_support::Trace::listen(&socket, Some("{}".into()));
    let endpoint = format!("unix://{}", socket.display());
    fs::write(
        dir.path().join("project.yml"),
        "services: {web: {image: '${REQUIRED_IMAGE:?not-for-diagnostics}'}}",
    )
    .unwrap();
    let mut child = command("compose-interpolation");
    child
        .env_clear()
        .env("TC_NATIVE_CHILD", "compose-interpolation")
        .env("TESTCONTAINERS_PROVIDER", "podman")
        .env("CONTAINER_HOST", &endpoint)
        .env("DOCKER_HOST", &endpoint)
        .current_dir(dir.path());
    if dotenv {
        fs::write(dir.path().join(".env"), format!("REQUIRED_IMAGE={IMAGE}\n")).unwrap();
    } else {
        child.env("REQUIRED_IMAGE", IMAGE);
    }
    assert!(child.status().unwrap().success());
    assert_eq!(probe.count(""), 0);
}

pub(super) async fn interpolation() -> anyhow::Result<()> {
    let path = env::current_dir()?.join("project.yml");
    // A resolved image reaches the next preflight check, never a daemon.
    let project = || async {
        DockerCompose::with_auto_client(vec![path.clone()])
            .await
            .map(|stack| stack.with_wait_for_service("missing", WaitFor::Nothing))
    };
    let mut stack = project().await?;
    let error = stack.up().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Testcontainers error: native Podman Libpod: invalid or unsupported native Compose document or file"
    );
    let diagnostic = format!("{stack:?} {error:?}");
    for private in ["REQUIRED_IMAGE", "not-for-diagnostics", IMAGE] {
        assert!(!diagnostic.contains(private));
    }
    assert!(stack.services().is_empty());
    stack.down().await?;

    let mut explicit = project().await?.with_env("REQUIRED_IMAGE", IMAGE);
    let error = explicit.up().await.unwrap_err();
    assert!(error.to_string().contains("unknown service"), "{error}");
    assert!(explicit.services().is_empty());
    explicit.down().await?;
    Ok(())
}

#[test]
fn sanitized_initialization_errors() {
    use std::os::unix::net::UnixListener;

    use podman_support::Trace;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-for-diagnostics");
    let endpoint = format!("unix://{}", path.display());
    let docker = dir.path().join("docker.sock");
    let probe = Trace::listen(&docker, Some("{}".into()));
    let run = |host: &str, category: &str| {
        let mut child = command("compose-init");
        child
            .env("TC_NATIVE_DIR", dir.path())
            .env("TC_NATIVE_NAME", category)
            .env("CONTAINER_HOST", host)
            .env("DOCKER_HOST", format!("unix://{}", docker.display()));
        match category {
            "cleanup helper" => {
                child.env("TMPDIR", &path);
            }
            "requires remove mode" => {
                child.env("TESTCONTAINERS_COMMAND", "not-for-diagnostics");
            }
            _ => {}
        }
        assert!(child.status().unwrap().success(), "{category}");
    };
    run(&endpoint, "requires remove mode");
    run(
        "tcp://name:password@not-for-diagnostics",
        "invalid CONTAINER_HOST",
    );
    run(&endpoint, "missing or unsafe");
    fs::write(&path, "").unwrap();
    run(&endpoint, "missing or unsafe");
    fs::remove_file(&path).unwrap();
    drop(UnixListener::bind(&path).unwrap());
    run(&endpoint, "rootless Podman peer");
    let info = json!({"version":{"Version":"5.4.2","APIVersion":"5.4.2"},"host":{"security":{"rootless":true}},"message":"password"});
    let mut rooted = info.clone();
    rooted["host"]["security"]["rootless"] = json!(false);
    let mut old = info.clone();
    old["version"]["APIVersion"] = json!("4.9.0");
    for (reply, category) in [
        (rooted.to_string(), "must be rootless"),
        (old.to_string(), "expected Libpod 5.4.2"),
        ("password".into(), "invalid Podman server response"),
        (info.to_string(), "cleanup helper"),
    ] {
        fs::remove_file(&path).unwrap();
        let trace = Trace::listen(&path, Some(reply));
        run(&endpoint, category);
        trace.check();
        assert_eq!(trace.count("/info"), 1);
        assert_eq!(trace.count(""), 1);
    }
    assert_eq!(probe.count(""), 0);
}

pub(super) async fn run(dir: &Path, mode: &str) -> anyhow::Result<()> {
    if mode == "compose-health" {
        let mut stack = DockerCompose::with_auto_client(vec![dir.join("health.yml")]).await?;
        stack.up().await?;
        fs::write(dir.join("ready"), stack.service("probe").unwrap().id())?;
        std::io::stdin().read_exact(&mut [0])?;
        stack.down().await?;
        return Ok(());
    }
    let mut a = if mode == "compose-merge" {
        let base = dir.join("base.yml");
        let extra = dir.join("override.yml");
        fs::write(
            &base,
            FILE.replace("verified", "base")
                .replace("180", "0")
                .replace("nginx:alpine", "nginx:${TAG:?missing}"),
        )?;
        fs::write(
            &extra,
            r#"services:
  peer:
    command: [sleep, '${SECONDS_TO_WAIT:-180}']
    environment: {MODE: '$MODE'}
    volumes: ['cache:/shared']
  web:
    ports: ['${PORT}/tcp']
"#,
        )?;
        DockerCompose::with_auto_client(vec![base, extra])
            .await?
            .with_env("TAG", "alpine")
            .with_env_vars(
                [
                    ("MODE".into(), "verified".into()),
                    ("PORT".into(), "80".into()),
                ]
                .into(),
            )
            .with_project_name("same")
            .with_wait_for_service("web", WaitFor::message_on_stderr("start worker processes"))
    } else if mode == "compose-log-eof" {
        let file = FILE.replace(r#"ports: ["80"]"#, r#"command: ["echo", "fixture-output"]"#);
        project(dir, &file)
            .await?
            .with_wait_for_service("web", WaitFor::message_on_stdout("missing-marker"))
    } else {
        project(dir, FILE).await?
    };
    if mode == "compose-cancel" {
        tokio::select! {
            result = a.up() => anyhow::bail!("expected cancellation, got {result:?}"),
            _ = async { while !dir.join("cancel").exists() { tokio::time::sleep(Duration::from_millis(20)).await; } } => ()
        }
    } else if matches!(mode, "compose-fail" | "compose-log-eof") {
        if mode == "compose-fail" {
            a = a.with_wait_for_service("peer", WaitFor::healthcheck());
        }
        let err = a.up().await.unwrap_err();
        assert!(err.to_string().contains("service wait failed"));
        let diagnostics = format!("{err:?} {err}");
        assert!(!diagnostics.contains("missing-marker"));
        assert!(!diagnostics.contains("fixture-output"));
    }
    if !matches!(mode, "compose" | "compose-merge") {
        assert!(a.services().is_empty());
        assert!(a.up().await.unwrap_err().to_string().contains("closing"));
        fs::write(dir.join("settle"), "ready")?;
        std::io::stdin().read_exact(&mut [0])?;
        a.down().await?;
        return Ok(());
    }
    a.up().await?;
    assert!(a.up().await.is_err());
    let fixed = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let mut b = project(
        dir,
        &FILE.replace("\"80\"", &format!("\"127.0.0.1:{fixed}:80/tcp\"")),
    )
    .await?;
    b.up().await?;
    let mut ids = vec![];
    let mut retained = vec![];
    for stack in [&a, &b] {
        assert_eq!(stack.services().len(), 2);
        let web = stack.service("web").unwrap();
        let peer = stack.service("peer").unwrap();
        ids.extend([web.id().to_owned(), peer.id().to_owned()]);
        let port = web.get_host_port_ipv4(80.tcp()).await?;
        assert_ne!(port, 0);
        if ids.len() == 4 {
            assert_eq!(port, fixed);
        }
        assert!(peer.get_host_port_ipv4(80.tcp()).await.is_err());
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()?
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await?
            .error_for_status()?;
        web.exec(
            ExecCommand::new(["sh", "-c", "echo verified >/shared/data"])
                .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
        )
        .await?;
        let check = "grep -qx verified /shared/data; env | grep -qx MODE=verified; wget -T 5 -qO- http://web/ >/dev/null";
        retained.push(
            peer.exec(
                ExecCommand::new(["sh", "-ec", check])
                    .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
            )
            .await?,
        );
    }
    fs::write(dir.join("ids.tmp"), ids.join("\n"))?;
    fs::rename(dir.join("ids.tmp"), dir.join("ids"))?;
    std::io::stdin().read_exact(&mut [0])?;
    // Native cleanup was fixed before allocation, even with late Docker options.
    a.with_remove_volumes(false).with_remove_images(true);
    a.down().await?;
    fs::write(dir.join("down"), "done")?;
    std::io::stdin().read_exact(&mut [0])?;
    drop(b);
    std::io::stdin().read_exact(&mut [0])?;
    drop(retained);
    Ok(())
}

#[test]
#[ignore = "native Podman acceptance"]
fn isolated_projects() {
    check_isolation("compose");
}

#[test]
#[ignore = "native Podman acceptance"]
fn merged_projects() {
    check_isolation("compose-merge");
}

fn check_isolation(mode: &str) {
    let host = Host::new();
    let (trace, socket) = host.proxy(None);
    let mut child = host.launch(mode, &socket, "");
    let path = |name| host.dir.path().join(name);
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        path("ids").exists()
    });
    let read = |id: &str| {
        let c = host.inspect("containers", id).unwrap();
        host.session_identity(id, true, &c)
    };
    let ids: Vec<_> = fs::read_to_string(path("ids"))
        .unwrap()
        .lines()
        .map(read)
        .collect();
    assert_eq!(ids.len(), 4);
    for pair in ids.as_chunks::<2>().0 {
        assert_eq!(pair[0].session, pair[1].session);
        let web = host.inspect("containers", &pair[0].id).unwrap();
        assert_eq!(
            web["NetworkSettings"]["Ports"]["80/tcp"][0]["HostIp"],
            "127.0.0.1"
        );
    }
    assert_ne!(ids[0].session, ids[2].session);
    assert_ne!(ids[0].network, ids[2].network);
    assert_ne!(ids[0].volume, ids[2].volume);
    child.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        path("down").exists()
    });
    for id in &ids[..2] {
        assert!(host.inspect("containers", &id.id).is_none());
    }
    assert!(host.inspect("networks", &ids[0].network).is_none());
    assert!(host.inspect("volumes", &ids[0].volume).is_none());
    assert!(host
        .inspect("images", "docker.io/library/nginx:alpine")
        .is_some());
    for id in &ids[2..] {
        assert!(read(&id.id) == *id);
    }
    child.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
    for id in &ids {
        host.gone(id);
    }
    assert!(child.try_wait().unwrap().is_none());
    child.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert!(child.wait().unwrap().success());
    trace.check();
}

#[test]
#[ignore = "native Podman acceptance with local Podman CLI and health timers"]
fn waits_for_image_health() {
    use std::process::Command;

    let host = Host::new();
    let dir = host.dir.path();
    let tag = format!("fixture.invalid/{}:health", host.scope);
    assert!(host.inspect("images", &tag).is_none());
    fs::write(
        dir.join("Containerfile"),
        format!(
            "FROM docker.io/library/alpine:3.23\nLABEL {LABEL}={}\nUSER 65534:65534\n\
         HEALTHCHECK --interval=1s --retries=60 CMD test -f /tmp/ready\nCMD [\"sleep\",\"120\"]\n",
            host.scope
        ),
    )
    .unwrap();
    fs::write(
        dir.join("health.yml"),
        format!("services: {{probe: {{image: {tag}}}}}"),
    )
    .unwrap();
    // OCI image builds discard HEALTHCHECK. Use Docker image format for this fixture only.
    let podman = || {
        let mut cmd = Command::new("podman");
        cmd.env_remove("CONTAINER_HOST")
            .env_remove("CONTAINER_CONNECTION");
        cmd
    };
    assert!(podman()
        .args([
            "build",
            "--pull=never",
            "--layers=false",
            "--format=docker",
            "-t",
            &tag
        ])
        .arg(dir)
        .status()
        .unwrap()
        .success());
    let image = host.inspect("images", &tag).unwrap();
    assert_eq!(image["Labels"][LABEL], host.scope);
    assert_eq!(image["RepoTags"], json!([tag]));
    let (trace, socket) = host.proxy(None);
    let mut child = host.launch("compose-health", &socket, "");
    let ready = dir.join("ready");
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        !trace.started_or_deleted_containers().is_empty()
    });
    let id = trace.started_or_deleted_containers().pop_first().unwrap();
    let status = || host.inspect("containers", &id).unwrap()["State"]["Health"]["Status"].clone();
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        assert!(!ready.exists());
        trace.count(&format!("/containers/{id}/json")) >= 3
    });
    eprintln!(
        "image Healthcheck={}, Config.Healthcheck={}, State.Health.Status={}",
        image["Healthcheck"],
        image["Config"]["Healthcheck"],
        status()
    );
    assert_eq!(
        image["Healthcheck"]["Test"],
        json!(["CMD-SHELL", "test -f /tmp/ready"])
    );
    assert_eq!(
        host.inspect("containers", &id).unwrap()["Image"],
        image["Id"]
    );
    assert_eq!(status(), "starting");
    assert!(podman()
        .args(["exec", &id, "touch", "/tmp/ready"])
        .status()
        .unwrap()
        .success());
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        ready.exists()
    });
    assert_eq!(status(), "healthy");
    eprintln!("up returned: State.Health.Status={}", status());
    child.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(fs::read_to_string(ready).unwrap(), id);
    assert!(host.inspect("containers", &id).is_none());
    host.await_named_cleanup(&trace);
    trace.check();
    let current = host.inspect("images", &tag).unwrap();
    assert_eq!(current["Id"], image["Id"]);
    assert_eq!(current["RepoTags"], json!([tag]));
    host.delete(&format!("images/{}", image["Id"].as_str().unwrap()));
    assert!(host.inspect("images", &tag).is_none());
}

#[test]
#[ignore = "native Podman acceptance"]
fn failed_and_cancelled_projects() {
    for mode in ["compose-cancel", "compose-fail", "compose-log-eof"] {
        let host = Host::new();
        let (trace, socket) = host.proxy(None);
        let cancel = mode == "compose-cancel";
        *trace.pause.lock().unwrap() = cancel;
        let mut child = host.launch(mode, &socket, "");
        if cancel {
            eventually(|| {
                assert!(child.try_wait().unwrap().is_none());
                *trace.paused.lock().unwrap()
            });
            fs::write(host.dir.path().join("cancel"), "cancel").unwrap();
        }
        eventually(|| {
            assert!(child.try_wait().unwrap().is_none());
            host.dir.path().join("settle").exists()
        });
        *trace.pause.lock().unwrap() = false;
        if mode == "compose-log-eof" {
            assert_eq!(trace.count("/logs"), 1);
        }
        assert_eq!(trace.named_paths().len(), 2);
        host.await_named_cleanup(&trace);
        let ids = trace.started_or_deleted_containers();
        assert_eq!(ids.len(), if cancel { 1 } else { 2 });
        for id in ids {
            assert!(host.inspect("containers", &id).is_none());
        }
        child.stdin.take().unwrap().write_all(&[1]).unwrap();
        assert!(child.wait().unwrap().success());
        trace.check();
    }
}
