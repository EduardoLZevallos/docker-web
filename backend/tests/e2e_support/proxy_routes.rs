use std::{collections::HashMap, time::Duration};

use bollard::{
    container::{Config as ContainerConfig, CreateContainerOptions},
    models::{HostConfig, PortBinding},
    query_parameters::{InspectContainerOptions, StartContainerOptions},
};
use serde_json::{Value, json};

use super::{
    E2eHarness, HarnessOverrides, PROXY_ROUTE_CONFIG_DIR, PROXY_ROUTE_EXPORT_PATH, fixtures,
};

async fn create_proxy_target(
    h: &E2eHarness,
    name: &str,
    network_mode: &str,
    labels: HashMap<String, String>,
) -> String {
    let id = h
        .docker
        .create_container(
            Some(CreateContainerOptions {
                name: h.unique_name(name),
                platform: None,
            }),
            ContainerConfig {
                image: Some(fixtures::IMAGE.to_owned()),
                cmd: Some(vec!["sh".into(), "-c".into(), "sleep 3600".into()]),
                exposed_ports: Some(HashMap::from([
                    ("8080/tcp".into(), HashMap::new()),
                    ("8443/tcp".into(), HashMap::new()),
                ])),
                labels: Some(labels),
                host_config: Some(HostConfig {
                    network_mode: Some(network_mode.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id;
    h.docker
        .start_container(&id, None::<StartContainerOptions>)
        .await
        .unwrap_or_else(|error| panic!("start proxy target fixture: {error}"));
    id
}

fn export(generated_at: &str, hosts: Vec<Value>) -> String {
    json!({"schema_version":1,"generated_at":generated_at,"proxy_hosts":hosts}).to_string()
}

#[tokio::test]
async fn given_real_proxy_sources_when_topology_is_read_then_routes_are_sanitized_and_resolved() {
    // GIVEN a real isolated Docker Engine, one Traefik-labelled target, and an NPM export fixture
    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let sources = json!([
        {"provider":"traefik","proxy_id":"fixture-traefik"},
        {"provider":"nginx_proxy_manager","proxy_id":"fixture-npm","path":PROXY_ROUTE_EXPORT_PATH,"network":"bridge"},
        {"provider":"nginx_proxy_manager","proxy_id":"missing-npm","path":"/app/missing-proxy-export.json","network":"bridge"}
    ]);
    let overrides = HarnessOverrides::new()
        .config("proxy_route_sources", sources.to_string())
        .config(
            "proxy_route_visibility",
            json!([{"engine_id":"default","provider":"nginx_proxy_manager","proxy_id":"fixture-npm","route_id":"43","visibility":"lan_only"}]).to_string(),
        )
        .proxy_route_export(export(&generated_at, Vec::new()));

    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let mut labels = h.labels();
            labels.extend([
                ("traefik.enable".into(), "true".into()),
                ("traefik.http.routers.web.rule".into(), "Host(`proxy-e2e.test`)".into()),
                ("traefik.http.routers.web.service".into(), "web".into()),
                ("traefik.http.services.web.loadbalancer.server.port".into(), "8080".into()),
                ("traefik.http.services.web.loadbalancer.server.scheme".into(), "http".into()),
                ("traefik.tcp.routers.secure.rule".into(), "HostSNI(`secure-proxy-e2e.test`)".into()),
                ("traefik.tcp.routers.secure.service".into(), "secure".into()),
                ("traefik.tcp.routers.secure.tls".into(), "true".into()),
                ("traefik.tcp.services.secure.loadbalancer.server.port".into(), "8443".into()),
            ]);
            let target_id = create_proxy_target(h, "proxy-target", "bridge", labels).await;
            let inspect = fixtures::inspect(h, &target_id).await;
            let address = inspect
                .network_settings
                .as_ref()
                .and_then(|settings| settings.networks.as_ref())
                .and_then(|networks| networks.get("bridge"))
                .and_then(|network| network.ip_address.as_deref())
                .expect("running fixture has a bridge address")
                .to_owned();
            let export_path = h.proxy_export_path().expect("NPM export is mounted");
            let rows = vec![
                json!({"id":43,"enabled":true,"domain_names":["npm-e2e.test","NPM-E2E.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080}),
                json!({"id":44,"enabled":false,"domain_names":["disabled-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080}),
                json!({"id":45,"enabled":true,"domain_names":["external-e2e.test"],"forward_scheme":"http","forward_host":"203.0.113.10","forward_port":8080}),
                json!({"id":46,"enabled":true,"domain_names":["malformed-e2e.test"],"forward_scheme":"ftp","forward_host":address,"forward_port":8080}),
                json!({"id":48,"enabled":true,"domain_names":["duplicate-one-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080}),
                json!({"id":48,"enabled":true,"domain_names":["duplicate-two-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080}),
                json!({"id":49,"enabled":true,"domain_names":["unknown-port-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":9999}),
            ];
            std::fs::write(&export_path, export(&generated_at, rows)).unwrap();

            // WHEN the API projects the live inventory and configured provider export
            let end = tokio::time::Instant::now() + Duration::from_secs(20);
            let topology = loop {
                let body = fixtures::topology(h).await;
                let routes = body["proxy_routes"].as_array().unwrap();
                if routes.iter().any(|route| route["id"] == "web") {
                    break body;
                }
                assert!(tokio::time::Instant::now() < end, "routes did not converge: {body}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            };

            // THEN unique matches resolve, disabled and invalid rows stay hidden or unresolved,
            // external provenance remains visible, and private labels never reach the response
            let routes = topology["proxy_routes"].as_array().unwrap();
            let traefik = routes.iter().find(|route| route["provider"] == "traefik").unwrap();
            assert_eq!(traefik["engine_id"], "local");
            assert_eq!(traefik["resolution"], "resolved");
            assert_eq!(traefik["container_id"], target_id);
            assert_eq!(traefik["backend"]["match_kind"], "docker_network_address");
            assert_eq!(traefik["backend"]["container_id"], target_id);
            assert!(traefik["backend"]["network_id"].as_str().is_some());
            assert!(topology["proxy_route_sources"].as_array().unwrap().iter().any(|source| source["provider"] == "traefik" && source["proxy_id"] == "fixture-traefik"));
            let tcp = routes.iter().find(|route| route["id"] == "secure").unwrap();
            assert_eq!(tcp["resolution"], "resolved");
            assert_eq!(tcp["upstream"]["scheme"], "tcp");
            assert_eq!(tcp["hostnames"], json!(["secure-proxy-e2e.test"]));
            let npm = routes.iter().find(|route| route["id"] == "43").unwrap();
            assert_eq!(npm["resolution"], "resolved");
            assert_eq!(npm["hostnames"].as_array().unwrap().len(), 1);
            assert_eq!(npm["visibility"], "lan_only");
            let disabled = routes.iter().find(|route| route["id"] == "44").unwrap();
            assert_eq!(disabled["enabled"], false);
            assert_eq!(disabled["resolution"], "unresolved");
            assert!(disabled["container_id"].is_null());
            assert!(!routes.iter().any(|route| route["id"] == "46"));
            let external = routes.iter().find(|route| route["id"] == "45").unwrap();
            assert_eq!(external["resolution"], "external");
            let unknown_port = routes.iter().find(|route| route["id"] == "49").unwrap();
            assert_eq!(unknown_port["resolution"], "unresolved");
            assert!(unknown_port["container_id"].is_null());
            let duplicate_routes = routes.iter().filter(|route| route["id"] == "48").collect::<Vec<_>>();
            assert_eq!(duplicate_routes.len(), 2);
            assert!(duplicate_routes.iter().all(|route| route["resolution"] == "ambiguous" && route["container_id"].is_null()));
            assert!(topology["proxy_route_sources"].as_array().unwrap().iter().any(|source| source["source"] == "Nginx Proxy Manager export (missing-npm)" && source["state"] == "unavailable"));
            let response = serde_json::to_string(&topology).unwrap();
            assert!(!response.contains("traefik.http.services.web"));
            assert!(!response.contains("E2E_PROXY_ROUTE_EXPORT_FILE"));

            // WHEN the mounted NPM export becomes stale and then malformed
            let stale = time::OffsetDateTime::now_utc() - time::Duration::minutes(20);
            let stale = stale
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            std::fs::write(&export_path, export(&stale, vec![json!({"id":47,"enabled":true,"domain_names":["stale-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080})])).unwrap();
            let stale_topology = fixtures::topology(h).await;
            assert!(stale_topology["proxy_routes"].as_array().unwrap().iter().any(|route| route["id"] == "47" && route["freshness"] == "stale"));
            std::fs::write(&export_path, "{not-json").unwrap();
            let invalid_topology = fixtures::topology(h).await;
            assert!(invalid_topology["proxy_route_sources"].as_array().unwrap().iter().any(|source| source["provider"] == "nginx_proxy_manager" && source["state"] == "invalid"));
            let future = time::OffsetDateTime::now_utc() + time::Duration::minutes(10);
            let future = future
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            std::fs::write(&export_path, export(&future, Vec::new())).unwrap();
            let future_topology = fixtures::topology(h).await;
            assert!(future_topology["proxy_route_sources"].as_array().unwrap().iter().any(|source| source["provider"] == "nginx_proxy_manager" && source["state"] == "invalid" && source["diagnostic"] == "Export timestamp is in the future."));
        })
    })
    .await;
}

#[tokio::test]
async fn given_target_only_on_secondary_engine_when_routes_are_collected_then_only_unique_published_binding_resolves()
 {
    // GIVEN two isolated engines with NPM and Traefik routes to a target on the secondary engine
    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let sources = json!([
        {"provider":"nginx_proxy_manager","proxy_id":"fixture-npm","path":PROXY_ROUTE_EXPORT_PATH,"network":"bridge"},
        {"provider":"traefik","proxy_id":"fixture-traefik"}
    ]);
    let overrides = HarnessOverrides::new()
        .with_engine_count(2)
        .config("proxy_route_sources", sources.to_string())
        .config("proxy_route_visibility", json!([{"engine_id":"alpha","provider":"nginx_proxy_manager","proxy_id":"fixture-npm","route_id":"89","visibility":"public"}]).to_string())
        .proxy_route_export(export(&generated_at, Vec::new()));

    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let mut traefik_labels = h.labels();
            traefik_labels.extend([
                ("traefik.enable".into(), "true".into()),
                ("traefik.docker.network".into(), "bridge".into()),
                ("traefik.http.routers.remote.rule".into(), "Host(`remote-traefik-e2e.test`)".into()),
                ("traefik.http.routers.remote.service".into(), "remote".into()),
                ("traefik.http.services.remote.loadbalancer.server.url".into(), "http://192.0.2.11:18080".into()),
            ]);
            create_proxy_target(h, "alpha-label-owner", "none", traefik_labels).await;

            let beta = h.second_docker.as_ref().expect("second engine configured");
            fixtures::ensure_image_on_engine(beta).await;
            let mut labels = h.labels();
            labels.insert("com.docker-web.e2e.fixture".into(), "proxy-scope".into());
            let target_id = beta
                .create_container(
                    Some(CreateContainerOptions { name: h.unique_name("beta-only-proxy-target"), platform: None }),
                    ContainerConfig {
                        image: Some(fixtures::IMAGE.to_owned()),
                        cmd: Some(vec!["sh".into(), "-c".into(), "sleep 3600".into()]),
                        exposed_ports: Some(HashMap::from([("8080/tcp".into(), HashMap::new())])),
                        labels: Some(labels),
                        host_config: Some(HostConfig {
                            network_mode: Some("bridge".into()),
                            port_bindings: Some(HashMap::from([("8080/tcp".into(), Some(vec![PortBinding { host_ip: Some("0.0.0.0".into()), host_port: Some("18080".into()) }]))])),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ).await.unwrap().id;
            beta.start_container(&target_id, None::<StartContainerOptions>)
                .await
                .unwrap();
            let inspect = beta
                .inspect_container(&target_id, None::<InspectContainerOptions>)
                .await
                .unwrap();
            let address = inspect.network_settings.as_ref().and_then(|settings| settings.networks.as_ref()).and_then(|networks| networks.get("bridge")).and_then(|network| network.ip_address.as_deref()).unwrap().to_owned();
            let export_path = h.proxy_export_path().expect("NPM export is mounted");
            std::fs::write(&export_path, export(&generated_at, vec![
                json!({"id":88,"enabled":true,"domain_names":["beta-network-only-e2e.test"],"forward_scheme":"http","forward_host":address,"forward_port":8080}),
                json!({"id":89,"enabled":true,"domain_names":["beta-published-e2e.test"],"forward_scheme":"http","forward_host":"192.0.2.11","forward_port":18080}),
                json!({"id":90,"enabled":true,"domain_names":["beta-unbound-e2e.test"],"forward_scheme":"http","forward_host":"192.0.2.11","forward_port":18081}),
            ])).unwrap();

            // WHEN the API projects routes using the authoritative source and target inventories
            let topology = fixtures::topology(h).await;
            let routes = topology["proxy_routes"].as_array().unwrap();
            let network_route = routes.iter().find(|route| route["id"] == "88").unwrap();
            let published_route = routes.iter().find(|route| route["id"] == "89").unwrap();

            // THEN a network-only remote address stays unresolved while its configured published bind is scoped to Beta
            assert_eq!(network_route["engine_id"], "alpha");
            assert_eq!(network_route["resolution"], "unresolved");
            assert!(network_route["container_id"].is_null());
            assert_eq!(published_route["engine_id"], "alpha");
            assert_eq!(published_route["resolution"], "resolved");
            assert!(published_route["container_id"].is_null());
            assert_eq!(published_route["backend"]["engine_id"], "beta");
            assert_eq!(published_route["backend"]["container_id"], format!("beta:{target_id}"));
            assert_eq!(published_route["backend"]["match_kind"], "published_host_binding");
            assert_eq!(published_route["backend"]["binding"]["private_port"], 8080);
            let traefik = routes.iter().find(|route| route["id"] == "remote").unwrap();
            assert_eq!(traefik["resolution"], "resolved");
            assert_eq!(traefik["backend"], published_route["backend"]);
            let unbound = routes.iter().find(|route| route["id"] == "90").unwrap();
            assert_eq!(unbound["resolution"], "external");
            assert!(unbound["backend"].is_null());
            let ingress_row = topology["exposures"].as_array().unwrap().iter().find(|row| row["kind"] == "ingress" && row["ingress"]["route_id"] == "89").unwrap();
            assert_eq!(ingress_row["classification"], "public");
            assert!(ingress_row["container_id"].is_null());
            assert_eq!(ingress_row["ingress"]["backend"]["engine_id"], "beta");
            let binding_row = topology["exposures"].as_array().unwrap().iter().find(|row| row["kind"] == "binding" && row["container_id"] == format!("beta:{target_id}") && row["binding"]["published_port"] == 18080).unwrap();
            assert_eq!(binding_row["classification"], "unknown");

            // WHEN the target engine becomes unavailable
            h.pause_second_dind().await;
            let topology = fixtures::topology(h).await;
            h.unpause_second_dind().await;

            // THEN both routes lose their resolved backend and public exposure evidence
            let routes = topology["proxy_routes"].as_array().unwrap();
            for id in ["89", "remote"] {
                let route = routes.iter().find(|route| route["id"] == id).unwrap();
                assert_eq!(route["resolution"], "unresolved");
                assert!(route["backend"].is_null());
            }
            assert!(topology["exposures"].as_array().unwrap().iter().any(|row|
                row["ingress"]["route_id"] == "89" && row["classification"] == "unknown"
            ));
        })
    }).await;
}

fn rendered_default_root_proxy(domain: &str, host: &str) -> String {
    format!(
        r#"map $scheme $hsts_header_plain {{ https "max-age=63072000; preload"; }}
map $scheme $hsts_header_subdomains {{ https "max-age=63072000;includeSubDomains; preload"; }}
server {{
  set $forward_scheme http;
  set $server "{host}";
  set $port 8080;
  listen 80;
  server_name {domain};
  include conf.d/include/assets.conf;
  location / {{
    include conf.d/include/proxy.conf;
  }}
  include /data/nginx/custom/server_proxy[.]conf;
}}"#
    )
}

#[tokio::test]
async fn given_mounted_npm_config_directory_when_files_change_then_routes_and_coverage_follow_scans()
 {
    // GIVEN an isolated engine and an explicitly mounted read-only rendered-config directory
    let sources = json!([{"provider":"nginx_proxy_manager","proxy_id":"npm-main","network":"bridge","config_dir":PROXY_ROUTE_CONFIG_DIR}]);
    let overrides = HarnessOverrides::new()
        .config("proxy_route_sources", sources.to_string())
        .config("proxy_route_visibility", json!([{"engine_id":"default","provider":"nginx_proxy_manager","proxy_id":"npm-main","route_id":"51","visibility":"lan_only"}]).to_string())
        .proxy_route_config_directory();
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let target_id =
                create_proxy_target(h, "npm-config-target", "bridge", HashMap::new()).await;
            let inspect = fixtures::inspect(h, &target_id).await;
            let address = inspect
                .network_settings
                .as_ref()
                .and_then(|settings| settings.networks.as_ref())
                .and_then(|networks| networks.get("bridge"))
                .and_then(|network| network.ip_address.as_deref())
                .expect("running fixture has bridge address")
                .to_owned();
            let directory = h.proxy_config_dir().expect("config directory is mounted");

            // WHEN the initially empty directory is scanned
            let empty = fixtures::topology(h).await;
            // THEN the source reports a completed empty scan with explicit zero counts
            let status = empty["proxy_route_sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["proxy_id"] == "npm-main")
                .unwrap();
            assert_eq!(status["state"], "empty");
            assert_eq!(status["files_seen"], 0);
            assert_eq!(status["files_skipped"], 0);
            assert!(status["observed_at"].as_str().is_some());

            // WHEN one stock rendered proxy file and one unsupported file are added
            std::fs::write(
                directory.join("51.conf"),
                rendered_default_root_proxy("npm-config-e2e.test", &address),
            )
            .unwrap();
            std::fs::write(
                directory.join("52.conf"),
                "server { return 302 https://elsewhere.test; }",
            )
            .unwrap();
            let populated = fixtures::topology(h).await;
            // THEN valid routes survive with stable visibility identity and incomplete coverage
            let route = populated["proxy_routes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|route| route["id"] == "51")
                .unwrap();
            assert_eq!(route["proxy_id"], "npm-main");
            assert_eq!(route["resolution"], "resolved");
            assert_eq!(route["visibility"], "lan_only");
            let status = populated["proxy_route_sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["proxy_id"] == "npm-main")
                .unwrap();
            assert_eq!(status["state"], "fresh");
            assert_eq!(status["files_seen"], 2);
            assert_eq!(status["files_skipped"], 1);
            assert!(status["diagnostic"].as_str().is_some());

            // WHEN the valid file is atomically replaced and the unsupported one is removed
            let replacement = directory.join("51.conf.new");
            std::fs::write(
                &replacement,
                rendered_default_root_proxy("replaced-npm-e2e.test", &address),
            )
            .unwrap();
            std::fs::rename(replacement, directory.join("51.conf")).unwrap();
            std::fs::remove_file(directory.join("52.conf")).unwrap();
            let replaced = fixtures::topology(h).await;
            // THEN the next successful scan sees the replacement and complete coverage
            let route = replaced["proxy_routes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|route| route["id"] == "51")
                .unwrap();
            assert_eq!(route["hostnames"], json!(["replaced-npm-e2e.test"]));
            let status = replaced["proxy_route_sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["proxy_id"] == "npm-main")
                .unwrap();
            assert_eq!(status["state"], "fresh");
            assert_eq!(status["files_seen"], 1);
            assert_eq!(status["files_skipped"], 0);

            // WHEN the candidate is deleted and then replaced with a candidate symlink
            std::fs::remove_file(directory.join("51.conf")).unwrap();
            let deleted = fixtures::topology(h).await;
            assert!(
                deleted["proxy_routes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|route| route["id"] != "51")
            );
            std::fs::write(
                directory.join("target.conf"),
                rendered_default_root_proxy("symlink-target.test", &address),
            )
            .unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(directory.join("target.conf"), directory.join("53.conf"))
                .unwrap();
            let symlinked = fixtures::topology(h).await;
            let status = symlinked["proxy_route_sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["proxy_id"] == "npm-main")
                .unwrap();
            assert_eq!(status["state"], "unavailable");
            assert!(
                symlinked["proxy_routes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|route| route["id"] != "51")
            );
        })
    })
    .await;
}
