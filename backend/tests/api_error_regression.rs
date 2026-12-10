#![cfg(unix)]

use std::os::unix::net::UnixListener;

use actix_web::{App, http::StatusCode, test, web};
use docker_web::{api, config::Config, docker::DockerClient};

#[actix_web::test]
async fn list_networks_broken_socket_returns_generic_service_unavailable() {
    // GIVEN a Docker client created while a temporary Unix socket exists
    let socket_dir = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = socket_dir.path().join("docker.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind temporary socket");
    let config = Config {
        discovery_interval: 30,
        docker_socket_path: socket_path.to_string_lossy().into_owned(),
        docker_timeout_seconds: 1,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        compose_sources: Vec::new(),
        auth: None,
    };
    let client = DockerClient::new(&config).expect("construct Docker client");
    drop(listener);

    // WHEN the networks endpoint is requested after the socket has closed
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

    // THEN the response hides socket details and remains explicitly uncached
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["error"], "Docker connection failed");
    assert_eq!(body["message"], "Docker connection failed");
    assert!(
        body["timestamp"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
}
