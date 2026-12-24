//! End-to-end behavior for three isolated Docker Engines.

use std::{collections::HashMap, time::Duration};

use bollard::{
    container::{Config as ContainerConfig, CreateContainerOptions},
    models::{HostConfig, Mount, MountTypeEnum, PortBinding},
    network::CreateNetworkOptions,
    volume::{CreateVolumeOptions, RemoveVolumeOptions},
};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::{Instant, sleep};

use super::{E2eHarness, HarnessOverrides, fixtures};

async fn seed_engine(docker: &bollard::Docker, name: &str) {
    let mut image = docker.create_image(
        Some(bollard::image::CreateImageOptions {
            from_image: fixtures::IMAGE,
            ..Default::default()
        }),
        None,
        None,
    );
    while let Some(result) = image.next().await {
        result.unwrap_or_else(|error| panic!("pull test image on {name}: {error}"));
    }
    let network = docker
        .create_network(CreateNetworkOptions::<String> {
            name: "duplicate-network".into(),
            ..Default::default()
        })
        .await
        .unwrap_or_else(|error| panic!("create network on {name}: {error}"))
        .id;
    let id = docker
        .create_container(
            Some(CreateContainerOptions::<String> {
                name: "same-container".into(),
                platform: None,
            }),
            ContainerConfig::<String> {
                image: Some(fixtures::IMAGE.into()),
                cmd: Some(vec!["sh".into(), "-c".into(), "sleep 300".into()]),
                exposed_ports: Some(HashMap::from([("80/tcp".into(), HashMap::new())])),
                host_config: Some(HostConfig {
                    network_mode: Some(network),
                    port_bindings: Some(HashMap::from([(
                        "80/tcp".into(),
                        Some(vec![PortBinding {
                            host_ip: Some("127.0.0.1".into()),
                            host_port: Some("18080".into()),
                        }]),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("create container on {name}: {error}"))
        .id;
    docker
        .start_container(
            &id,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
        .unwrap_or_else(|error| panic!("start container on {name}: {error}"));
}

async fn topology(h: &E2eHarness) -> Value {
    let (status, body) = h.get("/api/topology").await;
    assert_eq!(status, reqwest::StatusCode::OK, "topology response: {body}");
    body
}

#[tokio::test]
async fn given_duplicate_volume_names_on_multiple_engines_when_topology_loaded_then_mount_edges_remain_host_scoped()
 {
    // GIVEN two isolated Docker engines with a same-named named volume and mounted container each.
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            let beta = h.second_docker.as_ref().expect("second engine fixture");
            seed_engine(&h.docker, "alpha").await;
            seed_engine(beta, "beta").await;
            let volume_name = h.unique_name("same-named-volume");
            for docker in [&h.docker, beta] {
                docker
                    .create_volume(CreateVolumeOptions {
                        name: volume_name.clone(),
                        driver: "local".into(),
                        driver_opts: HashMap::new(),
                        labels: HashMap::new(),
                    })
                    .await
                    .unwrap();
            }
            let alpha_id = create_volume_user(
                &h.docker,
                "alpha-volume-user",
                &volume_name,
                &["/data", "/backup"],
            )
            .await;
            let beta_id =
                create_volume_user(beta, "beta-volume-user", &volume_name, &["/data"]).await;

            // WHEN topology is read from the actual Docker engines.
            let result = topology(h).await;

            // THEN each engine has a distinct volume identity and every mount edge stays on its owner.
            let volumes = result["volumes"].as_array().unwrap();
            let alpha_volume = format!("alpha:{volume_name}");
            let beta_volume = format!("beta:{volume_name}");
            assert!(
                volumes
                    .iter()
                    .any(|volume| volume["id"] == alpha_volume && volume["host_id"] == "alpha")
            );
            assert!(
                volumes
                    .iter()
                    .any(|volume| volume["id"] == beta_volume && volume["host_id"] == "beta")
            );
            let edges = result["edges"].as_array().unwrap();
            let alpha_edges = edges
                .iter()
                .filter(|edge| {
                    edge["kind"] == "mount" && edge["source"] == format!("alpha:{alpha_id}")
                })
                .collect::<Vec<_>>();
            let beta_edges = edges
                .iter()
                .filter(|edge| {
                    edge["kind"] == "mount" && edge["source"] == format!("beta:{beta_id}")
                })
                .collect::<Vec<_>>();
            assert_eq!(alpha_edges.len(), 2, "{alpha_edges:?}");
            assert_eq!(beta_edges.len(), 1, "{beta_edges:?}");
            assert!(
                alpha_edges
                    .iter()
                    .all(|edge| edge["target"] == alpha_volume)
            );
            assert!(beta_edges.iter().all(|edge| edge["target"] == beta_volume));
            assert!(
                alpha_edges
                    .iter()
                    .any(|edge| edge["destination"] == "/backup" && edge["read_only"] == true)
            );
        })
    })
    .await;
}

async fn create_volume_user(
    docker: &bollard::Docker,
    container_name: &str,
    volume_name: &str,
    destinations: &[&str],
) -> String {
    docker
        .create_container(
            Some(CreateContainerOptions::<String> {
                name: container_name.into(),
                platform: None,
            }),
            ContainerConfig::<String> {
                image: Some(fixtures::IMAGE.into()),
                host_config: Some(HostConfig {
                    mounts: Some(
                        destinations
                            .iter()
                            .map(|destination| Mount {
                                typ: Some(MountTypeEnum::VOLUME),
                                source: Some(volume_name.into()),
                                target: Some((*destination).into()),
                                read_only: Some(true),
                                ..Default::default()
                            })
                            .collect(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn given_named_volume_when_created_and_removed_then_scoped_events_invalidate_topology() {
    // GIVEN a real two-engine service with an event stream subscribed.
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            let beta = h.second_docker.as_ref().expect("second engine fixture");
            let response = h
                .http
                .get(format!("{}/api/topology/events", h.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let mut body = response.bytes_stream();
            let name = h.unique_name("volume-event");

            // WHEN the named volume is created on beta.
            beta.create_volume(CreateVolumeOptions {
                name: name.clone(),
                driver: "local".into(),
                driver_opts: HashMap::new(),
                labels: HashMap::new(),
            })
            .await
            .unwrap();
            let created = read_volume_event(&mut body, &name).await;

            // THEN the invalidation identifies the configured engine and sanitized resource.
            assert!(created.contains("\"engine_id\":\"beta\""), "{created}");
            assert!(created.contains(&format!("beta:{name}")), "{created}");
            assert!(!created.contains("Attributes"), "{created}");

            // WHEN the named volume is removed on beta.
            beta.remove_volume(&name, Some(RemoveVolumeOptions { force: false }))
                .await
                .unwrap();
            let removed = read_volume_event(&mut body, &name).await;

            // THEN Docker's destroy event also invalidates only the scoped volume identity.
            assert!(removed.contains("\"engine_id\":\"beta\""), "{removed}");
            assert!(removed.contains(&format!("beta:{name}")), "{removed}");
            assert!(removed.contains("\"kind\":\"volume\""), "{removed}");
        })
    })
    .await;
}

async fn read_volume_event<S, B>(body: &mut S, name: &str) -> String
where
    S: futures_util::Stream<Item = Result<B, reqwest::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut frame = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !frame.contains("\"kind\":\"volume\"")
            || !frame.contains(name)
            || !frame.contains("\"reconcile\":false")
        {
            let chunk = body.next().await.expect("event stream ended").unwrap();
            frame.push_str(&String::from_utf8_lossy(chunk.as_ref()));
        }
    })
    .await
    .expect("named volume events should reach the browser stream");
    frame
}

#[tokio::test]
async fn given_multiple_engines_when_second_engine_changes_then_event_uses_scoped_engine_and_resource_ids()
 {
    // GIVEN a real multi-engine service with an event subscription and an isolated second engine.
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            let beta = h.second_docker.as_ref().expect("second engine fixture");
            seed_engine(beta, "beta").await;
            let response = h
                .http
                .get(format!("{}/api/topology/events", h.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let mut body = response.bytes_stream();
            let container_id = beta
                .create_container(
                    Some(CreateContainerOptions::<String> {
                        name: "event-scoped-container".into(),
                        platform: None,
                    }),
                    ContainerConfig::<String> {
                        image: Some(fixtures::IMAGE.into()),
                        cmd: Some(vec!["sh".into(), "-c".into(), "sleep 300".into()]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .id;

            // WHEN a new container is created on the second engine.
            let mut frame = String::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !frame.contains(&container_id) || !frame.contains("\"engine_id\":\"beta\"") {
                    if let Some(chunk) = body.next().await {
                        frame.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                    }
                }
            })
            .await
            .expect("the second engine should emit its scoped invalidation");

            // THEN the event keeps the real engine and resource IDs used by the topology API.
            assert!(frame.contains(&format!("beta:{container_id}")));
            assert!(!frame.contains("Attributes"));
            beta.remove_container(
                &container_id,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        })
    })
    .await;
}

#[tokio::test]
async fn given_three_engines_with_duplicate_names_when_one_goes_offline_then_other_two_stay_visible_and_recover()
 {
    // GIVEN three independent Testcontainers Docker daemons with identical fixture names.
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(3), |h| {
        Box::pin(async move {
            let beta = h.second_docker.as_ref().expect("second engine fixture");
            let gamma = h.third_docker.as_ref().expect("third engine fixture");
            seed_engine(&h.docker, "alpha").await;
            seed_engine(beta, "beta").await;
            seed_engine(gamma, "gamma").await;

            // WHEN the combined topology is refreshed.
            let initial = topology(h).await;
            let containers = initial["containers"].as_array().expect("containers array");
            let networks = initial["networks"].as_array().expect("networks array");
            assert_eq!(containers.len(), 3);
            assert_eq!(
                networks
                    .iter()
                    .filter(|item| item["name"] == "duplicate-network")
                    .count(),
                3
            );
            assert_eq!(
                containers
                    .iter()
                    .filter(|item| item["name"] == "same-container")
                    .count(),
                3
            );
            assert_eq!(
                containers
                    .iter()
                    .map(|item| item["id"].as_str().unwrap())
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                3
            );
            for host_id in ["alpha", "beta", "gamma"] {
                let container = containers
                    .iter()
                    .find(|item| item["host_id"] == host_id)
                    .expect("host-scoped container");
                assert_eq!(container["ports"][0]["host_ip"], "127.0.0.1");
                assert_eq!(container["ports"][0]["public"], 18080);
            }
            let edges = initial["edges"].as_array().expect("membership edges");
            assert_eq!(edges.len(), 3);
            for host_id in ["alpha", "beta", "gamma"] {
                let container = containers
                    .iter()
                    .find(|item| item["host_id"] == host_id)
                    .unwrap();
                let network = networks
                    .iter()
                    .find(|item| item["host_id"] == host_id && item["name"] == "duplicate-network")
                    .unwrap();
                assert!(edges.iter().any(
                    |edge| edge["source"] == container["id"] && edge["target"] == network["id"]
                ));
                assert!(!edges.iter().any(
                    |edge| edge["source"] == container["id"] && edge["target"] != network["id"]
                ));
            }
            assert_eq!(initial["hosts"].as_array().expect("hosts array").len(), 3);
            assert_eq!(initial["hosts"][1]["lan_address"], "192.0.2.11");
            assert_eq!(initial["hosts"][1]["lan_subnets"][0], "192.0.2.0/24");
            assert_eq!(initial["hosts"][2]["lan_address"], "192.0.2.12");

            // WHEN beta is stopped, alpha and gamma must continue to return data while beta reports offline.
            h.pause_second_dind().await;
            let deadline = Instant::now() + Duration::from_secs(30);
            let offline = loop {
                let body = topology(h).await;
                if body["hosts"].as_array().is_some_and(|hosts| {
                    hosts
                        .iter()
                        .any(|host| host["id"] == "beta" && host["online"] == false)
                }) {
                    break body;
                }
                assert!(
                    Instant::now() < deadline,
                    "beta did not become offline: {body}"
                );
                sleep(Duration::from_millis(300)).await;
            };
            assert!(
                offline["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["host_id"] == "alpha")
            );
            assert!(
                offline["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["host_id"] == "gamma")
            );
            assert_eq!(offline["containers"].as_array().unwrap().len(), 2);
            assert!(offline["hosts"][0]["online"].as_bool().unwrap());
            assert!(offline["hosts"][2]["online"].as_bool().unwrap());
            assert!(offline["hosts"][1]["last_successful_refresh"].is_string());

            // THEN restarting beta restores its nodes without changing healthy engine identities.
            h.unpause_second_dind().await;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let body = topology(h).await;
                if body["hosts"].as_array().is_some_and(|hosts| {
                    hosts
                        .iter()
                        .any(|host| host["id"] == "beta" && host["online"] == true)
                }) && body["containers"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["host_id"] == "beta"))
                {
                    assert_eq!(body["containers"].as_array().unwrap().len(), 3);
                    let recovered_ids: std::collections::HashSet<_> = body["containers"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["id"].as_str().unwrap())
                        .collect();
                    let initial_ids: std::collections::HashSet<_> = initial["containers"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["id"].as_str().unwrap())
                        .collect();
                    assert_eq!(recovered_ids, initial_ids);
                    break;
                }
                assert!(Instant::now() < deadline, "beta did not recover: {body}");
                sleep(Duration::from_millis(300)).await;
            }
        })
    })
    .await;
}

#[tokio::test]
async fn given_named_engine_socket_missing_at_startup_when_socket_appears_then_engine_recovers_without_restart()
 {
    // GIVEN two isolated engines, with beta's configured socket alias absent during backend startup.
    E2eHarness::run_with_overrides(
        HarnessOverrides::new().with_missing_second_socket_at_startup(),
        |h| {
            Box::pin(async move {
                seed_engine(&h.docker, "alpha").await;
                seed_engine(
                    h.second_docker.as_ref().expect("second engine fixture"),
                    "beta",
                )
                .await;
                let backend_identity = h.backend_identity().await;

                // WHEN topology is fetched before beta's socket alias exists.
                let initial = topology(h).await;
                assert_eq!(initial["containers"].as_array().unwrap().len(), 1);
                assert_eq!(initial["containers"][0]["host_id"], "alpha");
                assert_eq!(initial["hosts"].as_array().unwrap().len(), 2);
                assert_eq!(initial["hosts"][0]["online"], true);
                assert_eq!(initial["hosts"][1]["id"], "beta");
                assert_eq!(initial["hosts"][1]["online"], false);

                // WHEN beta's socket alias is created after startup.
                h.make_second_socket_available();
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let recovered = topology(h).await;
                    if recovered["hosts"].as_array().is_some_and(|hosts| {
                        hosts
                            .iter()
                            .any(|host| host["id"] == "beta" && host["online"] == true)
                    }) && recovered["containers"]
                        .as_array()
                        .is_some_and(|containers| {
                            containers
                                .iter()
                                .any(|container| container["host_id"] == "beta")
                        })
                    {
                        // THEN beta returns while alpha and the backend process remain healthy.
                        assert!(
                            recovered["containers"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|container| container["host_id"] == "alpha")
                        );
                        assert_eq!(h.backend_identity().await, backend_identity);
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "beta did not recover: {recovered}"
                    );
                    sleep(Duration::from_millis(300)).await;
                }
            })
        },
    )
    .await;
}
