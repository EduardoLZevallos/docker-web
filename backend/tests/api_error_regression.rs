#![cfg(unix)]

use std::{
    io::{Read, Write},
    os::unix::net::UnixListener,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use actix_web::{App, HttpRequest, HttpResponse, HttpServer, http::StatusCode, test, web};
use docker_web::{
    api,
    config::{Config, DockerHostConfig},
    docker::{DockerClient, DockerError},
};
#[derive(Clone)]
struct FakeDockerApi {
    id: &'static str,
    fail_networks: Arc<AtomicBool>,
    delay_containers_ms: Arc<AtomicU64>,
    stall_stats: Arc<AtomicBool>,
    stats_sampled_at: String,
}

struct FakeDockerServer {
    fail_networks: Arc<AtomicBool>,
    delay_containers_ms: Arc<AtomicU64>,
    stall_stats: Arc<AtomicBool>,
    handle: actix_web::dev::ServerHandle,
}

async fn start_fault_engine(socket_path: &std::path::Path, id: &'static str) -> FakeDockerServer {
    let listener = UnixListener::bind(socket_path).expect("bind fake Docker Engine socket");
    let state = FakeDockerApi {
        id,
        fail_networks: Arc::new(AtomicBool::new(false)),
        delay_containers_ms: Arc::new(AtomicU64::new(0)),
        stall_stats: Arc::new(AtomicBool::new(false)),
        stats_sampled_at: (time::OffsetDateTime::now_utc() + time::Duration::seconds(30))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("format future stats time"),
    };
    let fail_networks = Arc::clone(&state.fail_networks);
    let delay_containers_ms = Arc::clone(&state.delay_containers_ms);
    let stall_stats = Arc::clone(&state.stall_stats);
    let server = HttpServer::new(move || {
        App::new()
            .app_data(web::Data::new(state.clone()))
            .route("/v1.44/containers/json", web::get().to(fake_containers))
            .route("/v1.44/networks", web::get().to(fake_networks))
            .route("/v1.44/containers/{id}/stats", web::get().to(fake_stats))
            .route("/v1.44/volumes", web::get().to(fake_volumes))
            .route("/containers/json", web::get().to(fake_containers))
            .route("/networks", web::get().to(fake_networks))
            .route("/_ping", web::get().to(fake_ping))
    })
    .workers(1)
    .listen_uds(listener)
    .expect("listen on fake Docker Engine socket")
    .run();
    let handle = server.handle();
    tokio::spawn(server);
    FakeDockerServer {
        fail_networks,
        delay_containers_ms,
        stall_stats,
        handle,
    }
}

async fn fake_stats(
    request: HttpRequest,
    state: web::Data<FakeDockerApi>,
    id: web::Path<String>,
) -> HttpResponse {
    if request.query_string() != "stream=false&one-shot=false" {
        return HttpResponse::BadRequest().finish();
    }
    if state.stall_stats.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let now = time::OffsetDateTime::parse(
        &state.stats_sampled_at,
        &time::format_description::well_known::Rfc3339,
    )
    .expect("saved stats timestamp is valid");
    let preread = (now - time::Duration::seconds(1))
        .format(&time::format_description::well_known::Rfc3339)
        .expect("format prior stats time");
    HttpResponse::Ok().json(serde_json::json!({
        "id": id.as_str(),
        "read": state.stats_sampled_at,
        "preread": preread,
        "cpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000, "online_cpus": 2},
        "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 900},
        "memory_stats": {"usage": 400, "limit": 1000, "stats": {"inactive_file": 100}},
        "networks": {"eth0": {"rx_bytes": 20, "tx_bytes": 30}}
    }))
}

async fn fake_volumes() -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({"Volumes": [], "Warnings": []}))
}

async fn fake_containers(state: web::Data<FakeDockerApi>) -> HttpResponse {
    let delay = state.delay_containers_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    HttpResponse::Ok().json(vec![serde_json::json!({
        "Id": format!("{}-container", state.id),
        "Names": [format!("/{}-container", state.id)],
        "Image": "alpine",
        "State": "running",
        "Status": "Up",
        "Created": 1_700_000_000,
        "Ports": []
    })])
}

async fn fake_ping() -> HttpResponse {
    HttpResponse::Ok().body("OK")
}

