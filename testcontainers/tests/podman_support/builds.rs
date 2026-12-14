use super::*;

const BASE: &str = "docker.io/library/nginx:alpine";
const IMAGE_SESSION: &str = "org.testcontainers.rust.podman.build-session";
const MARKER: &str = "org.testcontainers.rust.podman.build";

pub(crate) async fn builds(dir: &Path, mode: &str, external: &str) -> anyhow::Result<()> {
    let context = dir.join("app");
    fs::create_dir(&context)?;
    fs::write(
        context.join("Dockerfile"),
        format!("FROM {BASE}\nCOPY index.html /usr/share/nginx/html/index.html\n"),
    )?;
    fs::write(context.join("index.html"), "native build fixture")?;
    fs::write(context.join(".dockerignore"), "ignored\n")?;
    fs::write(context.join("ignored"), "not sent")?;
    let file = format!(
        r#"services:
  web:
    build: ./app
    ports: ['80']
    volumes: ['cache:/shared', 'control:/control:ro']
  peer:
    image: {BASE}
    command: [sleep, '180']
    volumes: ['cache:/shared']
    depends_on: [web]
volumes:
  cache: {{}}
  control: {{external: true, name: {external}}}
"#
    );
    let mut a = project(dir, &file).await?;
    if mode != "compose-build" {
        tokio::select! {
            result = a.up() => anyhow::bail!("expected cancellation, got {result:?}"),
            _ = async { while !dir.join("cancel").exists() { tokio::time::sleep(Duration::from_millis(20)).await; } } => ()
        }
        assert!(a.services().is_empty());
        fs::write(dir.join("cancelled"), "ready")?;
        return Ok(a.down().await?);
    }
    let second = dir.join("second.yml");
    fs::write(
        &second,
        file.replace(
            "build: ./app",
            "build: {context: app, dockerfile: Dockerfile}",
        ),
    )?;
    let mut b = DockerCompose::with_auto_client(vec![second])
        .await?
        .with_build(true)
        .with_project_name("same")
        .with_wait_for_service("web", WaitFor::message_on_stderr("start worker processes"));
    tokio::try_join!(a.up(), b.up())?;
    let mut ids = vec![];
    for stack in [&a, &b] {
        let web = stack.service("web").unwrap();
        let peer = stack.service("peer").unwrap();
        ids.extend([web.id().to_owned(), peer.id().to_owned()]);
        let port = web.get_host_port_ipv4(80.tcp()).await?;
        let body = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()?
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        assert_eq!(&body[..], b"native build fixture");
        peer.exec(
            ExecCommand::new([
                "sh",
                "-ec",
                "wget -T 5 -qO- http://web/ | grep -qx 'native build fixture'",
            ])
            .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
        )
        .await?;
    }
    fs::write(dir.join("tmp"), ids.join("\n"))?;
    fs::rename(dir.join("tmp"), dir.join("ids"))?;
    std::io::stdin().read_exact(&mut [0])?;
    a.down().await?;
    fs::write(dir.join("down"), "ready")?;
    std::io::stdin().read_exact(&mut [0])?;
    drop(b);
    Ok(())
}

