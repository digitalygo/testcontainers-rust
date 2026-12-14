use std::{collections::HashMap, fs};

use super::document::{self, Service};

fn parse(text: &str) -> Option<Vec<Service>> {
    document::parse(&[text.into()], &HashMap::new())
}

#[test]
fn exact_ordered_path_contract() {
    use super::{project, ContainerisedComposeOptions as Container, LocalComposeOptions as Local};
    let options = |a: &[&str], b: &[&str]| project(Local::new(a), Container::new(b));
    assert!(options(&[], &[]).is_err());
    assert!(options(&[""], &[""]).is_err());
    assert!(options(&["x"; 8], &["x"; 8]).is_ok());
    assert!(options(&["x"; 9], &["x"; 9]).is_err());
    assert!(options(&["a", "b"], &["b", "a"]).is_err());
    assert!(options(&["a", "b"], &["a"]).is_err());
    assert!(options(&["a/b"], &["a//b"]).is_err());
    assert!(project(
        Local::new(&["x"]),
        Container::new(&["x"]).with_project_directory(".")
    )
    .is_err());
}

#[tokio::test]
async fn only_bounded_regular_files_before_startup() {
    use rustix::fs::{mkfifoat, Mode, CWD};
    let dir = tempfile::tempdir().unwrap();
    let paths = [dir.path().join("base"), dir.path().join("extra")];
    let vars = HashMap::new();
    fs::write(
        &paths[0],
        "services: {app: {image: docker.io/library/alpine:3.23}}",
    )
    .unwrap();
    assert!(super::read_plan(&paths, &vars).await.is_err());
    mkfifoat(CWD, &paths[1], Mode::RUSR).unwrap();
    assert!(super::read_plan(&paths, &vars).await.is_err());
    fs::remove_file(&paths[1]).unwrap();
    fs::write(&paths[1], [0xff]).unwrap();
    assert!(super::read_plan(&paths, &vars).await.is_err());
    fs::write(
        &paths[1],
        format!("{{}}\n#{}", "x".repeat(document::MAX_BYTES - 4)),
    )
    .unwrap();
    assert!(super::read_plan(&paths, &vars).await.is_err());
    fs::write(&paths[1], "services: {app: {command: [echo]}}").unwrap();
    let plan = super::read_plan(&paths, &vars).await.unwrap();
    assert_eq!(plan[0].command.as_ref().unwrap(), &["echo"]);
}

#[test]
fn merges_typed_fragments_before_graph_validation() {
    let files = [
        r#"services:
  app:
    command: [old, argument]
    environment: {FIRST: a, MODE: old}
    depends_on: [web]
    volumes: ['cache:/data', 'cache:/old']
    ports: ['80', '127.0.0.1:18081:81']
  web: {image: docker.io/library/nginx:alpine}
volumes: {cache: {}}"#
            .into(),
        r#"services:
  app:
    image: docker.io/library/nginx:alpine
    command: [new]
    environment: {MODE: middle, LAST: b}
    depends_on: [web, db]
    volumes: ['${SOURCE}:/data']
    ports: ['${PORT}/tcp', '127.0.0.1:18081:81/tcp', '82']
  db: {image: docker.io/library/alpine:3.23, volumes: ['store:/db']}"#
            .into(),
        r#"services:
  app:
    image: docker.io/library/alpine:3.23
    environment: {MODE: final}
volumes: {cache: {}, store: {}}"#
            .into(),
    ];
    let vars = [
        ("SOURCE".into(), "store".into()),
        ("PORT".into(), "80".into()),
    ]
    .into();
    let plan = document::parse(&files, &vars).unwrap();
    assert_eq!(
        plan.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["web", "db", "app"]
    );
    let app = &plan[2];
    assert_eq!(app.command.as_ref().unwrap(), &["new"]);
    assert_eq!(app.image, "docker.io/library/alpine:3.23");
    assert_eq!(app.env, ["FIRST=a", "LAST=b", "MODE=final"]);
    assert_eq!(app.ports, [(80, 0), (81, 18081), (82, 0)].into());
    assert_eq!(app.mounts.len(), 2);
    assert_eq!(app.mounts[0].target(), Some("/data"));
    assert!(std::sync::Arc::ptr_eq(
        &app.mounts[0].managed.as_ref().unwrap().0,
        &plan[1].mounts[0].managed.as_ref().unwrap().0
    ));
}

#[test]
fn external_pins_reject_replacement_and_conflicting_network_ids() {
    let mut pins = super::Externals::default();
    for network in [true, false] {
        let identity = if network {
            "network-id"
        } else {
            "creation-time"
        };
        pins.pin(network, "same", identity.into()).unwrap();
        assert!(pins.pin(network, "same", "changed".into()).is_err());
        pins.pin(network, "same", identity.into()).unwrap();
        assert_eq!(
            pins.pin(network, "other", identity.into()).is_err(),
            network
        );
    }
}