async fn fake_networks(state: web::Data<FakeDockerApi>) -> HttpResponse {
    if state.fail_networks.load(Ordering::SeqCst) {
        return HttpResponse::InternalServerError()
            .json(serde_json::json!({"message": "fixture failure"}));
    }
    HttpResponse::Ok().json(vec![serde_json::json!({
        "Id": format!("{}-network", state.id),
        "Name": format!("{}-network", state.id),
        "Driver": "bridge",
        "Scope": "local",
        "Internal": false,
        "IPAM": { "Config": [] }
    })])
}

fn multi_engine_config(socket_dir: &std::path::Path) -> Config {
    Config {
        discovery_interval: 30,
        docker_socket_path: socket_dir
            .join("unused.sock")
            .to_string_lossy()
            .into_owned(),
        docker_hosts: ["alpha", "beta"]
            .into_iter()
            .map(|id| DockerHostConfig {
                id: id.into(),
                name: id.to_uppercase(),
                endpoint: format!("unix://{}", socket_dir.join(format!("{id}.sock")).display()),
                lan_address: None,
                lan_subnets: Vec::new(),
                tls: None,
            })
            .collect(),
        docker_timeout_seconds: 1,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        compose_sources: Vec::new(),
        application_reference_sources: Vec::new(),
        proxy_route_sources: Vec::new(),
        proxy_route_visibility: Vec::new(),
        exposure_lan_networks: Vec::new(),
        host_listener_sources: Vec::new(),
        host_listener_hints: Vec::new(),
        host_listener_estimates_enabled: false,
        auth: None,
    }
}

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
        compose_sources: Vec::new(),
        application_reference_sources: Vec::new(),
        proxy_route_sources: Vec::new(),
        proxy_route_visibility: Vec::new(),
        exposure_lan_networks: Vec::new(),
        host_listener_sources: Vec::new(),
        host_listener_hints: Vec::new(),
        host_listener_estimates_enabled: false,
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

struct HealthFixtureServer {
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for HealthFixtureServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[actix_web::test]
async fn topology_inspect_failures_preserve_inventory_and_respect_collection_budget() {
    // GIVEN an isolated Unix Docker fixture with three running containers and failing inspect responses
    let socket_dir = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = socket_dir.path().join("docker.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind temporary socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let ids = ["a".repeat(64), "b".repeat(64), "c".repeat(64)];
    let inspect_requests = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_requests = inspect_requests.clone();
    let server_shutdown = shutdown.clone();
    let server_ids = ids.clone();
    let server_thread = thread::spawn(move || {
        while !server_shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    serve_health_fixture(&mut stream, &server_ids, &server_requests)
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(_) => break,
            }
        }
    });
    let server = HealthFixtureServer {
        shutdown: shutdown.clone(),
        thread: Some(server_thread),
    };
    let config = Config {
        discovery_interval: 30,
        docker_socket_path: socket_path.to_string_lossy().into_owned(),
        docker_hosts: Vec::new(),
        docker_timeout_seconds: 1,
        bind_address: "127.0.0.1:0".into(),
        frontend_theme: "light".into(),
        demo_mode: false,
        compose_sources: Vec::new(),
        application_reference_sources: Vec::new(),
        proxy_route_sources: Vec::new(),
        proxy_route_visibility: Vec::new(),
        exposure_lan_networks: Vec::new(),
        host_listener_sources: Vec::new(),
        host_listener_hints: Vec::new(),
        host_listener_estimates_enabled: false,
        auth: None,
    };
    let client = DockerClient::new(&config).expect("construct Docker client");
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(client))
            .app_data(web::Data::new(config))
            .route("/api/topology", web::get().to(api::get_network_topology)),
    )
    .await;

    // WHEN topology is read repeatedly inside the health collection window
    for _ in 0..2 {
        let response = test::call_service(
            &app,
            test::TestRequest::get().uri("/api/topology").to_request(),
        )
        .await;
        // THEN all inventory remains visible, health is unknown, and inspect internals stay private
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(body["containers"].as_array().map(Vec::len), Some(3));
        assert_eq!(body["health_inventory_degraded"], true);
        for id in &ids {
            let row = body["containers"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == id.as_str()))
                .expect("container remains in topology");
            assert_eq!(row["health"], "unknown");
        }
        assert!(!body.to_string().contains("private-inspect-secret"));
    }
    assert_eq!(inspect_requests.load(Ordering::Relaxed), 2);

    // WHEN the next collection interval begins
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/topology").to_request(),
    )
    .await;

    // THEN the third container is inspected without exceeding the per-interval budget
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["containers"].as_array().map(Vec::len), Some(3));
    assert_eq!(body["health_inventory_degraded"], true);
    for id in &ids[..2] {
        let row = body["containers"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id.as_str()))
            .expect("container remains in topology");
        assert_eq!(row["health"], "unknown");
    }
    let third = body["containers"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == ids[2].as_str()))
        .expect("third container remains in topology");
    assert_eq!(third["health"], "healthy");
    assert!(!body.to_string().contains("private-inspect-secret"));
    assert_eq!(inspect_requests.load(Ordering::Relaxed), 3);
    drop(server);
}

