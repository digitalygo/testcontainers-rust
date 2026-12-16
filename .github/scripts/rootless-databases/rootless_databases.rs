use std::{env, process::Command};

use testcontainers::{core::{IntoContainerPort, Mount}, runners::AsyncRunner, GenericImage, ImageExt};

#[tokio::test]
async fn external_db_smoke() {
    let kind = env::var("TC_DB_KIND").unwrap();
    let port: u16 = env::var("TC_DB_PORT").unwrap().parse().unwrap();
    let image = env::var("TC_DB_IMAGE").unwrap();
    let (repo, tag) = image.rsplit_once(':').unwrap();
    let secret = env::var("TC_DB_SECRET").unwrap();
    let data_dir = match kind.as_str() {
        "redis" => "/data",
        "postgres" => "/var/lib/postgresql/data",
        _ => panic!("unsupported database"),
    };
    let image = GenericImage::new(repo, tag)
        .with_exposed_port(port.tcp())
        .with_container_name(env::var("TC_DB_NAME").unwrap())
        .with_mount(Mount::managed_volume(data_dir));
    let image = if kind == "redis" {
        image.with_cmd(["redis-server", "--requirepass", secret.as_str()])
    } else {
        image
            .with_env_var("POSTGRES_USER", "smokeuser")
            .with_env_var("POSTGRES_DB", "smokedb")
            .with_env_var("POSTGRES_PASSWORD", secret)
    };

    let container = image.start().await.unwrap();
    let mapped_port = container.get_host_port_ipv4(port.tcp()).await.unwrap();
    let status = Command::new(env::var("TC_DB_PY").unwrap())
        .args([
            env::var("TC_DB_PROBE").unwrap(),
            kind,
            mapped_port.to_string(),
        ])
        .status()
        .unwrap();
    container.rm().await.unwrap();
    assert!(status.success());
}
