#![cfg(unix)]

use std::{path::Path, time::Duration};

use docker_web::{
    config::{Config, DockerHostConfig, DockerTlsConfig},
    docker::DockerClient,
};
use tempfile::TempDir;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt, core::ContainerPort, runners::AsyncRunner,
};
use tokio::time::{Instant, sleep};

const TLS_FIXTURE_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

fn tls_config(endpoint: String, cert_dir: &Path, missing_client_credentials: bool) -> Config {
    Config {
        discovery_interval: 30,
        docker_socket_path: "/unused/docker.sock".into(),
        docker_hosts: vec![DockerHostConfig {
            id: "tls-engine".into(),
            name: "TLS fixture".into(),
            endpoint,
            lan_address: None,
            lan_subnets: Vec::new(),
            tls: Some(DockerTlsConfig {
                ca_cert: cert_dir.join("client-ca.pem"),
                client_cert: cert_dir.join(if missing_client_credentials {
                    "missing-client-cert.pem"
                } else {
                    "client-cert.pem"
                }),
                client_key: cert_dir.join(if missing_client_credentials {
                    "missing-client-key.pem"
                } else {
                    "client-key.pem"
                }),
            }),
        }],
        application_reference_sources: Vec::new(),
        docker_timeout_seconds: 10,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        compose_sources: Vec::new(),
        proxy_route_sources: Vec::new(),
        proxy_route_visibility: Vec::new(),
        exposure_lan_networks: Vec::new(),
        host_listener_sources: Vec::new(),
        host_listener_hints: Vec::new(),
        host_listener_estimates_enabled: false,
        auth: None,
    }
}

async fn copy_tls_file(
    container: &ContainerAsync<GenericImage>,
    container_path: &str,
    target: &Path,
) -> Result<(), String> {
    container
        .copy_file_from(container_path, target.to_path_buf())
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn wait_for_tls_material(container: &ContainerAsync<GenericImage>, cert_dir: &TempDir) {
    let files = [
        ("/certs/client/ca.pem", "client-ca.pem"),
        ("/certs/client/cert.pem", "client-cert.pem"),
        ("/certs/client/key.pem", "client-key.pem"),
    ];
    let deadline = Instant::now() + TLS_FIXTURE_STARTUP_TIMEOUT;
    loop {
        let mut all_copied = true;
        for (source, target) in files {
            if copy_tls_file(container, source, &cert_dir.path().join(target))
                .await
                .is_err()
            {
                all_copied = false;
                break;
            }
        }
        if all_copied {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "TLS DinD certificates were not generated"
        );
        sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_authenticated_read(client: &DockerClient) {
    let deadline = Instant::now() + TLS_FIXTURE_STARTUP_TIMEOUT;
    loop {
        if client.list_containers().await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "TLS DinD did not accept valid client credentials"
        );
        sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test]
async fn docker_tls_valid_client_can_read_and_missing_client_certificate_is_rejected() {
    // GIVEN an isolated Docker-in-Docker daemon that requires mutual TLS
    let cert_dir = tempfile::tempdir().expect("create TLS certificate directory");
    let daemon = GenericImage::new("docker", "26.1.4-dind")
        .with_exposed_port(ContainerPort::Tcp(2376))
        .with_privileged(true)
        .with_labels(super::suite_labels())
        .with_env_var("DOCKER_TLS_CERTDIR", "/certs")
        .with_startup_timeout(TLS_FIXTURE_STARTUP_TIMEOUT)
        .start()
        .await
        .expect("start isolated TLS Docker daemon");
    wait_for_tls_material(&daemon, &cert_dir).await;
    let port = daemon
        .get_host_port_ipv4(2376)
        .await
        .expect("get isolated TLS Docker port");
    let endpoint = format!("https://127.0.0.1:{port}");

    // WHEN the configured CA and client certificate authenticate a container-list request
    let valid_client = DockerClient::new(&tls_config(endpoint.clone(), cert_dir.path(), false))
        .expect("construct Bollard mutual-TLS client");
    wait_for_authenticated_read(&valid_client).await;

    // THEN a real Docker API read succeeds, while a missing client certificate is rejected
    assert!(valid_client.list_containers().await.is_ok());
    let missing_client = DockerClient::new(&tls_config(endpoint, cert_dir.path(), true))
        .expect("construct client with missing certificate files");
    assert!(
        missing_client.list_containers().await.is_err(),
        "Docker API must reject a client without its certificate and key"
    );
    daemon
        .stop()
        .await
        .expect("stop isolated TLS Docker daemon");
}
