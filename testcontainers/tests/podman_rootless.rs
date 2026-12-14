//! Opt in with `cargo test -p testcontainers --test podman_rootless -- --ignored --nocapture`.
//! Requires a user-owned rootless Podman 5.4.2 socket and cached nginx:alpine and alpine:3.23.
#![cfg(target_os = "linux")]

#[cfg(feature = "docker-compose")]
#[path = "podman_support/compose.rs"]
mod native_compose;
mod podman_support;

use std::{
    env, fs,
    io::Read,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Child,
    time::Duration,
};

use podman_support::{command, eventually, Host, Identity, LABEL};
use serde_json::json;
use testcontainers::{
    core::{
        wait::ExitWaitStrategy, CmdWaitFor, ExecCommand, Healthcheck, IntoContainerPort, Mount,
        NetworkAttachment, WaitFor,
    },
    runners::{AsyncBuilder, AsyncRunner},
    GenericBuildableImage, GenericImage, ImageExt,
};

fn alpine() -> GenericImage {
    GenericImage::new("docker.io/library/alpine", "3.23")
}

#[test]
#[ignore = "native Podman acceptance"]
fn rejects_tcp() {
    assert!(command("unix")
        .env("CONTAINER_HOST", "tcp://127.0.0.1:1")
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
        .status()
        .unwrap()
        .success());
}

#[test]
fn docker_only_interfaces_reject_native_selection() {
    assert!(command("docker-apis")
        .env("CONTAINER_HOST", "unix:///nonexistent/podman.sock")
        .status()
        .unwrap()
        .success());
}

#[test]
#[ignore = "native Podman acceptance"]
fn explicit_provider_fails_closed() {
    let host = Host::new();
    let mut rootful = host.info.clone();
    rootful["host"]["security"]["rootless"] = json!(false);
    let mut old = host.info.clone();
    old["version"]["APIVersion"] = json!("2.0.0");
    old["version"]["Version"] = json!("2.0.0");
    for (reply, message) in [
        (rootful, "rootless"),
        (old, "5.4.2"),
        (json!({"DockerRootDir":"/var/lib/docker"}), "podman"),
    ] {
        let fake = Host::new();
        let (trace, socket) = fake.proxy(Some(reply));
        assert!(command(message)
            .env("CONTAINER_HOST", socket)
            .status()
            .unwrap()
            .success());
        trace.check();
        assert_eq!(trace.count("/create"), 0);
    }
    let guard = Host::new();
    let (fake, endpoint) = guard.proxy(Some(host.info.clone()));
    assert!(command("unsupported")
        .env("CONTAINER_HOST", endpoint)
        .status()
        .unwrap()
        .success());
    fake.check();
    assert_eq!(fake.count(""), fake.count("/info"));
    let (trace, endpoint) = host.proxy(None);
    for (bad, message) in [
        ("unix:///nonexistent/podman.sock", "podman"),
        ("unix://relative", "unix"),
        ("", "unix"),
    ] {
        assert!(command(message)
            .env("CONTAINER_HOST", bad)
            .env("XDG_RUNTIME_DIR", host.dir.path())
            .status()
            .unwrap()
            .success());
    }
    for provider in [None, Some("docker")] {
        let mut legacy = command("docker");
        legacy.env_remove("TESTCONTAINERS_PROVIDER");
        if let Some(value) = provider {
            legacy.env("TESTCONTAINERS_PROVIDER", value);
        }
        assert!(legacy
            .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
            .env("CONTAINER_HOST", &endpoint)
            .status()
            .unwrap()
            .success());
    }
    assert_eq!(trace.count(""), 0, "unexpected fallback");
    // The helper cannot be materialized. No managed create may be attempted.
    assert!(command("podman")
        .env("CONTAINER_HOST", endpoint)
        .env("TMPDIR", host.dir.path().join("missing"))
        .status()
        .unwrap()
        .success());
    trace.check();
    assert_eq!(trace.count("/create"), 0);
}

