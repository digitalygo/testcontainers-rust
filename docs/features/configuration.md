# Custom configuration

You can override some default properties if your environment requires that.

## Configuration locations

The configuration may be loaded from multiple locations. Properties are considered in the following order:

1. Environment variables
2. `~/.testcontainers.properties` file (a Java properties file, enabled by the `properties-config` feature)
   Example locations:  
   **Linux:** `/home/myuser/.testcontainers.properties`  
   **Windows:** `C:/Users/myuser/.testcontainers.properties`  
   **macOS:** `/Users/myuser/.testcontainers.properties`

## Native rootless Podman on Linux

Set `TESTCONTAINERS_PROVIDER=podman` before starting your test process. The SDK
requires an existing rootless Podman 5.4.2 service. It uses only the native
`/v5.4.2/libpod` API and does not start services or invoke Docker or Podman CLIs.

1. If set, `CONTAINER_HOST` must be a local `unix:///absolute/path` URL.
2. Otherwise the SDK uses `$XDG_RUNTIME_DIR/podman/podman.sock`.
3. If `XDG_RUNTIME_DIR` is unset, it uses `/run/user/<effective-uid>/podman/podman.sock`.

An invalid endpoint or incompatible server fails without Docker fallback. The
socket must belong to your non-root effective UID, must not be world-writable
and must not itself be a symlink. The SDK and cleanup helper pin the socket
inode through `/proc/self/fd` and check the service UID on every connection.
They trust services running as your user. If the socket is removed or replaced,
existing clients and their helpers refuse to use the replacement. Cleanup may
leave resources behind. Verify ownership before removing them and start a new
test process to validate the new endpoint.

The SDK binds published ports to `127.0.0.1`, including ports declared by the
image when you do not supply explicit mappings. `TESTCONTAINERS_HOST_OVERRIDE`
changes the address returned to callers, not the bind address. Use fully
qualified image names. Pulls and builds rely on the service user's registry
configuration. The SDK does not forward Docker credentials or use `DOCKER_HOST`.

The crate embeds a cleanup helper and starts it before allocating managed
resources. The temporary directory must allow execution. The helper uses
`org.testcontainers.rust.podman.session` to verify ownership. When the last
client handle closes or the process dies, it cleans up remaining managed
containers, then networks and named volumes without forcing removal of shared
resources. Existing resources, reusable containers and `TESTCONTAINERS_COMMAND=keep`
allocations are not registered. The Docker watchdog does not run in this mode.
Images are not removed. Live testing used Linux with SELinux disabled; no
SELinux policy changes or relabeling are performed by the SDK.

To share temporary storage or a network, clone a managed attachment. The SDK
allocates it on first use and keeps the session alive while a clone is held.
Each new attachment gets a private name with a timestamp and 80 bits of OS
randomness encoded as a ULID. No storage is added by default.

```rust
use testcontainers::{core::{Mount, NetworkAttachment}, GenericImage, ImageExt};

let network = NetworkAttachment::managed();
let volume = Mount::managed_volume("/shared");
let web = GenericImage::new("docker.io/library/nginx", "alpine")
    .with_network(network.clone().with_alias("web"))
    .with_mount(volume.clone());
let peer = GenericImage::new("docker.io/library/alpine", "3.23")
    .with_network(network)
    .with_mount(volume);
```

Managed attachments require native Podman, remove mode and no reuse. Explicit
network names and `Mount::volume_mount` remain caller-owned in native mode,
even when the SDK creates them. Remove them yourself when no longer needed.
The helper retries with a fresh name only after a confirmed collision, up to
three attempts. After a failed or cancelled allocation the handle cannot start
a second create. The helper checks uncertain results during bounded cleanup.
A prolonged outage or a busy resource can prevent removal.

This protects concurrent SDK jobs under one user, not deliberate deletion and
recreation with copied names or labels. Libpod 5.4.2 cannot atomically check
ownership and remove a named object. Do not rename or replace managed resources.

With `reusable-containers`, native reuse requires the same explicit scope,
requested image descriptor and current local image ID. `CurrentSession` also
requires the same process session. `Always` can match across sessions. Earlier
containers without native reuse labels and containers kept only with `keep`
are not candidates. A conflicting name can therefore prevent creation. The SDK
reserves `org.testcontainers.rust.podman.session`, `org.testcontainers.rust.podman.reuse`,
`org.testcontainers.rust.podman.image` and `org.testcontainers.session-id` in
native requests. These labels are metadata, not secrets.

