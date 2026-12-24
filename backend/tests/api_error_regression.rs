#![cfg(unix)]

use std::os::unix::net::UnixListener;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use actix_web::{App, http::StatusCode, test, web};
use docker_web::{api, config::Config, docker::DockerClient};

struct FixtureServer {
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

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

#[actix_web::test]
async fn topology_inspect_failures_preserve_inventory_and_respect_first_collection_budget() {
    // GIVEN a temporary Unix socket serving three containers and failing every inspect with a private error
    let socket_dir = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = socket_dir.path().join("docker.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind temporary socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let fixture_ids = [
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    ];
    let inspect_requests = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_requests = inspect_requests.clone();
    let server_shutdown = shutdown.clone();
    let ids = fixture_ids.map(str::to_owned);
    let server_thread = thread::spawn(move || {
        while !server_shutdown.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => serve_fixture_request(&mut stream, &ids, &server_requests),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let server = FixtureServer {
        shutdown: shutdown.clone(),
        thread: Some(server_thread),
    };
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
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(client))
            .app_data(web::Data::new(config))
            .route("/api/topology", web::get().to(api::get_network_topology))
            .route("/api/containers", web::get().to(api::get_containers)),
    )
    .await;

    // WHEN the topology is read twice before the refresh window expires
    for _ in 0..2 {
        let response = test::call_service(
            &app,
            test::TestRequest::get().uri("/api/topology").to_request(),
        )
        .await;

        // THEN inspect failures stay unknown and cannot remove or leak data from inventory
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(body["containers"].as_array().map(Vec::len), Some(3));
        assert_eq!(body["health_inventory_degraded"], true);
        for id in fixture_ids {
            let row = body["containers"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == id))
                .expect("synthetic container remains in topology");
            assert_eq!(row["health"], "unknown");
        }
        assert!(!body.to_string().contains("private-inspect-secret"));
    }
    assert_eq!(inspect_requests.load(Ordering::Relaxed), 2);

    // A direct inventory read in the same refresh window also keeps every container and does not start another batch.
    let response = test::call_service(
        &app,
        test::TestRequest::get().uri("/api/containers").to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body.as_array().map(Vec::len), Some(3));
    assert_eq!(inspect_requests.load(Ordering::Relaxed), 2);

    drop(server);
}