#[test]
#[ignore = "rootless Libpod 5.4.2 with cached nginx:alpine"]
fn concurrent_private_builds() {
    let host = Host::new();
    let base = host.inspect("images", BASE).unwrap();
    host.create_external();
    let control = host.inspect("volumes", &host.scope).unwrap();
    let (trace, socket) = host.proxy(None);
    let mut child = host.launch("compose-build", &socket, &host.scope);
    let path = |name| host.dir.path().join(name);
    eventually(|| {
        assert!(child.try_wait().unwrap().is_none());
        path("ids").exists()
    });
    let mut images = vec![];
    let ids: Vec<_> = fs::read_to_string(path("ids"))
        .unwrap()
        .lines()
        .map(|id| {
            let c = host.inspect("containers", id).unwrap();
            let item = host.session_identity(id, true, &c);
            if c["Image"] != base["Id"] {
                let id = c["Image"].as_str().unwrap();
                let image = host.inspect("images", id).unwrap();
                assert_eq!(image["Id"], id);
                let tag = image["RepoTags"][0].as_str().unwrap();
                assert_eq!(image["RepoTags"], json!([tag]));
                assert!(trace.build_tags.lock().unwrap().iter().any(|t| t == tag));
                assert_eq!(image["Labels"][IMAGE_SESSION], item.session);
                assert_eq!(image["Labels"][MARKER].as_str().unwrap().len(), 64);
                images.push((id.to_owned(), tag.to_owned()));
            }
            item
        })
        .collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(images.len(), 2);
    assert_ne!(ids[0].session, ids[2].session);
    assert_ne!(images[0].0, images[1].0);
    assert_ne!(images[0].1, images[1].1);
    assert_eq!(trace.count("/build"), 2);
    for (i, (id, tag)) in images.iter().enumerate() {
        child.stdin.as_mut().unwrap().write_all(&[1]).unwrap();
        if i == 0 {
            eventually(|| {
                assert!(child.try_wait().unwrap().is_none());
                path("down").exists()
            });
            assert_eq!(
                host.inspect("images", &images[1].1).unwrap()["Id"],
                images[1].0
            );
        } else {
            assert!(child.wait().unwrap().success());
        }
        for item in &ids[i * 2..i * 2 + 2] {
            host.gone(item);
        }
        eventually(|| trace.count(&format!("/images/{tag}/exists")) == 2);
        assert_eq!(trace.count(&format!("/images/{id}/exists")), 1);
        assert!(host.inspect("images", id).is_none() && host.inspect("images", tag).is_none());
        assert_eq!(trace.removed_images.lock().unwrap()[i], *id);
    }
    assert_eq!(trace.count("/images/remove"), 2);
    assert_eq!(
        host.inspect("volumes", &host.scope).unwrap()["CreatedAt"],
        control["CreatedAt"]
    );
    trace.check();
    assert_eq!(host.inspect("images", BASE).unwrap()["Id"], base["Id"]);
    host.check_external(true);
}

#[test]
#[ignore = "rootless Libpod 5.4.2 with cached nginx:alpine"]
fn accepted_build_survives_owner_loss() {
    for mode in ["compose-build-cancel", "compose-build-kill"] {
        let host = Host::new();
        let base = host.inspect("images", BASE).unwrap();
        host.create_external();
        let (trace, socket) = host.proxy(None);
        *trace.pause_build.lock().unwrap() = true;
        let mut child = host.launch(mode, &socket, &host.scope);
        eventually(|| {
            assert!(child.try_wait().unwrap().is_none());
            *trace.paused.lock().unwrap()
        });
        let tag = trace.build_tags.lock().unwrap()[0].clone();
        eventually(|| host.inspect("images", &tag).is_some());
        let image = host.inspect("images", &tag).unwrap();
        let id = image["Id"].as_str().unwrap();
        assert_eq!(image["Labels"][MARKER].as_str().unwrap().len(), 64);
        if mode == "compose-build-kill" {
            child.kill().unwrap();
            assert!(!child.wait().unwrap().success());
        } else {
            fs::write(host.dir.path().join("cancel"), "stop").unwrap();
            eventually(|| host.dir.path().join("cancelled").exists());
        }
        *trace.pause_build.lock().unwrap() = false;
        if mode == "compose-build-cancel" {
            assert!(child.wait().unwrap().success());
        }
        eventually(|| trace.count(&format!("/images/{tag}/exists")) == 2);
        assert_eq!(trace.count(&format!("/images/{id}/exists")), 1);
        assert!(host.inspect("images", id).is_none() && host.inspect("images", &tag).is_none());
        assert_eq!(trace.removed_images.lock().unwrap().as_slice(), [id]);
        assert_eq!(trace.count("/containers/create"), 0);
        assert_eq!(trace.count("/build"), 1);
        trace.check();
        assert_eq!(host.inspect("images", BASE).unwrap()["Id"], base["Id"]);
        host.check_external(true);
    }
}
