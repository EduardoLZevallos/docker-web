use std::collections::HashMap;
use std::time::Duration;

use bollard::{
    Docker,
    container::{Config, CreateContainerOptions, StopContainerOptions},
    models::{HostConfig, PortBinding},
};
use serde_json::{Value, json};

use super::{E2eHarness, HarnessOverrides, fixtures};

async fn start_reference_container(
    docker: &Docker,
    name: &str,
    labels: HashMap<String, String>,
    host_config: HostConfig,
) -> String {
    let exposed_ports = host_config.port_bindings.as_ref().map(|bindings| {
        bindings
            .keys()
            .map(|port| (port.clone(), HashMap::new()))
            .collect()
    });
    let id = docker
        .create_container(
            Some(CreateContainerOptions {
                name: name.to_owned(),
                platform: None,
            }),
            Config {
                image: Some(fixtures::IMAGE.to_owned()),
                cmd: Some(vec!["sleep".into(), "3600".into()]),
                labels: Some(labels),
                exposed_ports,
                host_config: Some(host_config),
                ..Default::default()
            },
        )
        .await
        .expect("create reference fixture")
        .id;
    docker
        .start_container(
            &id,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
        .expect("start reference fixture");
    id
}

#[tokio::test]
async fn topology_declared_references_scoped_inventory_proves_only_current_targets() {
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            // GIVEN same-named targets on two private Engines and one source on Alpha's bridge
            fixtures::ensure_image(h).await;
            let beta = h.second_docker.as_ref().expect("second Engine is available");
            fixtures::ensure_image_on_engine(beta).await;
            let network = fixtures::create_network(h, "application-net", "bridge", false, "application-references").await;
            let peer = start_reference_container(
                &h.docker,
                "application-db",
                h.labels(),
                HostConfig { network_mode: Some(network.name.clone()), ..Default::default() },
            ).await;
            let address = fixtures::inspect(h, &peer).await.network_settings.unwrap().networks.unwrap()
                [&network.name].ip_address.clone().expect("peer has an address");
            let remote = start_reference_container(
                beta,
                "application-db",
                h.labels(),
                HostConfig {
                    port_bindings: Some(HashMap::from([(
                        "80/tcp".into(),
                        Some(vec![PortBinding { host_ip: Some("0.0.0.0".into()), host_port: Some("18081".into()) }]),
                    )])),
                    ..Default::default()
                },
            ).await;
            let mut labels = h.labels();
            for (id, value) in [
                ("address", json!({"host":address,"port":5432,"network":network.name})),
                ("alias", json!({"host":"db","port":5432,"network":network.name})),
                ("declared", json!({"host":"db","port":5432,"network":network.name,"target_container":"application-db"})),
                ("self", json!({"host":"web","port":5432,"network":network.name,"target_container":"application-web"})),
                ("default-bridge", json!({"host":address,"port":5432,"network":"bridge"})),
                ("missing-network", json!({"host":address,"port":5432,"network":"absent"})),
                ("missing-target", json!({"host":"db","port":5432,"network":network.name,"target_container":"absent"})),
                ("published", json!({"host":"192.0.2.11","port":18081})),
                ("unbound", json!({"host":"192.0.2.11","port":18082})),
                ("invalid", json!({"host":"db","port":5432,"network":network.name,"token":"discard-this-label-value"})),
                ("invalid-ID", json!({"host":"db","port":5432,"network":network.name})),
            ] {
                labels.insert(format!("docker-web.reference.{id}"), value.to_string());
            }
            for index in 0..17 {
                labels.insert(format!("docker-web.reference.zz-{index:02}"), json!({"host":"db","port":5432,"network":network.name}).to_string());
            }
            let source = start_reference_container(
                &h.docker,
                "application-web",
                labels,
                HostConfig { network_mode: Some(network.name.clone()), ..Default::default() },
            ).await;

            // WHEN topology is read for both Engines
            let topology = fixtures::topology(h).await;
            let references = topology["application_references"].as_array().unwrap();
            let source_id = format!("alpha:{source}");
            let reference = |id: &str| -> &Value {
                references.iter().find(|row| row["reference_id"] == id && row["source_container_id"] == source_id)
                    .unwrap_or_else(|| panic!("missing reference {id}"))
            };

            // THEN attachment, declared name and published-port evidence stay correctly scoped
            assert_eq!(references.len(), 16);
            for (id, kind) in [("address", "network_address"), ("declared", "declared_container")] {
                assert_eq!(reference(id)["match_kind"], kind);
                assert_eq!(reference(id)["target_container_id"], format!("alpha:{peer}"));
                assert_eq!(reference(id)["network_id"], format!("alpha:{}", network.id));
            }
            assert_eq!(reference("published")["match_kind"], "published_host_binding");
            assert_eq!(reference("published")["target_container_id"], format!("beta:{remote}"));
            for (id, reason) in [
                ("alias", "name_evidence_missing"),
                ("self", "self_reference"),
                ("default-bridge", "network_unavailable"),
                ("missing-network", "network_unavailable"),
                ("missing-target", "target_unavailable"),
                ("unbound", "published_binding_unavailable"),
            ] {
                assert_eq!(reference(id)["reason"], reason);
                assert!(reference(id)["target_container_id"].is_null());
            }
            let diagnostics = topology["application_reference_diagnostics"].as_array().unwrap();
            assert!(diagnostics.iter().any(|row| row["code"] == "invalid_reference" && row["reference_id"] == "invalid"));
            assert!(diagnostics.iter().any(|row| row["code"] == "invalid_reference" && row["reference_id"].is_null()));
            assert!(diagnostics.iter().any(|row| row["code"] == "reference_limit"));
            assert!(!topology.to_string().contains("discard-this-label-value"));

            // WHEN the same-Engine target stops
            h.docker.stop_container(&peer, Some(StopContainerOptions { t: 0 })).await.expect("stop same-Engine target");
            fixtures::wait_state(h, &peer, "exited", Duration::from_secs(5)).await;
            let refreshed = fixtures::topology(h).await;

            // THEN both local matches clear and the other Engine's published match remains
            let updated = refreshed["application_references"].as_array().unwrap();
            for id in ["address", "declared"] {
                let row = updated.iter().find(|row| row["reference_id"] == id).expect("known reference remains");
                assert_eq!(row["resolution"], "unresolved");
                assert!(matches!(row["reason"].as_str(), Some("target_unavailable" | "network_unavailable")));
                assert!(row["target_container_id"].is_null());
            }
            assert!(updated.iter().any(|row| row["reference_id"] == "published" && row["target_container_id"] == format!("beta:{remote}")));
        })
    }).await;
}
