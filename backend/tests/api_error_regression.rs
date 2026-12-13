#![cfg(unix)]

use std::os::unix::net::UnixListener;

use actix_web::{App, http::StatusCode, test, web};
use docker_web::{
    api,
    config::Config,
    docker::{DockerClient, DockerError},
};

fn broken_socket_client() -> (tempfile::TempDir, DockerClient) {
    let socket_dir = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = socket_dir.path().join("docker.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind temporary socket");
    let config = Config {
        discovery_interval: 30,
        docker_socket_path: socket_path.to_string_lossy().into_owned(),
        docker_hosts: Vec::new(),
        docker_timeout_seconds: 1,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        auth: None,
    };
    let client = DockerClient::new(&config).expect("construct Docker client");
    drop(listener);
    (socket_dir, client)
}

#[actix_web::test]
async fn list_networks_broken_socket_returns_generic_service_unavailable() {
    // GIVEN a Docker client whose socket has closed
    let (_socket_dir, client) = broken_socket_client();

    // WHEN the networks endpoint is requested
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(client))
            .route("/api/networks", web::get().to(api::get_networks)),
    )
    .await;
    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/networks").to_request(),
    )
    .await;

    // THEN the response hides socket details, remains uncached, and has a valid timestamp
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["error"], "Docker connection failed");
    assert_eq!(body["message"], "Docker connection failed");
    let timestamp = body["timestamp"]
        .as_str()
        .expect("response timestamp is a string");
    time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
        .expect("response timestamp is RFC3339");
}

#[actix_web::test]
async fn configure_routes_registers_runtime_config_endpoint() {
    // GIVEN an app using the production route registration
    let config = Config {
        discovery_interval: 30,
        docker_socket_path: "/var/run/docker.sock".into(),
        docker_hosts: Vec::new(),
        docker_timeout_seconds: 1,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        auth: None,
    };
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(config))
            .service(web::scope("/api").configure(api::configure_routes)),
    )
    .await;

    // WHEN the runtime config endpoint is requested
    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/config").to_request(),
    )
    .await;

    // THEN the registered route returns the runtime configuration
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["theme"], "light");
    assert_eq!(body["discovery_interval"], 30);
}

#[actix_web::test]
async fn ping_broken_socket_returns_connection_error() {
    // GIVEN a Docker client whose socket has closed
    let (_socket_dir, client) = broken_socket_client();

    // WHEN the client pings the daemon
    let result = client.ping().await;

    // THEN the connection failure is reported
    assert!(matches!(result, Err(DockerError::ConnectionError(_))));
}

#[actix_web::test]
async fn list_containers_broken_socket_returns_connection_error() {
    // GIVEN a Docker client whose socket has closed
    let (_socket_dir, client) = broken_socket_client();

    // WHEN the client lists containers
    let result = client.list_containers().await;

    // THEN the connection failure is reported
    assert!(matches!(result, Err(DockerError::ConnectionError(_))));
}
