//! Exposure API regressions against isolated Docker engines.

use std::collections::HashMap;
use std::time::Duration;

use bollard::{
    container::{Config as ContainerConfig, CreateContainerOptions},
    models::{HostConfig, Ipam, IpamConfig, PortBinding},
    network::{ConnectNetworkOptions, CreateNetworkOptions},
    query_parameters::StartContainerOptions,
};
use serde_json::{Value, json};

use super::{E2eHarness, HarnessOverrides, PROXY_ROUTE_EXPORT_PATH, fixtures};

const LAN_SUBNET: &str = "198.18.48.0/24";
const LAN_GATEWAY: &str = "198.18.48.1";

async fn create_lan_network(docker: &bollard::Docker) {
    docker
        .create_network(CreateNetworkOptions::<String> {
            name: "exposure-lan".into(),
            driver: "bridge".into(),
            ipam: Ipam {
                config: Some(vec![IpamConfig {
                    subnet: Some(LAN_SUBNET.into()),
                    gateway: Some(LAN_GATEWAY.into()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("create isolated LAN fixture network");
}

async fn create_exposure_container(
    docker: &bollard::Docker,
    name: &str,
    proxy_labels: Option<HashMap<String, String>>,
) -> String {
    let bindings = HashMap::from([
        (
            "8080/tcp".into(),
            Some(vec![PortBinding {
                host_ip: Some(LAN_GATEWAY.into()),
                host_port: Some("18080".into()),
            }]),
        ),
        (
            "8081/tcp".into(),
            Some(vec![PortBinding {
                host_ip: Some("127.0.0.1".into()),
                host_port: Some("18081".into()),
            }]),
        ),
        (
            "8082/tcp".into(),
            Some(vec![PortBinding {
                host_ip: Some("0.0.0.0".into()),
                host_port: Some("18082".into()),
            }]),
        ),
    ]);
    let id = docker
        .create_container(
            Some(CreateContainerOptions::<String> {
                name: name.into(),
                platform: None,
            }),
            ContainerConfig::<String> {
                image: Some(fixtures::IMAGE.into()),
                cmd: Some(vec!["sh".into(), "-c".into(), "sleep 3600".into()]),
                exposed_ports: Some(HashMap::from([
                    ("8080/tcp".into(), HashMap::new()),
                    ("8081/tcp".into(), HashMap::new()),
                    ("8082/tcp".into(), HashMap::new()),
                ])),
                labels: proxy_labels,
                host_config: Some(HostConfig {
                    network_mode: Some("bridge".into()),
                    port_bindings: Some(bindings),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("create exposure fixture container")
        .id;
    docker
        .start_container(&id, None::<StartContainerOptions>)
        .await
        .expect("start exposure fixture container");
    docker
        .connect_network(
            "exposure-lan",
            ConnectNetworkOptions {
                container: id.clone(),
                endpoint_config: Default::default(),
            },
        )
        .await
        .expect("connect exposure fixture to configured LAN network");
    id
}

fn proxy_export(generated_at: &str, target_address: &str) -> String {
    json!({
        "schema_version": 1,
        "generated_at": generated_at,
        "proxy_hosts": [
            {"id":101,"enabled":true,"domain_names":["public-exposure.test"],"forward_scheme":"http","forward_host":target_address,"forward_port":8080},
            {"id":102,"enabled":true,"domain_names":["conflicting-exposure.test"],"forward_scheme":"http","forward_host":target_address,"forward_port":8080}
        ]
    })
    .to_string()
}

async fn topology(h: &E2eHarness) -> Value {
    let (status, body) = h.get("/api/topology").await;
    assert_eq!(status, reqwest::StatusCode::OK, "topology response: {body}");
    body
}

#[tokio::test]
async fn given_scoped_lan_and_proxy_evidence_when_topology_is_read_then_classification_stays_engine_local()
 {
    // GIVEN two private Docker engines with identical published bindings and LAN gateways.
    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("format current fixture timestamp");
    let overrides = HarnessOverrides::new()
        .with_engine_count(2)
        .config(
            "exposure_lan_networks",
            json!([{"engine_id":"alpha","cidr":LAN_SUBNET}]).to_string(),
        )
        .config(
            "proxy_route_sources",
            json!([{"provider":"nginx_proxy_manager","proxy_id":"exposure-fixture","path":PROXY_ROUTE_EXPORT_PATH,"network":"bridge"}]).to_string(),
        )
        .config(
            "proxy_route_visibility",
            json!([
                {"engine_id":"alpha","provider":"nginx_proxy_manager","proxy_id":"exposure-fixture","route_id":"101","visibility":"public"},
                {"engine_id":"alpha","provider":"nginx_proxy_manager","proxy_id":"exposure-fixture","route_id":"102","visibility":"public"},
                {"engine_id":"alpha","provider":"nginx_proxy_manager","proxy_id":"exposure-fixture","route_id":"102","visibility":"lan_only"},
                {"engine_id":"beta","provider":"nginx_proxy_manager","proxy_id":"exposure-fixture","route_id":"101","visibility":"lan_only"}
            ]).to_string(),
        )
        .proxy_route_export(json!({"schema_version":1,"generated_at":generated_at,"proxy_hosts":[]}).to_string());

    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            let beta = h.second_docker.as_ref().expect("second isolated engine");
            fixtures::ensure_image_on_engine(&h.docker).await;
            fixtures::ensure_image_on_engine(beta).await;
            create_lan_network(&h.docker).await;
            create_lan_network(beta).await;
            let alpha_id =
                create_exposure_container(&h.docker, "alpha-exposure-target", None).await;
            let beta_id = create_exposure_container(beta, "beta-exposure-target", None).await;
            let alpha_inspect = h
                .docker
                .inspect_container(
                    &alpha_id,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .expect("inspect alpha proxy target");
            let alpha_address = alpha_inspect
                .network_settings
                .as_ref()
                .and_then(|settings| settings.networks.as_ref())
                .and_then(|networks| networks.get("bridge"))
                .and_then(|network| network.ip_address.as_deref())
                .expect("alpha proxy target has a bridge IP")
                .to_owned();
            // The NPM source uses the real alpha container IP; its public and conflicting rows
            // must remain scoped to alpha even though beta declares visibility for the same ID.
            let export_path = h.proxy_export_path().expect("route fixture is mounted");
            std::fs::write(&export_path, proxy_export(&generated_at, &alpha_address))
                .expect("write NPM exposure export");

            // WHEN the backend projects both engines' bindings and the configured proxy source.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let body = loop {
                let body = topology(h).await;
                let rows = body["exposures"].as_array().expect("exposure rows");
                if rows
                    .iter()
                    .any(|row| row["kind"] == "ingress" && row["ingress"]["route_id"] == "101")
                {
                    break body;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "proxy exposures did not converge: {body}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            };

            // THEN specific LAN evidence applies only on alpha, loopback/wildcard stay conservative,
            // and a beta visibility key cannot change alpha's public route.
            let rows = body["exposures"].as_array().expect("exposure rows");
            let binding = |engine: &str, address: &str| {
                rows.iter()
                    .find(|row| {
                        row["engine_id"] == engine
                            && row["kind"] == "binding"
                            && row["binding"]["host_ip"] == address
                    })
                    .expect("expected published binding row")
            };
            assert_eq!(binding("alpha", LAN_GATEWAY)["classification"], "lan");
            assert_eq!(binding("beta", LAN_GATEWAY)["classification"], "unknown");
            assert_eq!(binding("alpha", "127.0.0.1")["classification"], "loopback");
            assert_eq!(binding("alpha", "0.0.0.0")["classification"], "unknown");
            let public = rows
                .iter()
                .find(|row| row["kind"] == "ingress" && row["ingress"]["route_id"] == "101")
                .expect("public ingress row");
            assert_eq!(public["engine_id"], "alpha");
            assert_eq!(public["classification"], "public");
            assert_eq!(public["container_id"], format!("alpha:{alpha_id}"));
            let conflicting = rows
                .iter()
                .find(|row| row["kind"] == "ingress" && row["ingress"]["route_id"] == "102")
                .expect("conflicting ingress row");
            assert_eq!(conflicting["classification"], "unknown");
            assert!(
                conflicting["ingress"]["diagnostic"]
                    .as_str()
                    .unwrap()
                    .contains("Conflicting configured visibility")
            );
            assert_eq!(conflicting["container_id"], format!("alpha:{alpha_id}"));
            assert_eq!(
                binding("beta", LAN_GATEWAY)["container_id"],
                format!("beta:{beta_id}")
            );
            assert!(
                rows.iter()
                    .all(|row| row["engine_id"] != "beta" || row["kind"] != "ingress")
            );
        })
    })
    .await;
}
