//! Host listener evidence across the isolated backend and Docker Engine boundary.
use super::{E2eHarness, HarnessOverrides};
use bollard::{
    container::{Config as ContainerConfig, CreateContainerOptions},
    image::CreateImageOptions,
    models::HostConfig,
    query_parameters::{InspectContainerOptions, StartContainerOptions, StopContainerOptions},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;

const IMAGE: &str = "python:3.12-alpine";
const TCP_PORT: u16 = 25081;
const UDP_PORT: u16 = 25082;
const ESTIMATED_PORT: u16 = 25083;
const CONFIGURED_PORT: u16 = 25084;

async fn ensure_python_image(h: &E2eHarness) {
    let mut stream = h.docker.create_image(
        Some(CreateImageOptions {
            from_image: IMAGE,
            ..Default::default()
        }),
        None,
        None,
    );
    while let Some(result) = stream.next().await {
        result.unwrap_or_else(|error| panic!("pull {IMAGE}: {error}"));
    }
}

fn snapshot(generated_at: &str, listeners: Value, status: &str) -> String {
    snapshot_for_engine(generated_at, listeners, status, "local")
}

fn snapshot_for_engine(
    generated_at: &str,
    listeners: Value,
    status: &str,
    engine_id: &str,
) -> String {
    json!({
        "schema_version": 1,
        "engine_id": engine_id,
        "generated_at": generated_at,
        "status": status,
        "listeners": listeners,
    })
    .to_string()
}

fn listener(container_id: &str, started_at: &str, pid: u32, protocol: &str, port: u16) -> Value {
    json!({
        "container_id": container_id,
        "container_started_at": started_at,
        "pid": pid,
        "process_started_at": started_at,
        "namespace_id": "net:[4026534001]",
        "protocol": protocol,
        "address": "0.0.0.0",
        "address_family": "ipv4",
        "port": port,
        "socket_state": if protocol == "tcp" { "tcp_listen" } else { "udp_bound" },
    })
}

async fn topology(h: &E2eHarness) -> Value {
    let (status, body) = h.get("/api/topology").await;
    assert_eq!(status, reqwest::StatusCode::OK, "topology: {body}");
    body
}

#[tokio::test]
async fn topology_host_listener_snapshot_lifecycle_and_provenance_are_scoped() {
    let initial_sample_time = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("format initial listener sample time");
    let sources = json!([{
        "engine_id": "default",
        "path": super::HOST_LISTENER_SNAPSHOT_PATH,
    }]);
    let hints = json!([{
        "engine_id": "default",
        "container_name": "listener-e2e-workload",
        "protocol": "udp",
        "address": "127.0.0.1",
        "port": CONFIGURED_PORT,
        "description": "operator-confirmed listener",
    }]);
    let overrides = HarnessOverrides::new()
        .config("host_listener_sources", sources.to_string())
        .config("host_listener_hints", hints.to_string())
        .config("host_listener_estimates_enabled", "true")
        .host_listener_snapshot(snapshot(&initial_sample_time, json!([]), "available"));

    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN a private DinD workload with live TCP and UDP sockets and an exposed-port hint
            ensure_python_image(h).await;
            let socket_script = format!(
                "import socket,time; tcp=socket.socket(); tcp.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); tcp.bind(('0.0.0.0',{TCP_PORT})); tcp.listen(); udp=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); udp.bind(('0.0.0.0',{UDP_PORT})); time.sleep(3600)"
            );
            let labels = super::fixtures::fixture_labels(h, "host-listener");
            let mut exposed = HashMap::new();
            exposed.insert(format!("{ESTIMATED_PORT}/tcp"), HashMap::new());
            let id = h
                .docker
                .create_container(
                    Some(CreateContainerOptions::<String> {
                        name: "listener-e2e-workload".into(),
                        platform: None,
                    }),
                    ContainerConfig {
                        image: Some(IMAGE.into()),
                        cmd: Some(vec!["python3".into(), "-c".into(), socket_script]),
                        exposed_ports: Some(exposed),
                        labels: Some(labels),
                        host_config: Some(HostConfig {
                            network_mode: Some("host".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_or_else(|error| panic!("create host listener workload: {error}"))
                .id;
            h.docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .unwrap_or_else(|error| panic!("start host listener workload: {error}"));
            let inspect = h
                .docker
                .inspect_container(&id, None::<InspectContainerOptions>)
                .await
                .unwrap_or_else(|error| panic!("inspect host listener workload: {error}"));
            let started_at = inspect
                .state
                .as_ref()
                .and_then(|state| state.started_at.clone())
                .expect("running container has Docker StartedAt");
            let pid = inspect
                .state
                .as_ref()
                .and_then(|state| state.pid)
                .filter(|pid| *pid > 0)
                .expect("running container has a process ID") as u32;
            let generated_at = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .expect("format listener sample time");
            let sample = json!([
                listener(&id, &started_at, pid, "tcp", TCP_PORT),
                listener(&id, &started_at, pid, "tcp", TCP_PORT),
                listener(&id, &started_at, pid + 1, "udp", UDP_PORT),
                listener(&"f".repeat(64), &started_at, pid + 2, "udp", UDP_PORT),
            ]);
            let path = h
                .host_listener_snapshot_path()
                .expect("listener snapshot fixture path exists");
            std::fs::write(
                &path,
                snapshot_for_engine(&generated_at, sample, "available", "default"),
            )
                .expect("write fresh listener snapshot");

            // WHEN the topology endpoint reads a fresh sample with one exact duplicate and one conflict
            let body = topology(h).await;
            let rows = body["host_listeners"].as_array().expect("listener rows");
            let observed: Vec<_> = rows
                .iter()
                .filter(|row| row["provenance"] == "observed")
                .collect();

            // THEN TCP deduplicates and attributes, UDP conflict stays unknown, and hints keep their provenance
            assert_eq!(observed.len(), 3, "listener rows: {rows:?}");
            let tcp: Vec<_> = observed
                .iter()
                .filter(|row| row["port"] == TCP_PORT)
                .collect();
            assert_eq!(tcp.len(), 1, "duplicate TCP observation: {observed:?}");
            assert_eq!(tcp[0]["attribution"], "attributed");
            assert_eq!(tcp[0]["container_id"], id);
            let udp: Vec<_> = observed
                .iter()
                .filter(|row| row["port"] == UDP_PORT)
                .collect();
            assert_eq!(udp.len(), 2, "conflicting UDP observation: {observed:?}");
            assert!(udp.iter().all(|row| row["attribution"] == "unknown"));
            assert!(udp.iter().all(|row| row["container_id"].is_null()));
            assert!(rows.iter().any(|row| {
                row["port"] == ESTIMATED_PORT && row["provenance"] == "estimated"
            }));
            assert!(rows.iter().any(|row| {
                row["port"] == CONFIGURED_PORT && row["provenance"] == "configured"
            }));

            // WHEN the observer snapshot is unavailable, then stale, and then reused across a restart
            std::fs::write(&path, snapshot(&generated_at, json!([]), "unavailable"))
                .expect("write unavailable listener snapshot");
            let unavailable = topology(h).await;
            assert_eq!(unavailable["host_listener_sources"][0]["state"], "unavailable");
            assert!(unavailable["host_listeners"]
                .as_array()
                .expect("unavailable listeners")
                .iter()
                .all(|row| row["provenance"] != "observed"));

            let stale_at = (time::OffsetDateTime::now_utc() - time::Duration::seconds(180))
                .format(&time::format_description::well_known::Rfc3339)
                .expect("format stale timestamp");
            std::fs::write(&path, snapshot(&stale_at, json!([]), "available"))
                .expect("write stale listener snapshot");
            let stale = topology(h).await;
            assert_eq!(stale["host_listener_sources"][0]["state"], "unavailable");

            let fresh_at = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .expect("format restart sample time");
            std::fs::write(
                &path,
                snapshot(
                    &fresh_at,
                    json!([listener(&id, &started_at, pid, "tcp", TCP_PORT)]),
                    "available",
                ),
            )
            .expect("write pre-restart listener snapshot");
            h.docker
                .stop_container(
                    &id,
                    Some(StopContainerOptions {
                        t: Some(1),
                        ..Default::default()
                    }),
                )
                .await
                .unwrap_or_else(|error| panic!("stop listener workload: {error}"));
            tokio::time::sleep(Duration::from_secs(1)).await;
            h.docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .unwrap_or_else(|error| panic!("restart listener workload: {error}"));
            tokio::time::sleep(Duration::from_secs(6)).await;
            let restarted = topology(h).await;

            // THEN the previous Docker lifecycle cannot retain listener attribution
            assert!(restarted["host_listeners"]
                .as_array()
                .expect("restarted listeners")
                .iter()
                .all(|row| row["provenance"] != "observed" || row["container_id"] != id));
        })
    })
    .await;
}