Native mode supports only the [Compose subset with tagged images and bounded local builds](docker_compose.md#native-rootless-podman).
It does not support the raw Bollard client, Docker
host config modifiers, platform overrides, privileged mode, user or cgroup
namespace overrides, Docker security options, ulimits, device requests, host
port exposure into containers, health check start intervals, or `host`, `none`
and `container:` network modes. Bind sources and mount targets must be absolute.
Exec output is limited to 16 MiB including frame overhead, with an 8 MiB limit
per log or exec frame.

Leave `TESTCONTAINERS_PROVIDER` unset or set it to `docker` for the existing
Docker path, including Podman's Docker compatibility API described below.

## Docker host resolution

The host is resolved in the following order:

1. Docker host from the `tc.host` property in the `~/.testcontainers.properties` file.
2. `DOCKER_HOST` environment variable.
3. Docker host from the "docker.host" property in the `~/.testcontainers.properties` file.
4. On Unix, the first existing socket at `/var/run/docker.sock`,
   `${XDG_RUNTIME_DIR}/.docker/run/docker.sock`, `${HOME}/.docker/run/docker.sock`,
   `${HOME}/.docker/desktop/docker.sock`, or `${XDG_RUNTIME_DIR}/docker.sock`,
   in that order.
5. Else, the platform's default Docker socket will be returned.

## Container host resolution

The host used to reach a container's exposed ports (e.g. by `ContainerAsync::get_host`) is resolved in the following order:

1. `TESTCONTAINERS_HOST_OVERRIDE` environment variable.
2. The host of the Docker host URL, when it is a `tcp`, `http` or `https` URL.
3. When the Docker host is a socket and the tests run inside a container, the gateway of the `bridge` network.
4. Else, `localhost`.

`TESTCONTAINERS_HOST_OVERRIDE` changes only where containers are reached, not how the Docker daemon is reached.
Supply a hostname or IP address without a URL scheme or port. Enclose IPv6
addresses in brackets, for example `[::1]`. Blank values are ignored; other
invalid values fail configuration.
Use it when the two differ, e.g. when tests talk to a Docker-in-Docker daemon over a socket but its ports are published on another address.

## Docker authentication

Sometimes the Docker images you use live in a private Docker registry.
For that reason, Testcontainers for Rust gives you the ability to read the Docker configuration and retrieve the authentication for a given registry.
Configuration is fetched in the following order:

1. `DOCKER_AUTH_CONFIG` environment variable, unmarshalling the string value from its JSON representation and using it as the Docker config.
2. `DOCKER_CONFIG` environment variable, as an alternative path to the directory containing Docker `config.json` file.
3. else it will load the default Docker config file, which lives in the user's home, e.g. `~/.docker/config.json`.

## bollard, rustls and SSL Cryptography providers

`testcontainers` uses [`bollard`](https://docs.rs/bollard/latest/bollard/) to interact with the Docker API.

`bollard` in turn has options provided by `rustls` to configure its SSL cryptography providers.

The `testcontainers` feature flags to control this are as follows:

* `ring` - use `rustls` with `ring` as the cryptography provider (default)
* `aws-lc-rs` - use `rustls` with `aws-lc-rs` as the cryptography provider
* `ssl` - use `rustls` with a custom cryptography provider configuration - see [bollard](https://docs.rs/bollard/latest/bollard/#feature-flags) and [rustls](https://docs.rs/rustls/latest/rustls/#cryptography-providers) documentation for more.

## Podman Docker compatibility

Install `podman` + `podman-docker` packages for your system.

```sh
systemctl --user enable podman.socket
systemctl --user start podman.socket
systemctl --user status podman.socket

export DOCKER_HOST=unix:///run/user/$UID/podman/podman.sock
```

## Container cleanup

By default, non-reusable containers are removed when dropped or when `start()`
fails or times out. A reusable container may remain after a readiness failure
or timeout. Set `TESTCONTAINERS_COMMAND=keep` before client initialization to
disable automatic cleanup for debugging, including after a startup failure.
An explicit `rm()` still removes the container, even with `keep` or reuse
enabled. Docker also removes the container's anonymous volumes.

The optional `watchdog` feature cleans up registered containers on process
interruptions. On Unix it handles `SIGINT`, `SIGTERM`, and `SIGQUIT`. On Windows
it handles `CTRL+C`, `CTRL+BREAK`, and console close. The first interrupt tries
to stop containers gracefully and then removes them; a second interrupt skips
waiting for graceful stops and force-removes them. A stop request is bounded to
seven seconds per container, rather than imposing a deadline on all cleanup.
Windows console close starts force removal immediately because the OS limits
handler time. `keep` disables watchdog registration.

Containers carry `org.testcontainers=true` and
`org.testcontainers.managed-by=testcontainers` labels for tooling. The new
standard label is not required when finding reusable containers from older
releases.