#[test]
#[ignore = "requires rootless Podman"]
fn cached_http_dns_mounts_and_exit() {
    let host = Host::new();
    let (trace, _) = host.proxy(None);
    for image in [
        "docker.io/library/nginx:alpine",
        "docker.io/library/alpine:3.23",
    ] {
        assert!(
            host.inspect("images", image).is_some(),
            "cache {image} first"
        );
    }
    // Deliberately omit CONTAINER_HOST to exercise XDG discovery.
    let mut child = host.launch("http", "", &host.scope);
    let identity = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ready(&host, &mut child, &host.scope)
    }));
    if identity.is_err() {
        drop(child.stdin.take());
        host.await_named_cleanup(&trace);
    }
    let identity = identity.unwrap();
    let status = child.wait().unwrap();
    host.gone(&identity);
    assert_eq!(trace.count("/networks/create"), 1);
    assert_eq!(trace.count("/volumes/create"), 1);
    host.absent(&host.scope);
    host.absent(&format!("{}-peer", host.scope));
    assert!(status.success());
    trace.check();
    assert_eq!(trace.count("/images/pull"), 0);
    for route in [
        "/logs",
        "/exec",
        "/start",
        "/stop",
        "/containers/create",
        "/networks/create",
        "/volumes/create",
    ] {
        assert!(trace.count(route) > 0, "missing {route}");
    }
}

async fn http(name: &str, dir: &Path) -> anyhow::Result<()> {
    fs::write(dir.join("index.html"), name)?;
    let network = NetworkAttachment::managed();
    let volume = Mount::managed_volume("/shared");
    let server = GenericImage::new("docker.io/library/nginx", "alpine")
        .with_exposed_port(80.tcp())
        .with_wait_for(WaitFor::message_on_stderr("start worker processes"))
        .with_network(network.clone().with_alias("web"))
        .with_startup_timeout(Duration::from_secs(180))
        .with_mount(Mount::bind_mount(
            dir.join("index.html").display().to_string(),
            "/usr/share/nginx/html/index.html",
        ))
        .with_mount(volume.clone())
        .with_health_check(
            Healthcheck::cmd_shell("true")
                .with_interval(Duration::from_secs(1))
                .with_timeout(Duration::from_secs(5))
                .with_retries(3),
        )
        .with_ready_conditions(vec![WaitFor::healthcheck()])
        .with_container_name(name)
        .with_label(LABEL, name)
        .start()
        .await?;
    server.pause().await?;
    server.unpause().await?;
    assert!(server.is_running().await?);
    assert_eq!(server.exit_code().await?, None);
    let port = server.get_host_port_ipv4(80.tcp()).await?;
    assert_ne!(port, 0);
    let url = format!("http://{}:{port}/", server.get_host().await?);
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?
        .get(&url)
        .send()
        .await?;
    assert_eq!(
        response.error_for_status()?.bytes().await?.as_ref(),
        name.as_bytes()
    );
    eprintln!("{url}: verified bind-mounted body {name}");
    let mut result = server
        .exec(
            ExecCommand::new([
                "sh",
                "-c",
                "printf written >/shared/data; printf out; printf err >&2; exit 17",
            ])
            .with_cmd_ready_condition(CmdWaitFor::exit_code(17)),
        )
        .await?;
    assert_eq!(result.stdout_to_vec().await?, b"out");
    assert_eq!(result.stderr_to_vec().await?, b"err");
    assert_eq!(result.exit_code().await?, Some(17));
    let peer = alpine()
        .with_wait_for(WaitFor::message_on_stdout(name))
        .with_wait_for(WaitFor::exit(ExitWaitStrategy::new().with_exit_code(23)))
        .with_network(network)
        .with_startup_timeout(Duration::from_secs(180))
        .with_mount(volume)
        .with_container_name(format!("{name}-peer"))
        .with_label(LABEL, name)
        .with_cmd([
            "sh",
            "-ec",
            "test \"$(cat /shared/data)\" = written; wget -T 5 -qO- http://web/; exit 23",
        ])
        .start()
        .await?;
    assert_eq!(peer.exit_code().await?, Some(23));
    assert_eq!(peer.stdout_to_vec().await?, name.as_bytes());
    peer.rm().await?;
    assert!(String::from_utf8(server.stdout_to_vec().await?)?.contains("GET / HTTP"));
    assert!(String::from_utf8(server.stderr_to_vec().await?)?.contains("start worker processes"));
    fs::write(dir.join(name), server.id())?;
    let _ = std::io::stdin().read(&mut [0])?;
    server.stop().await?;
    assert!(!server.is_running().await?);
    server.rm().await?;
    Ok(())
}

// Use a second DNS name for Docker Hub, not a second registry. Never evict the
// stock image to manufacture a miss. Untag only the newly pulled reference.
const HUB_ALIAS: &str = "registry-1.docker.io/library/alpine";

