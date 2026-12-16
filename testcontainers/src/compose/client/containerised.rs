use crate::{
    compose::{
        client::{ComposeInterface, DownCommand, UpCommand},
        error::Result,
        ContainerisedComposeOptions,
    },
    core::{
        client::{Client, ClientError},
        CmdWaitFor, ExecCommand,
    },
    images::docker_cli::DockerCli,
    runners::AsyncRunner,
    ContainerAsync, ContainerRequest, ImageExt,
};

pub(crate) struct ContainerisedComposeCli {
    container: ContainerAsync<DockerCli>,
    compose_files_in_container: Vec<String>,
    project_directory: Option<String>,
}

impl ContainerisedComposeCli {
    pub(super) async fn new(options: ContainerisedComposeOptions) -> Result<Self> {
        let (compose_files, project_directory) = options.into_parts();
        let (client, cli) =
            Client::lazy_docker_client(|config| compose_cli(&config.docker_host())).await?;
        let mut image = ContainerRequest::from(cli);

        let compose_files_in_container: Vec<String> = compose_files
            .iter()
            .enumerate()
            .map(|(i, _)| format!("/docker-compose-{i}.yml"))
            .collect();
        for (path, file_name) in compose_files
            .into_iter()
            .zip(compose_files_in_container.iter())
        {
            image = image.with_copy_to(file_name, path);
        }

        let container = image.start().await?;
        // Keep the resolved client alive until the runner takes its own reference.
        drop(client);
        let project_directory = project_directory.map(|path| path.to_string_lossy().into_owned());

        Ok(Self {
            container,
            compose_files_in_container,
            project_directory,
        })
    }
}

fn compose_cli(docker_host: &str) -> std::result::Result<DockerCli, ClientError> {
    // Bollard uses the literal suffix of the Unix endpoint as the socket path.
    // The helper's bind source must refer to that same path on the daemon host.
    let path = docker_host
        .strip_prefix("unix://")
        .filter(|path| {
            cfg!(unix) && path.starts_with('/') && path.len() > 1 && !path.contains('\0')
        })
        .ok_or_else(|| {
            ClientError::InvalidDockerHost(
                "containerised Docker Compose requires an absolute Unix socket endpoint (unix:///path/to/docker.sock)"
                    .into(),
            )
        })?;
    Ok(DockerCli::new(path))
}

impl ComposeInterface for ContainerisedComposeCli {
    async fn up(&self, command: UpCommand) -> Result<()> {
        let mut cmd_parts = vec!["docker".to_string(), "compose".to_string()];

        if let Some(project_directory) = &self.project_directory {
            cmd_parts.push("--project-directory".to_string());
            cmd_parts.push(project_directory.clone());
        }

        cmd_parts.push("--project-name".to_string());
        cmd_parts.push(command.project_name.clone());

        for file in &self.compose_files_in_container {
            cmd_parts.push("-f".to_string());
            cmd_parts.push(file.to_string());
        }

        cmd_parts.push("up".to_string());
        cmd_parts.push("-d".to_string());

        if command.build {
            cmd_parts.push("--build".to_string());
        }

        if command.pull {
            cmd_parts.push("--pull".to_string());
            cmd_parts.push("always".to_string());
        }

        if command.wait {
            cmd_parts.push("--wait".to_string());
            cmd_parts.push("--wait-timeout".to_string());
            cmd_parts.push(command.wait_timeout.as_secs().to_string());
        }

        let exec = ExecCommand::new(cmd_parts)
            .with_cmd_ready_condition(CmdWaitFor::exit_code(0))
            .with_env_vars(command.env_vars);
        self.container.exec(exec).await?;

        Ok(())
    }

    async fn down(&self, command: DownCommand) -> Result<()> {
        let mut cmd = vec!["docker".to_string(), "compose".to_string()];

        if let Some(project_directory) = &self.project_directory {
            cmd.push("--project-directory".to_string());
            cmd.push(project_directory.clone());
        }

        cmd.extend([
            "--project-name".to_string(),
            command.project_name.clone(),
            "down".to_string(),
        ]);

        if command.volumes {
            cmd.push("--volumes".to_string());
        }
        if command.rmi {
            cmd.push("--rmi".to_string());
        }

        let exec = ExecCommand::new(cmd).with_cmd_ready_condition(CmdWaitFor::exit_code(0));
        self.container.exec(exec).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::Image;

    #[cfg(unix)]
    #[test]
    fn compose_cli_mounts_the_resolved_socket_at_the_cli_endpoint() {
        for path in ["/var/run/docker.sock", "/run/user/1000/custom socket.sock"] {
            let cli = compose_cli(&format!("unix://{path}")).unwrap();
            let mounts: Vec<_> = cli.mounts().into_iter().collect();
            assert_eq!(mounts.len(), 1);
            assert_eq!(mounts[0].source(), Some(path));
            assert_eq!(mounts[0].target(), Some("/docker.sock"));
            assert!(cli
                .env_vars()
                .into_iter()
                .any(|(key, value)| key.into() == "DOCKER_HOST"
                    && value.into() == "unix:///docker.sock"));
        }
    }

    #[test]
    fn compose_cli_rejects_non_unix_and_non_absolute_endpoints() {
        for endpoint in [
            "tcp://localhost:2375",
            "https://localhost:2376",
            "npipe:////./pipe/docker_engine",
            "unix://relative.sock",
            "unix:///",
            "/var/run/docker.sock",
        ] {
            let Err(error) = compose_cli(endpoint) else {
                panic!("unexpectedly accepted {endpoint}");
            };
            assert!(error
                .to_string()
                .contains("requires an absolute Unix socket"));
        }
    }

    #[tokio::test]
    async fn compose_client_rejects_tcp_before_connecting() -> anyhow::Result<()> {
        const CHILD: &str = "TC_COMPOSE_SOCKET_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let result =
                crate::compose::DockerCompose::with_containerised_client(&["unused.yml"]).await;
            let Err(error) = result else {
                panic!("unexpectedly accepted a TCP Docker endpoint");
            };
            assert!(error
                .to_string()
                .contains("requires an absolute Unix socket"));
            return Ok(());
        }

        let home = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "compose::client::containerised::tests::compose_client_rejects_tcp_before_connecting",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("DOCKER_HOST", "tcp://127.0.0.1:0")
            .env("TESTCONTAINERS_PROVIDER", "docker")
            .env_remove("DOCKER_TLS_VERIFY")
            .env_remove("TESTCONTAINERS_COMMAND")
            .env_remove("TESTCONTAINERS_HOST_OVERRIDE")
            .output()?;
        assert!(
            output.status.success(),
            "child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
