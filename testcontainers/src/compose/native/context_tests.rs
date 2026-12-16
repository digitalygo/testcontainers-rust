use std::{
    collections::HashMap,
    fs,
    io::Read,
    os::unix::{fs::symlink, net::UnixListener},
};

use super::{document, read_plan};

#[test]
fn build_syntax_and_merge() {
    let parse =
        |spec: &str| document::parse(&[format!("services: {{app: {{{spec}}}}}")], &HashMap::new());
    for spec in [
        "build: .",
        "build: ./app",
        "build: {context: ., dockerfile: recipes/web}",
    ] {
        assert!(parse(spec).is_some());
    }
    for spec in [
        "build: []",
        "build: ../app",
        "build: /tmp",
        "build: https://example.org",
        "build: git@example.org:repo",
        "build: ./dir/../app",
        "build: {context: . , dockerfile: ../Dockerfile}",
        "build: {context: ., dockerfile: -invalid.in}",
        "build: {dockerfile: Dockerfile}",
        "build: {context: ., args: {}}",
        "build: {context: ., target: app}",
        "build: {context: ., secrets: []}",
        "build: {context: ., dockerfile_inline: FROM}",
        "image: docker.io/library/alpine:latest, build: .",
        "build: ., image: docker.io/library/alpine:latest",
    ] {
        assert!(parse(spec).is_none(), "{spec}");
    }
    let first = "services: {app: {build: .}}".to_string();
    for spec in ["image: docker.io/library/alpine:latest", "build: app"] {
        assert!(document::parse(
            &[first.clone(), format!("services: {{app: {{{spec}}}}}")],
            &HashMap::new()
        )
        .is_none());
    }
}

#[tokio::test]
async fn bounded_build_snapshot_relative_to_first_file() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let root = dir.join("app");
    fs::create_dir_all(root.join("nested"))?;
    fs::create_dir(dir.join("extra"))?;
    fs::write(dir.join("base"), "services: {app: {command: [echo]}}")?;
    let paths = [dir.join("base"), dir.join("extra/override")];
    let vars = HashMap::from([("DIR".into(), "app".into())]);
    let plan = || read_plan(&paths, &vars);
    fs::write(&paths[1], "services: {app: {build: './${DIR}'}}")?;
    assert!(plan().await.is_err());
    fs::write(root.join("Dockerfile"), "FROM scratch")?;
    fs::write(root.join("nested/data"), "sample")?;
    fs::write(root.join("secret"), "not-in-tar")?;
    fs::create_dir(root.join("hidden"))?;
    symlink(dir, root.join("hidden/link"))?;
    let ignore = root.join(".dockerignore");
    fs::write(&ignore, "# private\n\nsecret\nhidden\n")?;
    let snapshot = plan().await?.remove(0).build.unwrap().frame;
    let mut tar = tar::Archive::new(snapshot.strip_prefix(b"Dockerfile\n").unwrap());
    let mut names = vec![];
    for item in tar.entries()? {
        let mut item = item?;
        let mut data = String::new();
        item.read_to_string(&mut data)?;
        assert_ne!(data, "not-in-tar");
        names.push(item.path()?.to_str().unwrap().to_owned());
    }
    names.sort();
    assert_eq!(
        names,
        [".dockerignore", "Dockerfile", "nested", "nested/data"]
    );
    fs::write(
        &paths[1],
        "services: {app: {build: {context: app, dockerfile: nested/data}}}",
    )?;
    let other = root.join(".containerignore");
    fs::write(&other, "hidden\nsecret\n")?;
    assert!(plan().await.is_err());
    fs::remove_file(&ignore)?;
    assert!(plan().await?[0]
        .build
        .as_ref()
        .unwrap()
        .frame
        .starts_with(b"nested/data\n"));
    fs::write(root.join("nested/data.dockerignore"), "")?;
    assert!(plan().await.is_err());
    fs::remove_file(root.join("nested/data.dockerignore"))?;
    fs::remove_dir_all(root.join("hidden"))?;
    for rule in [
        "*",
        "!data",
        "/secret",
        "secret/",
        "../secret",
        "secret ",
        "hidden\nnested",
        "hidden\nnested/data",
        "hidden\n.containerignore",
    ] {
        fs::write(&other, rule)?;
        assert!(plan().await.is_err(), "{rule}");
    }
    fs::write(&other, "x".repeat(16385))?;
    assert!(plan().await.is_err());
    Ok(())
}

#[tokio::test]
async fn rejects_links_special_files_and_limits() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let root = dir.join("app");
    let paths = [dir.join("project")];
    fs::write(&paths[0], "services: {app: {build: app}}")?;
    let vars = HashMap::new();
    let plan = || read_plan(&paths, &vars);
    symlink(dir, &root)?;
    assert!(plan().await.is_err());
    fs::remove_file(&root)?;
    fs::create_dir(&root)?;
    fs::write(root.join("Dockerfile"), "FROM scratch")?;
    let entry = root.join("sensitive-name");
    symlink(&paths[0], &entry)?;
    let err = plan().await.err().unwrap();
    assert!(!format!("{err:?}").contains("sensitive-name"));
    fs::remove_file(&entry)?;
    fs::hard_link(root.join("Dockerfile"), &entry)?;
    assert!(plan().await.is_err());
    fs::remove_file(&entry)?;
    let _socket = UnixListener::bind(&entry)?;
    assert!(plan().await.is_err());
    fs::remove_file(&entry)?;
    fs::create_dir_all(root.join("d/".repeat(13)))?;
    assert!(plan().await.is_err());
    fs::remove_dir_all(root.join("d"))?;
    fs::File::create(&entry)?.set_len((4 << 20) + 1)?;
    assert!(plan().await.is_err());
    fs::File::create(&entry)?.set_len(4 << 20)?;
    fs::File::create(root.join("more"))?.set_len(4 << 20)?;
    assert!(plan().await.is_err());
    fs::remove_file(root.join("more"))?;
    fs::remove_file(&entry)?;
    for n in 0..512 {
        fs::write(root.join(n.to_string()), "")?;
    }
    assert!(plan().await.is_err());
    Ok(())
}