#[actix_web::test]
async fn container_metrics_ahead_engine_clock_preserves_cached_sample_on_timeout() {
    // GIVEN a Unix fixture whose clock is ahead and which holds its next stats response
    let socket_dir = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = socket_dir.path().join("docker.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind temporary socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let id = "a".repeat(64);
    let expected = format!("GET /v1.44/containers/{id}/stats?stream=false&one-shot=false HTTP/1.1");
    let sample_path = format!("/api/engines/default/containers/{id}/metrics");
    let (stalled, wait_for_stats) = tokio::sync::oneshot::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_shutdown = shutdown.clone();
    let fixture_ids = [id.clone()];
    let server = FixtureServer {
        shutdown,
        thread: Some(thread::spawn(move || {
            let mut served_samples = 0;
            let mut sample_body: Option<String> = None;
            let mut stalled = Some(stalled);
            let mut _stalled_stream = None;
            let inspect_requests = AtomicUsize::new(0);
            while !server_shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let Some(path) = fixture_request_line(&mut stream) else {
                            continue;
                        };
                        if path != expected {
                            serve_fixture_path(&mut stream, &path, &fixture_ids, &inspect_requests);
                        } else if served_samples >= 2 {
                            _stalled_stream = Some(stream);
                            if let Some(notify) = stalled.take() {
                                let _ = notify.send(());
                            }
                        } else if let Some(body) = sample_body.as_ref() {
                            write_fixture_response(&mut stream, "200 OK", body);
                            served_samples += 1;
                        } else {
                            let now = time::OffsetDateTime::now_utc();
                            let format = time::format_description::well_known::Rfc3339;
                            let sample = serde_json::json!({
                                "id": fixture_ids[0],
                                "read": (now + time::Duration::seconds(30)).format(&format).expect("format sample time"),
                                "preread": now.format(&format).expect("format previous sample time"),
                                "cpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000, "online_cpus": 2},
                                "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 900},
                                "memory_stats": {"usage": 400, "limit": 1000, "stats": {"inactive_file": 100}},
                                "networks": {"eth0": {"rx_bytes": 20, "tx_bytes": 30}},
                            });
                            let body = sample.to_string();
                            write_fixture_response(&mut stream, "200 OK", &body);
                            sample_body = Some(body);
                            served_samples += 1;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        })),
    };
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
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(config))
            .app_data(web::Data::new(client))
            .service(web::scope("/api").configure(api::configure_routes)),
    )
    .await;
    let request = || test::TestRequest::get().uri(&sample_path).to_request();
    let initial: serde_json::Value = test::call_and_read_body_json(&app, request()).await;
    assert_eq!(initial["status"], "available");
    assert_eq!(
        initial["age_ms"], 0,
        "future daemon timestamps do not reject a fresh sample"
    );
    assert_eq!(initial["cpu_percent"].as_f64(), Some(0.0));
    assert_eq!(initial["memory_used_bytes"], 300);
    let sample_received = std::time::Instant::now();

    // WHEN Docker repeats the same future-dated sample
    tokio::time::sleep(Duration::from_millis(225)).await;
    let repeated: serde_json::Value = test::call_and_read_body_json(&app, request()).await;

    // THEN the receipt age continues and the repeated sample is marked stale
    assert_eq!(repeated["status"], "stale");
    assert!(repeated["age_ms"].as_u64().unwrap_or_default() > 0);
    assert!(
        repeated["age_ms"].as_u64().unwrap_or_default()
            <= sample_received.elapsed().as_millis() as u64 + 100
    );

    // WHEN topology is requested with the next stats request already stalled
    let (metrics, topology) = tokio::join!(
        test::call_and_read_body_json::<_, _, serde_json::Value>(&app, request()),
        async {
            tokio::time::timeout(Duration::from_secs(1), wait_for_stats)
                .await
                .expect("stats method, path and query must match exactly")
                .expect("stats fixture reached");
            tokio::time::timeout(
                Duration::from_secs(1),
                test::call_service(
                    &app,
                    test::TestRequest::get().uri("/api/topology").to_request(),
                ),
            )
            .await
            .expect("topology responds before the metrics deadline")
        },
    );

    // THEN topology retains the fixture and metrics return the same sample marked stale
    assert_eq!(topology.status(), StatusCode::OK);
    let topology: serde_json::Value = test::read_body_json(topology).await;
    assert_eq!(topology["containers"][0]["id"], id);
    assert_eq!(metrics["status"], "stale");
    assert_eq!(metrics["sampled_at"], initial["sampled_at"]);
    assert_eq!(metrics["memory_used_bytes"], initial["memory_used_bytes"]);
    assert!(metrics["age_ms"].as_u64() > repeated["age_ms"].as_u64());
    assert!(
        metrics["age_ms"].as_u64().unwrap_or_default()
            <= sample_received.elapsed().as_millis() as u64 + 100
    );
    drop(server);
}

fn fixture_request_line(stream: &mut UnixStream) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return None,
            Ok(length) => request.extend_from_slice(&buffer[..length]),
        }
        if request.len() > 16_384 {
            return None;
        }
    }
    String::from_utf8_lossy(&request)
        .lines()
        .next()
        .map(str::to_owned)
}

fn serve_fixture_request(stream: &mut UnixStream, ids: &[String], inspect_requests: &AtomicUsize) {
    if let Some(path) = fixture_request_line(stream) {
        serve_fixture_path(stream, &path, ids, inspect_requests);
    }
}

fn serve_fixture_path(
    stream: &mut UnixStream,
    path: &str,
    ids: &[String],
    inspect_requests: &AtomicUsize,
) {
    let (status, body) = if path.contains("/containers/json") {
        let containers: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                serde_json::json!({
                    "Id": id,
                    "Names": [format!("/synthetic-{index}")],
                    "Image": "alpine:3.20",
                    "Created": 1_700_000_000,
                    "State": "running",
                    "Status": "Up",
                    "HostConfig": {"NetworkMode": "bridge"},
                    "NetworkSettings": {"Networks": {}},
                    "Mounts": [],
                    "Ports": []
                })
            })
            .collect();
        ("200 OK", serde_json::json!(containers).to_string())
    } else if path.contains("/networks") {
        ("200 OK", "[]".to_string())
    } else if path.contains("/volumes") {
        ("200 OK", r#"{"Volumes":[],"Warnings":[]}"#.to_string())
    } else if ids
        .iter()
        .any(|id| path.contains(&format!("/containers/{id}/json")))
    {
        inspect_requests.fetch_add(1, Ordering::Relaxed);
        (
            "500 Internal Server Error",
            r#"{"message":"private-inspect-secret"}"#.to_string(),
        )
    } else {
        ("404 Not Found", "{}".to_string())
    };
    write_fixture_response(stream, status, &body);
}

fn write_fixture_response(stream: &mut UnixStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}
