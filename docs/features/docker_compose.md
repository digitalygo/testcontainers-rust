# Docker Compose Support

Testcontainers for Rust supports running multi-container applications defined in Docker Compose files. This is useful when your tests need multiple interconnected services or when you want to reuse existing docker-compose configurations from your development environment.

> **Note:** Docker Compose support is currently only available for async runtimes. Synchronous/blocking support may be added in a future release.

## Native rootless Podman

With the `docker-compose` feature and `TESTCONTAINERS_PROVIDER=podman` on Linux,
`DockerCompose::with_auto_client(&["project.yml"]).await?` uses the
[native Libpod transport](configuration.md#native-rootless-podman-on-linux) without
probing Docker. Explicit local and containerised clients remain Docker-only.
The Docker examples below do not describe the native subset.

Pass the same ordered list of one to eight paths in both auto options, without
a project directory. Use trusted regular UTF-8 files, one YAML document per
file, at most 4,096 parser events and six collection levels each. `up()` checks
all files and the merged project before connecting. For example:

```rust
let mut stack = DockerCompose::with_auto_client(&["base.yml", "test.yml"])
    .await?
    .with_env("TAG", "alpine");
stack.up().await?;
```

Native mode applies [Compose interpolation](https://docs.docker.com/reference/compose-file/interpolation/)
to string values, never keys, separately before merging each file. For example,
`image: docker.io/library/nginx:${TAG:?missing}` uses the explicit `TAG` above.
Only `with_env` and `with_env_vars` supply variables. Native mode does not read
process variables or `.env` files for substitution, and does not automatically
pass these variables to containers. Use shell identifier names, `$VAR`, `${VAR}`,
`$$` for a literal dollar, and `:-`, `-`, `:?`, `?`, `:+` or `+` inside braces.
Operator words can nest eight levels. Invalid expressions and unresolved direct
references fail rather than becoming empty strings. Errors omit required messages
and values. Replacements stay strings and are not expanded or parsed again.

The files together, the explicit variable names and values together, and the
expanded YAML keys and values together each have a separate 64 KiB limit.
Scalar strings and variable values cannot contain control characters or exceed
4,096 bytes, including after expansion.

Following the [Compose merge rules](https://docs.docker.com/reference/compose-file/merge/),
later files can supply partial services. They merge maps by key, replace `image`
and the entire `command`, and combine dependency names. New ports and mounts
append. Across files, identical TCP bindings coalesce (including omitted `/tcp`),
and the last volume source and mode win for each target. Different bindings for the same
container port fail. Each file must use supported fields and types even when a
later file overrides them. The merged project must use every declared resource.
The supported fields are:

- `services`: one to 16 services. Service and logical resource names use lowercase
  DNS labels up to 63 characters, excluding `localhost`.
- `image`: required unless the service uses `build`. Use a dotted registry host, no registry port and an explicit
  tag. The historical fixture `testcontainers/helloworld:1.3.0` alone expands
  to `docker.io/testcontainers/helloworld:1.3.0`. Missing images are pulled by
  Podman. Image volume declarations are rejected to avoid anonymous storage.
- `build`: a local context string or a map containing `context` and optionally
  `dockerfile`. See [Private builds](#private-builds) before using it.
- `ports`: string list, for example `['80']` for a dynamic loopback port or
  `['127.0.0.1:18080:80/tcp']` for a fixed one. TCP only, optional `/tcp`,
  no ranges or duplicate targets. Image `EXPOSE` does not publish ports.
- `environment`: string map with shell identifier keys. `command`:
  nonempty string list, not a shell string. Quote numeric and boolean strings.
- `depends_on`: nonempty list of service names for start ordering only.
  Lists have at most 64 entries. Scalar values have at most 4,096 bytes.
- [Networks](https://docs.docker.com/reference/compose-file/networks/): declare
  `networks: {front: {}, back: {}}` at the top level. A service with
  `networks: [front, back]` gets its service name as a DNS alias on both bridges.
  Lists combine by name across files. An omitted or empty merged list selects
  `default`, the only network that needs no declaration. No mode, driver, IPAM,
  explicit alias or network option settings are supported.
- [Volumes](https://docs.docker.com/reference/compose-file/volumes/): declare
  `volumes: {cache: {}}` at the top level. Use `volumes: ['cache:/data']` to
  share storage, optionally with `:ro` or `:rw` (default). Targets must be
  absolute with simple path segments. Host paths and driver options fail.

An empty declaration (including a blank value) allocates a private ULID name
per resource on first use. To use an existing DNS-enabled bridge or ordinary
local named volume, declare `shared: {external: true}` under the corresponding
collection. External bridges with custom static routes are unsupported.
To look up a different runtime name, use
`shared: {external: true, name: '${RESOURCE}'}`. Each nonempty declaration must
specify the boolean `true`. Empty maps add no settings, and later explicit
names replace earlier ones. Runtime names are at most 127 ASCII characters,
start with a letter or digit and otherwise allow letters, digits, `_`, `-`
and `.`. Consecutive dots, reserved modes and duplicate runtime names within
one kind fail. Custom names for managed objects are not supported.

Native mode inspects all externals before pulling images or allocating resources,
then rechecks the exact name and network ID or volume creation time before each
container create. Missing, mismatched and SDK-managed objects fail. Externals
are never registered, labelled or removed by the project. This is not atomic:
keep them stable throughout the project. If another actor deletes a volume after
inspection, Libpod 5.4.2 can recreate it during container creation. Sharing a
network also shares its DNS namespace and connectivity. Avoid colliding service
names across jobs. A shared volume exposes its contents to attached services;
normal engine initialization and writes through writable mounts still apply.

Use remove mode and configure options before `up()`. Native projects always
remove their managed volumes and keep caller images. `up()` rejects `with_remove_volumes(false)`
or `with_remove_images(true)` before allocation. Once the project starts or
cleanup is pending, these calls log a warning and do not change the policy.
`down()` reports the cleanup result, not an option error. An error does not
mean resources were retained: some or all may already have been deleted.

There is no forced pull, caller image removal, retention, include, anchor,
alias, directive, YAML tag (including `!reset` and `!override`), `container_name`,
privilege or other Compose field support. Duplicate mapping keys fail.
Set `with_wait(false)` for one-shot services. Otherwise every service must be
running and report healthy if it has a health check. On Podman 5.4.2, image
inspect reports `Healthcheck.Test` and container inspect reports
`State.Health.Status`. While the status is `starting`, `up()` keeps polling
without exposing handles. A missing required report or `unhealthy` fails startup.
`with_wait_for_service`
adds a per-service wait. Startup including all waits has a 60-second deadline.

A project name is diagnostic only. Each successful `up()` exposes its own
`RawContainer` handles. A second `up()` on a running stack fails. `down()` waits
up to 75 seconds for the project's helper to confirm removal. A timeout or
incomplete cleanup returns an error. Cancellation, failed startup, drop and
process death trigger asynchronous cleanup, subject to the same daemon and
ownership limits as other managed native resources.

### Private builds

Use `build: ./app` for `app/Dockerfile` or
`build: {context: app, dockerfile: recipes/web}` for `app/recipes/web`.
The context starts at the canonical directory of the first Compose file, even
when a later file supplies the build. Specify `build` only once per service.
Combining `image` and `build` fails, including across files. Inline recipes,
URLs, build arguments, labels, secrets, targets, cache and other options fail.
Native mode builds each output afresh, including with default options.
`with_build(true)` requires at least one build. The engine can fetch missing
bases. Builds count against the project's 60-second startup deadline.

Use a small, stable directory containing only files safe to send. **All included
files, including dotfiles, go to the daemon.** Native mode adds no other host
paths, build arguments, environment or credentials to the archive. Use only a
trusted project, recipe and rootless service. Context checks do not isolate
recipe execution, network access, daemon configuration or registry credentials.

- Linux `openat2` and procfs are required. The SDK pins the project directory,
  rejects symlinks and mount crossings below it and includes only directories
  and regular files with one link. Do not edit the tree during collection.
- Use `.` for the context root or simple relative paths with optional leading
  `./`. Each path has at most 12 components and 99 ASCII bytes after that
  prefix. Components contain letters, digits, `.`, `_` or `-`, never `.` or
  `..` alone. Recipe names cannot be `-` or end in `.in`.
- One optional UTF-8 `.dockerignore` or `.containerignore` at the context root
  may contain blank lines, `#` comments starting in column one and literal
  root-relative paths, one per line. Matching directories exclude their entire
  subtree before payload reads. No wildcards, negation, whitespace in rules,
  leading or trailing slashes, recipe-specific ignores or exclusions of the
  recipe or ignore file. Keep the ignore file within 16 KiB.
- Each context allows 512 visited entries, counting excluded names but not
  descendants of excluded directories. Each included file may be at most 4 MiB.
  The tar and recipe header together must fit 8 MiB per build, 16 MiB per
  project. Native build responses must fit 16 MiB and 4,096 newline-delimited
  events of at most 64 KiB each. Errors omit context paths and build output.

The helper checks a random `localhost/tc-…:private` tag, records intent before
posting the archive and verifies the returned full image ID, exclusive tag,
image session label and independent build marker. Services use the ID, not the
tag. Private means per build, not hidden from other users of the socket. Do
not retag, share or replace these images. Libpod has no atomic tag reservation
or conditional delete. This assumes independent jobs and stable identities
between inspection and mutation.

After all project containers are confirmed absent, cleanup rechecks ownership
and requests removal of that ID alone without force or parent pruning. It needs
a successful batch report and confirmed absence by ID and tag. A lost build
reply stays pending even if lookup returns 404. The helper can reconcile a late
exact match during its 60-second cleanup window. Ambiguity, extra tags, refusal,
late commits or daemon failure can leave outputs behind. The helper does not
prune bases, cache, intermediate images or other server-side build artifacts.

### Volume retention decision

For reuse today, supply a caller-owned external volume. Docker's
`with_remove_volumes(false)` covers both `down()` and drop. Libpod 5.4.2 cannot
transfer or relabel a managed volume, and external admission rejects its session
label. A future option is a separate explicit teardown API that returns an
acknowledged caller-owned volume handle after all containers are gone and the
engine confirms ownership transfer. That needs engine support before adoption.
Until then, failed startup, drop and owner death keep normal crash cleanup.

## Installation

Add the `docker-compose` feature to your dependencies:

```toml
[dev-dependencies]
testcontainers = { version = "x.y.z", features = ["docker-compose"] }
```

## Minimal Example

```rust
use testcontainers::compose::DockerCompose;

#[tokio::test]
async fn test_redis() -> Result<(), Box<dyn std::error::Error>> {
    let mut compose = DockerCompose::with_local_client(&["tests/docker-compose.yml"]);
    compose.up().await?;

    let redis = compose.service("redis").expect("redis service");
    let port = redis.get_host_port_ipv4(6379).await?;

    // Use redis at localhost:{port}
    let client = redis::Client::open(format!("redis://localhost:{}", port))?;
    let mut con = client.get_connection()?;
    redis::cmd("PING").query::<String>(&mut con)?;

    Ok(())
}
```

With `docker-compose.yml`:

```yaml
services:
  redis:
    image: redis:7-alpine
    ports:
      - "6379"
```

## Basic Usage

Use [`DockerCompose`](https://docs.rs/testcontainers/latest/testcontainers/compose/struct.DockerCompose.html) to start services defined in your compose files:

```rust
use testcontainers::compose::DockerCompose;

#[tokio::test]
async fn test_with_compose() -> Result<(), Box<dyn std::error::Error>> {
    let mut compose = DockerCompose::with_local_client(&["tests/docker-compose.yml"]);

    compose.up().await?;

    // Access service by name
    let web = compose.service("web").expect("web service");
    let port = web.get_host_port_ipv4(8080).await?;

    let response = reqwest::get(format!("http://localhost:{}", port)).await?;
    assert!(response.status().is_success());

    Ok(())
    // Automatic cleanup on drop
}
```

## Accessing Services

After calling `up()`, you can access individual services by name. The `service()` method returns a reference to the container, providing full access to the container API:

### Get Service Container

```rust
compose.up().await?;

let redis = compose.service("redis").expect("redis service exists");

// Full container API available
let port = redis.get_host_port_ipv4(6379).await?;
let logs = redis.stdout(true);
redis.exec(ExecCommand::new(["redis-cli", "PING"])).await?;
```

### List All Services

```rust
compose.up().await?;

for service_name in compose.services() {
    println!("Service: {}", service_name);
}
```

### Access Ports, Logs, and Execute Commands

Services return a container reference with the full API:

```rust
compose.up().await?;

let redis = compose.service("redis").expect("redis service");

// Get mapped ports
let port = redis.get_host_port_ipv4(6379).await?;
let ipv6_port = redis.get_host_port_ipv6(6379).await?;

// Stream logs
let stdout = redis.stdout(true);
let stderr = redis.stderr(false);

// Execute commands
let result = redis.exec(ExecCommand::new(["redis-cli", "PING"])).await?;

// Get container info
let container_id = redis.id();
let host = redis.get_host().await?;
```

## Client Modes

### Local Client (Default)

Uses the locally installed `docker compose` CLI:

```rust
let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"]);
compose.up().await?;
```

**Requirements:**
- Docker CLI with Compose plugin installed locally
- Compose files must be on the filesystem

### Containerised Client

Runs `docker compose` inside a container (no local Docker CLI required):

```rust
let mut compose = DockerCompose::with_containerised_client(&["docker-compose.yml"]).await;
compose.up().await?;
```

The containerised client uses the resolved Docker endpoint. It requires a Unix
socket whose absolute path is also accessible on the Docker daemon host, where
the helper container's bind mount is resolved. TCP and named-pipe endpoints are
not supported in this mode.

**Benefits:**
- No local Docker CLI installation needed
- Consistent compose version across environments
- Useful for CI/CD where Docker CLI might not be available

If your compose files use relative paths for bind mounts, set an explicit project directory so
docker compose resolves those paths against the host location:

```rust
use testcontainers::compose::{ContainerisedComposeOptions, DockerCompose};

let options = ContainerisedComposeOptions::new(&["/home/me/app/docker-compose.yml"])
    .with_project_directory("/home/me/app");

let mut compose = DockerCompose::with_containerised_client(options).await?;
compose.up().await?;
```

### Auto Client

Tries the local `docker compose` CLI first and falls back to the containerised client:

```rust
use testcontainers::compose::{AutoComposeOptions, DockerCompose};

let options = AutoComposeOptions::new(&["docker-compose.yml"]);

let mut compose = DockerCompose::with_auto_client(options).await?;
compose.up().await?;
```

## Configuration Options

### Environment Variables

Pass environment variables to your compose stack:

```rust
use std::collections::HashMap;

let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"])
    .with_env("DATABASE_URL", "postgres://test:test@db:5432/test")
    .with_env("REDIS_PORT", "6380");

compose.up().await?;
```

Or use a HashMap for bulk configuration:

```rust
let mut env_vars = HashMap::new();
env_vars.insert("API_KEY".to_string(), "test-key-123".to_string());
env_vars.insert("DEBUG".to_string(), "true".to_string());

let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"])
    .with_env_vars(env_vars);

compose.up().await?;
```

### Lifecycle and Cleanup

You can either let the stack automatically clean up on drop, or explicitly tear it down:

```rust
// Option 1: Automatic cleanup (default behavior)
{
    let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"]);
    compose.up().await?;
    // Use services...
} // Automatically cleaned up here

// Option 2: Explicit teardown
let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"]);
compose.up().await?;
// Use services...
compose.down().await?; // Explicit cleanup, consumes compose
```

Control what gets removed during cleanup:

```rust
let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"]);

// Remove volumes on cleanup (default: true)
compose.with_remove_volumes(true);

// Remove images on cleanup (default: false)
compose.with_remove_images(false);

compose.up().await?;
```

### Build and Pull Options

Configure whether to build or pull images before starting:

```rust
let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"])
    .with_build(true)   // Build images defined in compose file
    .with_pull(true);   // Pull latest images before starting

compose.up().await?;
```

## Multiple Compose Files

You can use multiple compose files (e.g., base + override):

```rust
let mut compose = DockerCompose::with_local_client(&[
    "docker-compose.yml",
    "docker-compose.test.yml",
]);

compose.up().await?;
```

## Complete Example

```rust
use testcontainers::{
    compose::DockerCompose,
    core::IntoContainerPort,
};

#[tokio::test]
async fn integration_test_with_compose() -> Result<(), Box<dyn std::error::Error>> {
    let mut compose = DockerCompose::with_local_client(&[
        "tests/docker-compose.yml",
    ])
    .with_env("POSTGRES_PASSWORD", "test-password")
    .with_env("REDIS_MAXMEMORY", "256mb");

    compose.up().await?;

    // List all running services
    println!("Running services: {:?}", compose.services());

    // Access database
    let db_port = compose.get_host_port_ipv4("db", 5432).await?;
    let db_url = format!("postgres://postgres:test-password@localhost:{}/test", db_port);
    let db_pool = sqlx::PgPool::connect(&db_url).await?;

    // Run migrations or setup
    sqlx::query("CREATE TABLE IF NOT EXISTS users (id INT PRIMARY KEY)")
        .execute(&db_pool)
        .await?;

    // Access Redis
    let redis_port = compose.get_host_port_ipv4("redis", 6379).await?;
    let redis_client = redis::Client::open(format!("redis://localhost:{}", redis_port))?;
    let mut con = redis_client.get_connection()?;
    redis::cmd("SET").arg("test-key").arg("test-value").query::<()>(&mut con)?;

    // Access web service
    let web_port = compose.get_host_port_ipv4("web", 8080).await?;
    let response = reqwest::get(format!("http://localhost:{}/health", web_port))
        .await?
        .text()
        .await?;

    assert_eq!(response, "OK");

    Ok(())
    // Automatic cleanup: containers, networks, and volumes are removed
}
```

## Sample Compose File

Here's an example `docker-compose.yml` that works with the above code:

```yaml
services:
  db:
    image: postgres:16
    environment:
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}
      POSTGRES_DB: test
    ports:
      - "5432"

  redis:
    image: redis:7-alpine
    command: redis-server --maxmemory ${REDIS_MAXMEMORY:-128mb}
    ports:
      - "6379"

  web:
    image: my-web-app:latest
    environment:
      DATABASE_URL: postgres://postgres:${POSTGRES_PASSWORD}@db:5432/test
      REDIS_URL: redis://redis:6379
    ports:
      - "8080"
    depends_on:
      - db
      - redis
```

## Best Practices

### Use Unique Project Names

Each test gets a unique project name automatically via UUID, preventing conflicts between parallel tests. No manual configuration needed. If you need a stable name (for example, to reuse volumes across runs), override it explicitly:

```rust
let mut compose = DockerCompose::with_local_client(&["docker-compose.yml"])
    .with_project_name("my-test-stack");
```

### Rely on Compose's --wait Flag

The compose `up()` method uses Docker Compose's built-in `--wait` functionality, which waits for services to be healthy before returning. Configure healthchecks in your compose file:

```yaml
services:
  web:
    image: nginx
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost"]
      interval: 5s
      timeout: 3s
      retries: 3
    ports:
      - "80"
```

### Clean Up Resources

By default, volumes are removed on cleanup but images are not. Adjust based on your needs:

```rust
// Keep volumes for debugging or to reuse data across test runs
compose.with_remove_volumes(false);

// Remove images to save disk space
compose.with_remove_images(true);
```

## Troubleshooting

### Service Not Found

If `compose.service("name")` returns `None`:

1. Check the service name matches exactly what's in your compose file
2. Ensure `up()` was called and succeeded
3. Verify the service started successfully (check Docker logs)

### Port Not Exposed Error

If `get_host_port_ipv4()` fails:

1. Ensure the port is listed in the `ports:` section of your compose file
2. Use the **container's internal port**, not the host port
3. Example: If mapped as `"8081:80"`, use `compose.get_host_port_ipv4("web", 80)`

### Compose Command Fails

If `up()` returns an error:

1. Verify Docker Compose is installed: `docker compose version`
2. Check compose file is valid: `docker compose -f your-file.yml config`
3. Ensure all required images are available or can be pulled