fn serve_health_fixture(stream: &mut UnixStream, ids: &[String], inspect_requests: &AtomicUsize) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(length) => request.extend_from_slice(&buffer[..length]),
        }
        if request.len() > 16_384 {
            return;
        }
    }
    let path = String::from_utf8_lossy(&request)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let (status, body) = if path.contains("/containers/json") {
        ("200 OK", serde_json::json!(ids.iter().enumerate().map(|(index, id)| serde_json::json!({
            "Id": id, "Names": [format!("/synthetic-{index}")], "Image": "alpine:3.20",
            "Created": 1_700_000_000, "State": "running", "Status": "Up",
            "HostConfig": {"NetworkMode": "bridge"}, "NetworkSettings": {"Networks": {}}, "Mounts": [], "Ports": []
        })).collect::<Vec<_>>()).to_string())
    } else if path.contains("/networks") {
        ("200 OK", "[]".into())
    } else if path.contains("/volumes") {
        ("200 OK", r#"{"Volumes":[],"Warnings":[]}"#.into())
    } else if ids
        .iter()
        .any(|id| path.contains(&format!("/containers/{id}/json")))
    {
        inspect_requests.fetch_add(1, Ordering::Relaxed);
        if path.contains(&format!("/containers/{}/json", ids[2])) {
            (
                "200 OK",
                r#"{"Config":{"Healthcheck":{"Test":["CMD-SHELL","true"]}},"State":{"Status":"running","Health":{"Status":"healthy"}}}"#.into(),
            )
        } else {
            (
                "500 Internal Server Error",
                r#"{"message":"private-inspect-secret"}"#.into(),
            )
        }
    } else {
        ("404 Not Found", "{}".into())
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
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
        compose_sources: Vec::new(),
        application_reference_sources: Vec::new(),
        proxy_route_sources: Vec::new(),
        proxy_route_visibility: Vec::new(),
        exposure_lan_networks: Vec::new(),
        host_listener_sources: Vec::new(),
        host_listener_hints: Vec::new(),
        host_listener_estimates_enabled: false,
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

#[actix_web::test]
async fn topology_keeps_only_complete_engine_refresh_and_recovers_after_partial_failure() {
    // GIVEN two isolated Unix-socket Docker API fixtures that initially return complete data
    let socket_dir = tempfile::tempdir().expect("create fake Docker socket directory");
    let alpha_server = start_fault_engine(&socket_dir.path().join("alpha.sock"), "alpha").await;
    let beta_server = start_fault_engine(&socket_dir.path().join("beta.sock"), "beta").await;
    let client = DockerClient::new(&multi_engine_config(socket_dir.path()))
        .expect("construct multi-engine client");
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(client))
            .app_data(web::Data::new(multi_engine_config(socket_dir.path())))
            .route("/api/topology", web::get().to(api::get_network_topology))
            .route("/api/containers", web::get().to(api::get_containers)),
    )
    .await;

    let initial_response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/topology").to_request(),
    )
    .await;
    assert_eq!(initial_response.status(), StatusCode::OK);
    let initial: serde_json::Value = test::read_body_json(initial_response).await;
    assert_eq!(initial["containers"].as_array().unwrap().len(), 2);
    assert_eq!(initial["networks"].as_array().unwrap().len(), 2);
    let beta_initial_refresh = initial["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|host| host["id"] == "beta")
        .expect("beta status")
        .get("last_successful_refresh")
        .and_then(serde_json::Value::as_str)
        .expect("beta completed refresh timestamp")
        .to_owned();

    // WHEN beta returns containers but fails its network list in one topology request
    beta_server.fail_networks.store(true, Ordering::SeqCst);
    let partial_response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/topology").to_request(),
    )
    .await;

    // THEN alpha remains visible while beta publishes no partial data and retains its last complete timestamp
    assert_eq!(partial_response.status(), StatusCode::OK);
    let partial: serde_json::Value = test::read_body_json(partial_response).await;
    assert_eq!(partial["containers"].as_array().unwrap().len(), 1);
    assert_eq!(partial["containers"][0]["host_id"], "alpha");
    assert_eq!(partial["networks"].as_array().unwrap().len(), 1);
    assert_eq!(partial["networks"][0]["host_id"], "alpha");
    let hosts = partial["hosts"].as_array().unwrap();
    assert_eq!(
        hosts.iter().find(|host| host["id"] == "alpha").unwrap()["online"],
        true
    );
    let beta = hosts.iter().find(|host| host["id"] == "beta").unwrap();
    assert_eq!(beta["online"], false);
    assert_eq!(beta["last_successful_refresh"], beta_initial_refresh);

    // WHEN the containers endpoint independently succeeds for beta's partial response
    let containers_response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/containers").to_request(),
    )
    .await;
    assert_eq!(containers_response.status(), StatusCode::OK);
    let listed_containers: serde_json::Value = test::read_body_json(containers_response).await;
    assert_eq!(listed_containers.as_array().unwrap().len(), 2);
    assert!(
        listed_containers
            .as_array()
            .unwrap()
            .iter()
            .any(|container| container["host_id"] == "beta")
    );

    // THEN that separate aggregation does not alter topology completeness or beta's timestamp
    let still_partial_response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/topology").to_request(),
    )
    .await;
    assert_eq!(still_partial_response.status(), StatusCode::OK);
    let still_partial: serde_json::Value = test::read_body_json(still_partial_response).await;
    assert_eq!(still_partial["containers"].as_array().unwrap().len(), 1);
    assert_eq!(still_partial["networks"].as_array().unwrap().len(), 1);
    let beta_still_partial = still_partial["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|host| host["id"] == "beta")
        .unwrap();
    assert_eq!(beta_still_partial["online"], false);
    assert_eq!(
        beta_still_partial["last_successful_refresh"],
        beta_initial_refresh
    );

    // WHEN beta's network endpoint recovers
    beta_server.fail_networks.store(false, Ordering::SeqCst);
    let recovered_response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/topology").to_request(),
    )
    .await;

    // THEN both engines return complete data and online status
    assert_eq!(recovered_response.status(), StatusCode::OK);
    let recovered: serde_json::Value = test::read_body_json(recovered_response).await;
    assert_eq!(recovered["containers"].as_array().unwrap().len(), 2);
    assert_eq!(recovered["networks"].as_array().unwrap().len(), 2);
    assert!(
        recovered["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|host| host["online"] == true)
    );
    assert!(!alpha_server.fail_networks.load(Ordering::SeqCst));
    alpha_server.handle.stop(true).await;
    beta_server.handle.stop(true).await;
}