#[test]
fn resource_merge_preserves_scope_membership_and_modes() {
    use crate::core::AccessMode;
    let files = [
        r#"services:
  web: {image: docker.io/library/nginx:alpine, networks: [front], volumes: ['cache:/data:rw']}
  peer: {image: docker.io/library/alpine:3.23, networks: [front], volumes: ['cache:/shared:ro']}
  base: {image: docker.io/library/alpine:3.23, networks: []}
  other: {image: docker.io/library/alpine:3.23}
networks: {front: {}, back: {external: true, name: '${NET}'}}
volumes:
  cache:
  shared: {external: true}
"#
        .into(),
        r#"services:
  web: {networks: [front, back], volumes: ['shared:/data:ro']}
  peer: {networks: [], volumes: ['cache:/shared:rw']}
networks: {back: {external: true}, default: {}}
"#
        .into(),
    ];
    let plan = document::parse(&files, &[("NET".into(), "external_1".into())].into()).unwrap();
    let [web, peer, base, other] = plan.as_slice() else {
        panic!()
    };
    assert_eq!(web.networks.len(), 2);
    assert_eq!(peer.networks.len(), 1);
    assert_eq!(web.networks[0].managed, peer.networks[0].managed);
    assert_ne!(web.networks[0].managed, base.networks[0].managed);
    assert_eq!(base.networks[0].managed, other.networks[0].managed);
    assert_eq!(web.networks[1].name(), "external_1");
    assert!(web.networks.iter().all(|n| n.aliases() == ["web"]));
    assert_eq!(web.mounts[0].source(), Some("shared"));
    assert_eq!(web.mounts[0].access_mode(), AccessMode::ReadOnly);
    assert_eq!(peer.mounts[0].access_mode(), AccessMode::ReadWrite);
    assert!(peer.mounts[0].managed.is_some());
}

#[test]
fn rejects_unsupported_resources_even_in_overwritten_fragments() {
    let service = "services: {app: {image: docker.io/library/alpine:3.23, networks: [net], volumes: ['data:/data']}}";
    for spec in [
        "external: false",
        "external: 'true'",
        "external: '${FLAG}'",
        "external: {name: x}",
        "external: true, driver: local",
        "name: global",
        "driver_opts: {}",
        "ipam: {}",
        "external: true, name: '../host'",
        "external: true, name: host",
        "external: true, name: default",
        "external: true, name: ''",
        "external: true, name: 13",
    ] {
        for (kind, key) in [("networks", "net"), ("volumes", "data")] {
            let files = [format!("{kind}: {{{key}: {{{spec}}}}}"),format!("{service}\nnetworks: {{net: {{external: true}}}}\nvolumes: {{data: {{external: true}}}}")];
            assert!(
                document::parse(&files, &[("FLAG".into(), "true".into())].into()).is_none(),
                "{kind} {spec}"
            );
        }
    }
    for field in [
        "networks: [net, net]",
        "networks: [missing]",
        "networks: {net: {aliases: [foo]}}",
        "networks: null",
        "volumes: ['data:/data:Z']",
        "volumes: ['data:/data:ro,rw']",
        "volumes: ['data:/data:ro:rw']",
        "volumes: ['./data:/data']",
    ] {
        let files = [
            format!("services: {{app: {{{field}}}}}"),
            format!("{service}\nnetworks: {{net: {{}}}}\nvolumes: {{data: {{}}}}"),
        ];
        assert!(
            document::parse(&files, &HashMap::new()).is_none(),
            "{field}"
        );
    }
    assert!(parse("services: {app: {image: docker.io/library/alpine:3.23, networks: [a,b]}}\nnetworks: {a: {external: true}, b: {external: true, name: a}}").is_none());
}