#[test]
#[ignore = "requires rootless Podman and Docker Hub connectivity"]
fn uncached_image_alias() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    let stock = "docker.io/library/alpine:3.23";
    let id = host.inspect("images", stock).unwrap()["Id"].clone();
    let alias = format!("{HUB_ALIAS}:3.23");
    assert!(
        host.inspect("images", &alias).is_none(),
        "refusing to alter a preexisting alias: {alias}"
    );
    let status = host.launch("pull", &endpoint, &host.scope).wait().unwrap();
    trace.check();
    assert_eq!(trace.count("/images/pull"), 1);
    let pulled = host.inspect("images", &alias).unwrap();
    assert_eq!(
        pulled["Id"], id,
        "refresh the stock Alpine cache before rerunning"
    );
    let tags = pulled["RepoTags"].as_array().unwrap();
    assert!(tags.contains(&json!(stock)) && tags.contains(&json!(alias)));
    host.untag(id.as_str().unwrap(), HUB_ALIAS, "3.23");
    assert!(host.inspect("images", &alias).is_none());
    assert_eq!(host.inspect("images", stock).unwrap()["Id"], id);
    eprintln!("{alias}: 404 after untag, stock {stock} preserved as {id}");
    assert!(status.success());
    host.absent(&host.scope);
}

#[test]
#[ignore = "requires rootless Podman"]
fn copy_and_build() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    let tag = format!("localhost/{}:fixture", host.scope);
    assert!(host.inspect("images", &tag).is_none());
    let mut child = host.launch("build", &endpoint, &host.scope);
    let status = child.wait().unwrap();
    host.absent(&host.scope);
    if let Some(image) = host.inspect("images", &tag) {
        assert_eq!(image["Labels"][LABEL], host.scope);
        assert_eq!(image["RepoTags"], json!([tag]));
        host.delete(&format!("images/{}", image["Id"].as_str().unwrap()));
        assert!(host.inspect("images", &tag).is_none());
    }
    assert!(status.success());
    trace.check();
    assert!(trace.count("/build") > 0);
    assert!(trace.count("/archive") >= 2);
}

async fn build(name: &str) -> anyhow::Result<()> {
    let image = GenericBuildableImage::new(format!("localhost/{name}"), "fixture")
        .with_dockerfile_string(format!(
            "FROM docker.io/library/alpine:3.23\nLABEL {LABEL}={name}\nCOPY marker /marker\n"
        ))
        .with_data(name.as_bytes().to_vec(), "marker")
        .build_image()
        .await?;
    let c = image
        .with_wait_for(WaitFor::message_on_stdout("ready"))
        .with_copy_to("/tmp/input", b"copied".to_vec())
        .with_cmd([
            "sh",
            "-ec",
            "cat /marker /tmp/input >/tmp/output; echo ready; exec sleep 120",
        ])
        .with_container_name(name)
        .with_label(LABEL, name)
        .start()
        .await?;
    let mut output = Vec::new();
    c.copy_file_from("/tmp/output", &mut output).await?;
    assert_eq!(output, format!("{name}copied").as_bytes());
    c.rm().await?;
    Ok(())
}

#[cfg(feature = "blocking")]
#[test]
#[ignore = "requires rootless Podman"]
fn blocking_runner() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    assert!(host
        .launch("sync", &endpoint, &host.scope)
        .wait()
        .unwrap()
        .success());
    trace.check();
    host.absent(&host.scope);
}

#[test]
#[ignore = "requires rootless Podman and cached nginx:alpine"]
fn published_ports_are_loopback_only() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    for mode in ["image-port", "mapped-port"] {
        let name = format!("{}-{mode}", host.scope);
        let mut child = host.launch(mode, &endpoint, &name);
        let marker = host.dir.path().join(&name);
        eventually(|| {
            assert!(child.try_wait().unwrap().is_none(), "fixture exited early");
            marker.metadata().is_ok_and(|m| m.len() == 64)
        });
        let inspect = host.inspect("containers", &name).unwrap();
        let status = child.wait().unwrap();
        host.absent(&name);
        assert!(status.success());
        assert_eq!(inspect["Id"], fs::read_to_string(marker).unwrap());
        let ports = &inspect["NetworkSettings"]["Ports"]["80/tcp"];
        eprintln!("{mode}: {ports}");
        assert_eq!(ports.as_array().unwrap().len(), 1);
        assert_eq!(ports[0]["HostIp"], "127.0.0.1");
        assert_ne!(ports[0]["HostPort"], "0");
    }
    trace.check();
}