#[actix_web::test]
async fn configured_data_timeout_preserves_legacy_reads_and_bounds_named_host_refreshes() {
    // GIVEN two isolated Docker API fixtures and a configured timeout longer than the named-host cap
    let socket_dir = tempfile::tempdir().expect("create fake Docker socket directory");
    let alpha_server = start_fault_engine(&socket_dir.path().join("alpha.sock"), "alpha").await;
    let beta_server = start_fault_engine(&socket_dir.path().join("beta.sock"), "beta").await;
    let mut named_config = multi_engine_config(socket_dir.path());
    named_config.docker_timeout_seconds = 7;
    let named_client = DockerClient::new(&named_config).expect("construct named-engine client");
    beta_server
        .delay_containers_ms
        .store(5_200, Ordering::SeqCst);

    // WHEN a named engine takes longer than five seconds but remains within the configured timeout
    let started = Instant::now();
    let (containers, networks, hosts) = named_client
        .refresh_topology()
        .await
        .expect("healthy engine retains a complete topology");

    // THEN named-host fan-out stays bounded at five seconds and drops the timed-out host's partial data
    assert!(started.elapsed() >= Duration::from_millis(4_800));
    assert!(started.elapsed() < Duration::from_secs(6));
    assert!(
        containers
            .iter()
            .all(|container| container.host_id.as_deref() == Some("alpha"))
    );
    assert!(
        networks
            .iter()
            .all(|network| network.host_id.as_deref() == Some("alpha"))
    );
    assert!(!hosts.iter().find(|host| host.id == "beta").unwrap().online);

    // GIVEN the same Docker daemon configured as a legacy single host with a seven-second timeout
    let mut legacy_config = named_config;
    legacy_config.docker_hosts.clear();
    legacy_config.docker_socket_path = socket_dir
        .path()
        .join("beta.sock")
        .to_string_lossy()
        .into_owned();
    let legacy_client = DockerClient::new(&legacy_config).expect("construct legacy client");
    beta_server
        .delay_containers_ms
        .store(5_200, Ordering::SeqCst);

    // WHEN the legacy data read takes more than five seconds but less than its configured budget
    let started = Instant::now();
    let containers = legacy_client
        .list_containers()
        .await
        .expect("legacy read honors the configured Bollard timeout");

    // THEN the legacy request completes, and health still reports the quickly reachable daemon healthy
    assert_eq!(containers.len(), 1);
    assert!(started.elapsed() >= Duration::from_millis(5_000));
    assert!(started.elapsed() < Duration::from_secs(7));
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(legacy_client))
            .app_data(web::Data::new(legacy_config))
            .route("/health", web::get().to(api::health)),
    )
    .await;
    let started = Instant::now();
    let response =
        test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["status"], "healthy");
    assert!(started.elapsed() < Duration::from_secs(2));

    alpha_server.handle.stop(true).await;
    beta_server.handle.stop(true).await;
}