#[test]
fn rejects_hidden_settings_and_invalid_merged_graphs() {
    let last = "services: {app: {image: docker.io/library/alpine:3.23, command: [ok], environment: {A: ok}, ports: ['80']}}";
    for field in [
        "image: '$UNSET'",
        "image: 42",
        "image: alpine",
        "command: false",
        "command: [42]",
        "command: [!reset ok]",
        "command: !override [ok]",
        "environment: {A: false}",
        "environment: {'$KEY': value}",
        "ports: ['127.0.0.1:1234:80']",
        "volumes: ['v:/a', 'w:/a']",
        "depends_on: [db, db]",
        "network_mode: host",
        "build: .",
    ] {
        let files = [format!("services: {{app: {{{field}}}}}"), last.into()];
        assert!(
            document::parse(&files, &[("KEY".into(), "A".into())].into()).is_none(),
            "{field}"
        );
    }
    let base = "services: {app: {depends_on: [db], ports: ['127.0.0.1:18080:80']}}";
    for db in [
        "depends_on: [app]",
        "ports: ['127.0.0.1:18080:90']",
        "volumes: ['missing:/data']",
    ] {
        let files = [
            base.into(),
            "services: {app: {image: docker.io/library/alpine:3.23}}".into(),
            format!("services: {{db: {{image: docker.io/library/alpine:3.23, {db}}}}}"),
        ];
        assert!(document::parse(&files, &HashMap::new()).is_none());
    }
    assert!(parse("services: {app: {command: [ok]}}").is_none());
    assert!(parse(&format!("\u{feff}%YAML 1.2\n---\n{last}")).is_none());
    assert!(parse(&format!("# comment\r%YAML 1.2\r---\r{last}")).is_none());
    assert!(parse(&format!(
        "services: {{app: {{image: docker.io/library/alpine:3.23, environment: {{{}}}}}}}",
        (0..2050)
            .map(|i| format!("A{i}: v"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .is_none());
}

#[test]
fn merged_lists_and_services_keep_their_limits() {
    let ports = (1..=64)
        .map(|i| format!("'{i}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let base =
        format!("services: {{app: {{image: docker.io/library/alpine:3.23, ports: [{ports}]}}}}");
    assert!(parse(&base).is_some());
    assert!(document::parse(
        &[base, "services: {app: {ports: ['65']}}".into()],
        &HashMap::new()
    )
    .is_none());
    let mut services = String::from("services:\n");
    for i in 0..16 {
        services.push_str(&format!(
            "  s{i}: {{image: docker.io/library/alpine:3.23}}\n"
        ));
    }
    assert!(parse(&services).is_some());
    assert!(document::parse(
        &[
            services,
            "services: {extra: {image: docker.io/library/alpine:3.23}}".into()
        ],
        &HashMap::new()
    )
    .is_none());
}

fn expression(expr: &str, vars: &HashMap<String, String>) -> Option<String> {
    let file = format!(
        "services: {{app: {{image: docker.io/library/alpine:3.23, command: [echo, '{expr}']}}}}"
    );
    let mut plan = document::parse(&[file], vars)?;
    plan[0].command.as_mut()?.pop()
}

#[test]
fn expands_selected_words_once_without_reparsing() {
    let vars = [
        ("A".into(), "set".into()),
        ("E".into(), String::new()),
        ("TEXT".into(), "[true, $A]: #fragment".into()),
    ]
    .into();
    for (expr, expected) in [
        ("$A/${A}é/$$A/$${E}", "set/seté/$A/${E}"),
        ("${A:-no}", "set"),
        ("${E-default}", ""),
        ("${E:-default}", "default"),
        ("${M-default}", "default"),
        ("${A?no}", "set"),
        ("${A:?no}", "set"),
        ("${E?no}", ""),
        ("${M+yes}", ""),
        ("${A+yes}", "yes"),
        ("${E+yes}", "yes"),
        ("${E:+yes}", ""),
        ("${M:-${E:-${A:+$A}}}", "set"),
        ("${A:-${M:?secret}}", "set"),
        ("${M:+$M}", ""),
        ("$TEXT", "[true, $A]: #fragment"),
        ("${M:-true}", "true"),
        ("${M:-$${B}}", "${B}"),
        ("${A:-$${B}}", "set"),
    ] {
        assert_eq!(expression(expr, &vars).as_deref(), Some(expected), "{expr}");
    }
    for expr in [
        "$",
        "$1",
        "${}",
        "${A",
        "${A:-x",
        "${A:bad}",
        "${A/x/y}",
        "${A:-${bad!}}",
        "$PATH",
        "${M?secret}",
        "${E:?secret}",
        "${M:-$M}",
    ] {
        assert!(expression(expr, &vars).is_none(), "{expr}");
    }
}

#[test]
fn bounds_expansion_across_files_and_overridden_fields() {
    let vars = [("X".into(), "x".repeat(4096))].into();
    assert!(expression("$X", &vars).is_some());
    assert!(expression("$X!", &vars).is_none());
    let nested = |depth| format!("{}ok{}", "${M:-".repeat(depth), "}".repeat(depth));
    assert!(expression(&nested(8), &vars).is_some());
    assert!(expression(&nested(9), &vars).is_none());
    let file = format!(
        "services: {{app: {{image: docker.io/library/alpine:3.23, command: [echo{}]}}}}",
        ", '$X'".repeat(8)
    );
    assert!(document::parse(&[file.clone(), file], &vars).is_none());
    for (key, value) in [
        ("X", "x".repeat(4097)),
        ("X", "bad\nvalue".into()),
        ("bad-key", String::new()),
    ] {
        assert!(expression("ok", &[(key.into(), value)].into()).is_none());
    }
    let large = (0..16)
        .map(|i| (format!("K{i}"), "x".repeat(4096)))
        .collect();
    assert!(expression("ok", &large).is_none());
}

#[test]
fn accepts_tracked_fixture_and_literal_project() {
    let tracked = parse(include_str!("../../../tests/test-compose.yml")).unwrap();
    assert_eq!(
        tracked[0].image,
        "docker.io/testcontainers/helloworld:1.3.0"
    );
    assert_eq!(tracked[0].ports[&8080], 0);
    assert!(tracked[0].mounts.is_empty());
    let plan = parse(
        r#"
services:
  app:
    image: docker.io/library/alpine:3.23
    command: ["sleep", "120"]
    environment: {MODE: "safe"}
    volumes: ["cache:/data"]
    depends_on: [web]
  web:
    image: docker.io/library/nginx:alpine
    ports: ["127.0.0.1:18080:80/tcp"]
    volumes: ["cache:/data"]
volumes: {cache: {}}
"#,
    )
    .unwrap();
    assert_eq!(plan[0].name, "web");
    assert_eq!(plan[0].ports[&80], 18080);
    assert_eq!(plan[1].env, ["MODE=safe"]);
    assert!(plan[1].ports.is_empty());
}

#[tokio::test]
async fn late_cleanup_options_cannot_override_a_pending_receipt() {
    for complete in [true, false] {
        let mut stack = super::DockerCompose::new(std::sync::Arc::new(
            super::client::ComposeClient::Native(vec!["project.yml".into()]),
        ));
        let (send, receipt) = tokio::sync::oneshot::channel();
        stack.native_cleanup = Some(Ok(receipt));
        stack.with_remove_volumes(false).with_remove_images(true);
        assert!(stack.remove_volumes && !stack.remove_images);
        send.send(if complete {
            Ok(())
        } else {
            Err(std::io::Error::other("lost ownership"))
        })
        .unwrap();
        let result = stack.down().await;
        if complete {
            result.unwrap();
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("cleanup incomplete"));
        }
    }
}

#[test]
fn default_wait_requires_an_authoritative_health_result() {
    use super::{healthy, HealthStatusEnum::*};
    assert!(healthy(None, false).unwrap());
    assert!(healthy(Some(Some(NONE)), false).unwrap());
    assert!(healthy(Some(Some(HEALTHY)), true).unwrap());
    assert!(!healthy(Some(Some(STARTING)), true).unwrap());
    for invalid in [
        None,
        Some(None),
        Some(Some(NONE)),
        Some(Some(EMPTY)),
        Some(Some(UNHEALTHY)),
    ] {
        assert!(healthy(invalid, true).is_err());
    }
}

#[test]
fn rejects_oversized_and_deep_inputs() {
    let base = "services: {web: {image: docker.io/library/nginx:alpine}}";
    assert!(parse(&format!(
        "{base}\n#{}",
        "x".repeat(super::document::MAX_BYTES)
    ))
    .is_none());
    assert!(parse(&format!("{base}\n{}", "[".repeat(5000))).is_none());
    assert!(parse(&format!("%YAML 1.2\n---\n{base}")).is_none());
    assert!(
        parse("services: {web: &a {image: docker.io/library/nginx:alpine}, peer: *a}").is_none()
    );
}

#[test]
fn rejects_ambiguous_documents_and_unsafe_options() {
    let image = "image: docker.io/library/alpine:3.23";
    let base = format!("services:\n  app:\n    {image}\n");
    for extra in [
        "---\nservices: {}",
        "services: {}",
        "include: file",
        "  app: {}",
        "    image: other",
        "    'image': bad",
        "    container_name: shared",
        "    build: .",
        "    privileged: true",
        "    ports: [\"80:80\"]",
        "    ports: [\"80/udp\"]",
        "    ports: [\"0\"]",
        "    ports: [\"80\", \"80\"]",
        "    command: echo",
        "    command: [\"$SECRET\"]",
        "    command: &anchor [echo]",
        "    command: !!seq [echo]",
        "    environment: {A: b, A: c}",
        "    environment: {A: null}",
        "    volumes: [\"/host:/data\"]",
        "    volumes: [\"missing:/data\"]",
        "volumes: {cache: {external: true}}",
        "    depends_on: [app]",
        "    depends_on: [missing]",
        "    <<: {}",
    ] {
        assert!(parse(&format!("{base}{extra}")).is_none(), "{extra}");
    }
    assert!(parse(&format!(
        "{base}    depends_on: [b]\n  b:\n    {image}\n    depends_on: [app]"
    ))
    .is_none());
    for bad in [
        "alpine:3.23",
        "docker.io/library/alpine",
        "docker.io/bad:1@digest",
        "https://bad.io/x:1",
        "user:pass@example.org/x:1",
    ] {
        assert!(parse(&format!("services: {{app: {{image: '{bad}'}}}}")).is_none());
    }
}