#[cfg(feature = "reusable-containers")]
#[test]
#[ignore = "requires rootless Podman and cached alpine:3.23"]
fn native_reuse_scopes() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    for mode in ["reuse-always", "reuse-session", "reuse-keep"] {
        let name = format!("{}-{mode}", host.scope);
        assert!(host.inspect("containers", &name).is_none());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let status = if mode == "reuse-keep" {
                command(mode)
                    .env("TESTCONTAINERS_COMMAND", "keep")
                    .env("CONTAINER_HOST", &endpoint)
                    .env("TC_NATIVE_NAME", &name)
                    .status()
                    .unwrap()
            } else {
                host.launch(mode, &endpoint, &name).wait().unwrap()
            };
            assert!(status.success());
            let id = host.inspect("containers", &name).unwrap()["Id"].clone();
            assert!(host
                .launch("adopt", &endpoint, &name)
                .wait()
                .unwrap()
                .success());
            if mode != "reuse-always" {
                assert_eq!(host.inspect("containers", &name).unwrap()["Id"], id);
            } else {
                assert!(host.inspect("containers", &name).is_none());
            }
        }));
        if let Some(raw) = host.inspect("containers", &name) {
            assert_eq!(raw["Config"]["Labels"][LABEL], name);
            let id = raw["Id"].as_str().unwrap();
            assert_eq!(id.len(), 64);
            host.delete(&format!("containers/{id}?force=true&timeout=1"));
        }
        host.absent(&name);
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }
    trace.check();
}

async fn hold(name: &str, dir: &Path) -> anyhow::Result<()> {
    let external = env::var("TC_NATIVE_SCOPE")?;
    let c = alpine()
        .with_wait_for(WaitFor::message_on_stdout("ready"))
        .with_network(NetworkAttachment::managed())
        .add_network(&external)
        .with_mount(Mount::managed_volume("/managed"))
        .with_mount(Mount::volume_mount(&external, "/external"))
        .with_label(LABEL, &external)
        .with_cmd(["sh", "-c", "echo ready; exec sleep 300"])
        .start()
        .await?;
    fs::write(dir.join(name), c.id())?;
    // EOF is cooperative teardown for the surviving sibling, including on panic.
    let _ = std::io::stdin().read(&mut [0])?;
    c.rm().await?;
    Ok(())
}

fn ready(host: &Host, child: &mut Child, name: &str) -> Identity {
    let marker = host.dir.path().join(name);
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none(), "fixture exited early");
        marker.metadata().is_ok_and(|m| m.len() == 64)
    });
    host.identity(&fs::read_to_string(marker).unwrap(), true)
}

fn crash(mut child: Child) {
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    eprintln!("owned fixture {} exited via SIGKILL", child.id());
}

#[test]
fn managed_attachments_reject_retention_and_docker_before_connecting() {
    for (provider, mode, action) in [
        ("docker", "managed-invalid", "remove"),
        ("podman", "managed-invalid", "keep"),
        #[cfg(feature = "reusable-containers")]
        ("podman", "managed-reuse", "remove"),
    ] {
        assert!(command(mode)
            .env("TESTCONTAINERS_PROVIDER", provider)
            .env("TESTCONTAINERS_COMMAND", action)
            .env("CONTAINER_HOST", "unix:///nonexistent/podman.sock")
            .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
            .status()
            .unwrap()
            .success());
    }
}

#[test]
#[ignore = "requires rootless Podman"]
fn explicitly_missing_names_stay_caller_owned() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    host.absent(&host.scope);
    let status = host
        .launch("explicit", &endpoint, &host.scope)
        .wait()
        .unwrap();
    eventually(|| host.inspect("containers", &host.scope).is_none());
    host.remove_explicit(&trace);
    trace.check();
    host.absent(&host.scope);
    assert!(status.success());
}

#[test]
#[ignore = "requires rootless Podman"]
fn libpod_duplicate_status() {
    let host = Host::new();
    host.create_external();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.duplicate_status()));
    host.check_external(true);
    result.unwrap();
}

#[test]
#[ignore = "requires rootless Podman; SIGKILLs only the spawned probes"]
fn cleanup_on_crash_and_lost_create_reply() {
    let host = Host::new();
    let (trace, endpoint) = host.proxy(None);
    host.create_external();
    // Keep the proxy alive while dropped fixture pipes signal EOF, including
    // when an assertion fails during the concurrent ownership checks.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_crash_probes(&host, &endpoint, &trace);
    }));
    *trace.pause.lock().unwrap() = false;
    if outcome.is_err() {
        host.await_named_cleanup(&trace);
    }
    host.check_external(true);
    if let Err(error) = outcome {
        std::panic::resume_unwind(error);
    }
    trace.check();
}