#[actix_web::test]
async fn selected_engine_metrics_preserve_raw_id_clock_skew_and_stale_expiry() {
    // GIVEN two isolated configured engines and a raw full container ID on alpha
    let socket_dir = tempfile::tempdir().expect("create isolated engine sockets");
    let alpha_server = start_fault_engine(&socket_dir.path().join("alpha.sock"), "alpha").await;
    let beta_server = start_fault_engine(&socket_dir.path().join("beta.sock"), "beta").await;
    let config = multi_engine_config(socket_dir.path());
    let client = DockerClient::new(&config).expect("construct selected-engine client");
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(config))
            .app_data(web::Data::new(client))
            .service(web::scope("/api").configure(api::configure_routes)),
    )
    .await;
    let id = "a".repeat(64);
    let path = format!("/api/engines/alpha/containers/{id}/metrics");
    let request = || test::TestRequest::get().uri(&path).to_request();

    // WHEN alpha returns a future-dated sample through the exact stats query
    let initial_response = test::call_service(&app, request()).await;
    assert_eq!(initial_response.status(), StatusCode::OK);
    let initial: serde_json::Value = test::read_body_json(initial_response).await;
    let sample_received = Instant::now();

    // THEN the response stays scoped to alpha and the fresh sample is not rejected by clock skew
    assert_eq!(initial["engine_id"], "alpha");
    assert_eq!(initial["container_id"], id);
    assert_eq!(initial["status"], "available");
    assert_eq!(initial["age_ms"], 0);
    assert_eq!(initial["memory_used_bytes"], 300);

    // WHEN alpha repeats the same sample timestamp and then stalls its stats response
    tokio::time::sleep(Duration::from_millis(225)).await;
    let repeated: serde_json::Value = test::call_and_read_body_json(&app, request()).await;
    assert_eq!(repeated["status"], "stale");
    assert!(
        repeated["age_ms"].as_u64().unwrap_or_default()
            <= sample_received.elapsed().as_millis() as u64 + 100
    );
    alpha_server.stall_stats.store(true, Ordering::SeqCst);
    let (metrics_response, topology_response) = tokio::join!(
        test::call_service(&app, request()),
        test::call_service(
            &app,
            test::TestRequest::get().uri("/api/topology").to_request(),
        ),
    );

    // THEN the stale age advances once while topology continues to serve both engines
    assert_eq!(metrics_response.status(), StatusCode::OK);
    let metrics: serde_json::Value = test::read_body_json(metrics_response).await;
    assert_eq!(topology_response.status(), StatusCode::OK);
    let topology: serde_json::Value = test::read_body_json(topology_response).await;
    assert_eq!(topology["containers"].as_array().map(Vec::len), Some(2));
    assert_eq!(metrics["status"], "stale");
    assert!(metrics["age_ms"].as_u64() > repeated["age_ms"].as_u64());
    assert!(
        metrics["age_ms"].as_u64().unwrap_or_default()
            <= sample_received.elapsed().as_millis() as u64 + 100
    );

    alpha_server.handle.stop(true).await;
    beta_server.handle.stop(true).await;
}