fn run_crash_probes(host: &Host, endpoint: &str, trace: &podman_support::Trace) {
    let live_name = format!("{}-live", host.scope);
    let mut sibling = host.launch("hold", endpoint, &live_name);
    let victim = format!("{}-victim", host.scope);
    let mut child = host.launch("hold", endpoint, &victim);
    let live_id = ready(host, &mut sibling, &live_name);
    let victim_id = ready(host, &mut child, &victim);
    assert!(live_id.session != victim_id.session);
    assert_ne!(live_id.network, victim_id.network);
    assert_ne!(live_id.volume, victim_id.volume);
    assert_ne!(live_id.id, victim_id.id);
    crash(child);
    host.gone(&victim_id);
    assert!(host.identity(&live_id.id, true) == live_id);
    host.check_external(false);

    // Podman has committed the create, but the SDK has not seen its ID yet.
    *trace.pause.lock().unwrap() = true;
    let pending = format!("{}-pending", host.scope);
    let mut child = host.launch("hold", endpoint, &pending);
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        *trace.paused.lock().unwrap()
    });
    let pending_id = host.pending(&live_id);
    assert!(pending_id.session != live_id.session);
    crash(child);
    *trace.pause.lock().unwrap() = false;
    host.gone(&pending_id);
    assert!(host.identity(&live_id.id, true) == live_id);
    host.check_external(false);
    assert!(sibling.try_wait().unwrap().is_none());
    drop(sibling.stdin.take());
    assert!(sibling.wait().unwrap().success());
    host.gone(&live_id);
}

// A fresh process per consumer keeps discovery and singleton clients independent.
#[test]
#[ignore = "subprocess entry point"]
fn fixture() -> anyhow::Result<()> {
    let Ok(mode) = env::var("TC_NATIVE_CHILD") else {
        return Ok(());
    };
    let name = env::var("TC_NATIVE_NAME").unwrap_or_default();
    let dir = PathBuf::from(env::var_os("TC_NATIVE_DIR").unwrap_or_default());
    #[cfg(feature = "blocking")]
    if mode == "sync" {
        let request = alpine()
            .with_container_name(&name)
            .with_label(LABEL, &name)
            .with_cmd(["sleep", "120"]);
        let c = testcontainers::runners::SyncRunner::start(request)?;
        assert!(c.is_running()?);
        c.rm()?;
        return Ok(());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match mode.as_str() {
                "docker-apis" => {
                    let err = testcontainers::core::client::docker_client_instance()
                        .await
                        .expect_err("raw Docker client must not escape native selection");
                    assert!(err.to_string().to_lowercase().contains("podman"), "{err}");
                    #[cfg(feature = "docker-compose")]
                    {
                        use testcontainers::compose::DockerCompose;
                        native_compose::preflight().await?;
                        let err = DockerCompose::with_containerised_client(&["unused.yml"])
                            .await
                            .map(|_| ())
                            .expect_err("containerised Compose must reject native selection");
                        assert!(err.to_string().to_lowercase().contains("podman"), "{err}");
                        let mut local = DockerCompose::with_local_client(&["unused.yml"]);
                        for result in [local.up().await, local.down().await] {
                            let err = result.expect_err("local Compose must not run Docker");
                            assert!(err.to_string().to_lowercase().contains("podman"), "{err}");
                        }
                    }
                }
                "unsupported" => {
                    for request in [
                        alpine().with_platform("linux/amd64"),
                        alpine().with_userns_mode("host"),
                        alpine().with_label("org.testcontainers.rust.podman.session", "forged"),
                        alpine().with_label("org.testcontainers.rust.podman.reuse", "always"),
                        alpine().with_label("org.testcontainers.rust.podman.image", "forged"),
                        alpine().with_label("org.testcontainers.session-id", "forged"),
                        alpine().with_mount(Mount::bind_mount("relative", "/absolute")),
                        alpine().with_mount(Mount::volume_mount("../invalid", "/data")),
                        alpine().with_mount(Mount::volume_mount("volume", "relative")),
                    ] {
                        let error = request
                            .start()
                            .await
                            .expect_err("unsupported options must fail closed");
                        assert!(
                            error.to_string().to_lowercase().contains("unsupported"),
                            "{error}"
                        );
                    }
                }
                #[cfg(feature = "docker-compose")]
                "compose-init" => native_compose::initialization_error(&dir, &name).await?,
                #[cfg(feature = "docker-compose")]
                "compose-interpolation" => native_compose::interpolation().await?,
                #[cfg(feature = "docker-compose")]
                "resources-preflight"
                | "resources-down"
                | "resources-drop"
                | "resources-fail"
                | "resources-cancel" => native_compose::resources(&dir, &mode).await?,
                #[cfg(feature = "docker-compose")]
                "compose-build" | "compose-build-cancel" | "compose-build-kill" => {
                    native_compose::builds(&dir, &mode, &name).await?
                }
                #[cfg(feature = "docker-compose")]
                "compose" | "compose-cancel" | "compose-fail" | "compose-health"
                | "compose-log-eof" | "compose-merge" => native_compose::run(&dir, &mode).await?,
                "http" => http(&name, &dir).await?,
                "build" => build(&name).await?,
                "pull" => {
                    let c = GenericImage::new(HUB_ALIAS, "3.23")
                        .with_wait_for(WaitFor::exit(ExitWaitStrategy::new().with_exit_code(0)))
                        .with_cmd(["true"])
                        .with_container_name(&name)
                        .with_label(LABEL, &name)
                        .start()
                        .await?;
                    c.rm().await?;
                }
                "image-port" | "mapped-port" => {
                    let mut request = GenericImage::new("docker.io/library/nginx", "alpine")
                        .with_label(LABEL, &name)
                        .with_container_name(&name);
                    if mode == "mapped-port" {
                        request = request.with_mapped_port(0, 80.tcp());
                    }
                    let c = request.start().await?;
                    assert_ne!(c.get_host_port_ipv4(80.tcp()).await?, 0);
                    fs::write(dir.join(&name), c.id())?;
                    let _ = std::io::stdin().read(&mut [0])?;
                    c.rm().await?;
                }
                #[cfg(feature = "reusable-containers")]
                "reuse-always" | "reuse-session" | "reuse-keep" | "adopt" => {
                    use testcontainers::ReuseDirective::{Always, CurrentSession, Never};
                    let request = |scope| {
                        alpine()
                            .with_container_name(&name)
                            .with_label(LABEL, &name)
                            .with_cmd(["sleep", "120"])
                            .with_reuse(scope)
                    };
                    if mode == "reuse-keep" {
                        request(Never).start().await?;
                    } else if mode == "adopt" && !name.ends_with("reuse-always") {
                        for scope in [CurrentSession, Always] {
                            assert!(
                                request(scope).start().await.is_err(),
                                "incompatible scope must cause name conflict, not adoption"
                            );
                        }
                    } else {
                        let scope = if mode == "reuse-session" {
                            CurrentSession
                        } else {
                            Always
                        };
                        let c = request(scope).start().await?;
                        if mode == "adopt" {
                            assert_eq!(fs::read_to_string(dir.join(&name))?, c.id());
                            c.rm().await?;
                        } else {
                            assert_eq!(request(scope).start().await?.id(), c.id());
                            fs::write(dir.join(&name), c.id())?;
                        }
                    }
                }
                "explicit" => {
                    let c = alpine()
                        .with_container_name(&name)
                        .with_label(LABEL, &name)
                        .with_network(&name)
                        .with_mount(Mount::volume_mount(&name, "/explicit"))
                        .with_cmd(["sleep", "120"])
                        .start()
                        .await?;
                    c.rm().await?;
                }
                "managed-invalid" | "managed-reuse" => {
                    for req in [
                        alpine().with_network(NetworkAttachment::managed()),
                        alpine().with_mount(Mount::managed_volume("/data")),
                    ] {
                        #[cfg(feature = "reusable-containers")]
                        let req = if mode == "managed-reuse" {
                            req.with_reuse(testcontainers::ReuseDirective::Always)
                        } else {
                            req
                        };
                        assert!(req
                            .start()
                            .await
                            .unwrap_err()
                            .to_string()
                            .contains("managed attachments"));
                    }
                }
                "hold" => hold(&name, &dir).await?,
                expected => {
                    let error = alpine()
                        .start()
                        .await
                        .expect_err("invalid provider endpoint must fail closed");
                    assert!(
                        error.to_string().to_lowercase().contains(expected),
                        "{error}"
                    );
                }
            }
            Ok(())
        })
}
