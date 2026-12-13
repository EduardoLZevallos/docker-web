use std::collections::{HashMap, HashSet};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use actix_web::http::StatusCode;
use actix_web::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use actix_web::web::Bytes;
use actix_web::{HttpRequest, HttpResponse, Result as ActixResult, web};
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use time::OffsetDateTime;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::docker::{ContainerInfo, DockerClient, DockerError, NetworkInfo};
use crate::logs::{
    LogEntry, LogStreamEvent, LogStreamState, LogsHistoryResponse, is_valid_container_id,
};

/// Default number of log lines returned by both log endpoints.
const DEFAULT_TAIL: u32 = 200;
/// Largest accepted `tail` query value.
const MAX_TAIL: u32 = 1000;
/// Interval between NDJSON heartbeat events.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Maximum lifetime of a follow stream.
const STREAM_DURATION_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Buffer of encoded NDJSON events between the producer task and Actix.
const EVENT_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Serialize)]
struct Edge {
    source: String,
    target: String,
    kind: &'static str,
}

fn timestamp_now() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Builds container-to-network edges from Docker list data.
///
/// The attachment's full Docker network ID is preferred. A network name is
/// used only when the attachment has no ID, and only when that name maps to a
/// single listed network. An attachment with a stale or unknown ID never falls
/// back to name matching, so it cannot produce a dangling or incorrect edge.
fn topology_edges(containers: &[ContainerInfo], networks: &[NetworkInfo]) -> Vec<Edge> {
    let network_ids: HashSet<&str> = networks.iter().map(|network| network.id.as_str()).collect();
    let mut unique_name_ids: HashMap<&str, Option<&str>> = HashMap::new();
    for network in networks {
        unique_name_ids
            .entry(network.name.as_str())
            .and_modify(|id| *id = None)
            .or_insert(Some(network.id.as_str()));
    }

    let mut edges = Vec::new();
    let mut seen = HashSet::new();
    for container in containers
        .iter()
        .filter(|container| container.is_edge_eligible())
    {
        if container
            .network_mode
            .as_deref()
            .is_some_and(|mode| mode.starts_with("container:"))
        {
            continue;
        }
        for (name, attachment) in &container.networks {
            let attachment_id = attachment
                .network_id
                .as_deref()
                .filter(|network_id| !network_id.trim().is_empty());
            let target = if let Some(network_id) = attachment_id {
                network_ids.contains(network_id).then_some(network_id)
            } else {
                unique_name_ids
                    .get(name.as_str())
                    .and_then(|network_id| *network_id)
            };
            let Some(target) = target else {
                continue;
            };
            let edge = (container.id.clone(), target.to_owned());
            if seen.insert(edge.clone()) {
                edges.push(Edge {
                    source: edge.0,
                    target: edge.1,
                    kind: "membership",
                });
            }
        }
    }
    let containers_by_id: HashSet<&str> = containers.iter().map(|c| c.id.as_str()).collect();
    for child in containers.iter().filter(|c| c.is_edge_eligible()) {
        let Some(parent_id) = child
            .network_mode
            .as_deref()
            .and_then(|mode| mode.strip_prefix("container:"))
        else {
            continue;
        };
        if parent_id.is_empty() || parent_id == child.id || !containers_by_id.contains(parent_id) {
            continue;
        }
        edges.push(Edge {
            source: child.id.clone(),
            target: parent_id.to_owned(),
            kind: "namespace_share",
        });
    }
    edges
}

fn json_error_response(status: StatusCode, error: &str, code: &str, message: &str) -> HttpResponse {
    HttpResponse::build(status)
        .insert_header((CACHE_CONTROL, "no-store"))
        .json(serde_json::json!({
            "error": error,
            "code": code,
            "message": message,
            "timestamp": timestamp_now()
        }))
}

fn docker_error_response() -> HttpResponse {
    let message = "Docker connection failed";
    json_error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        message,
        "docker_unavailable",
        message,
    )
}

fn invalid_request_response(message: impl AsRef<str>) -> HttpResponse {
    json_error_response(
        StatusCode::BAD_REQUEST,
        "Invalid request",
        "invalid_request",
        message.as_ref(),
    )
}

fn logs_error_response(error: &DockerError) -> HttpResponse {
    match error {
        DockerError::ContainerNotFound => json_error_response(
            StatusCode::NOT_FOUND,
            "Container not found",
            "container_not_found",
            "The requested container was not found",
        ),
        DockerError::RateLimited => json_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Docker rate limited",
            "docker_rate_limited",
            "Docker is rate limiting log requests; try again later",
        ),
        DockerError::LogsUnsupported => json_error_response(
            StatusCode::NOT_IMPLEMENTED,
            "Logs unsupported",
            "logs_unsupported",
            "This container's logging driver does not support reading logs",
        ),
        DockerError::ConnectionError(_) => docker_error_response(),
    }
}

fn too_many_streams_response() -> HttpResponse {
    HttpResponse::build(StatusCode::TOO_MANY_REQUESTS)
        .insert_header((CACHE_CONTROL, "no-store"))
        .insert_header(("Retry-After", "1"))
        .json(serde_json::json!({
            "error": "Too many log streams",
            "code": "too_many_streams",
            "message": "Too many concurrent log streams; try again later",
            "timestamp": timestamp_now()
        }))
}

/// Query parameters accepted by the log endpoints.
#[derive(Debug, serde::Deserialize)]
struct LogsQuery {
    tail: Option<String>,
}

/// Decode the log query string without leaking the extractor's error type.
fn parse_logs_query(request: &HttpRequest) -> Option<LogsQuery> {
    web::Query::<LogsQuery>::from_query(request.query_string())
        .ok()
        .map(|query| query.into_inner())
}

/// Parse and range-check a `tail` query value.
fn parse_tail(value: Option<&str>, minimum: u32) -> Result<u32, String> {
    let tail = match value {
        Some(value) => value
            .parse::<u32>()
            .map_err(|_| format!("tail must be an integer between {minimum} and {MAX_TAIL}"))?,
        None => DEFAULT_TAIL,
    };
    if !(minimum..=MAX_TAIL).contains(&tail) {
        return Err(format!(
            "tail must be an integer between {minimum} and {MAX_TAIL}"
        ));
    }
    Ok(tail)
}

/// Encode one NDJSON event, appending the required newline frame.
async fn send_stream_event(sender: &mpsc::Sender<Bytes>, event: LogStreamEvent) {
    match serde_json::to_string(&event) {
        Ok(mut line) => {
            line.push('\n');
            let _ = sender.send(Bytes::from(line)).await;
        }
        Err(error) => log::error!("Failed to serialize log stream event: {error}"),
    }
}

/// Choose the generic follow-stream error payload for a Docker failure.
fn stream_error_payload(error: &DockerError) -> (&'static str, String) {
    match error {
        DockerError::ConnectionError(_) => {
            ("docker_unavailable", "Docker connection failed".to_owned())
        }
        _ => (
            "stream_failed",
            "The container log stream failed".to_owned(),
        ),
    }
}

/// Response body that holds a stream permit until the body is dropped.
struct PermitStream {
    inner: futures_util::stream::BoxStream<'static, Result<Bytes, io::Error>>,
    _permit: OwnedSemaphorePermit,
}

impl Stream for PermitStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

/// Build an NDJSON body that owns its concurrency permit and shutdown token.
fn ndjson_stream(
    mut logs: impl Stream<Item = Result<LogEntry, DockerError>> + Send + Unpin + 'static,
    permit: OwnedSemaphorePermit,
    shutdown: CancellationToken,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static {
    let (sender, receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let deadline = sleep(STREAM_DURATION_LIMIT);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = sender.closed() => break,
                _ = shutdown.cancelled() => {
                    send_stream_event(
                        &sender,
                        LogStreamEvent::End { reason: "server_shutdown" },
                    )
                    .await;
                    break;
                }
                _ = &mut deadline => {
                    send_stream_event(
                        &sender,
                        LogStreamEvent::End { reason: "duration_limit" },
                    )
                    .await;
                    break;
                }
                _ = heartbeat.tick() => {
                    send_stream_event(
                        &sender,
                        LogStreamEvent::Heartbeat { at: timestamp_now() },
                    )
                    .await;
                }
                item = logs.next() => match item {
                    Some(Ok(entry)) => {
                        send_stream_event(&sender, LogStreamEvent::Line(entry)).await;
                    }
                    Some(Err(error)) => {
                        log::warn!("Container log stream failed: {error}");
                        let (code, message) = stream_error_payload(&error);
                        send_stream_event(
                            &sender,
                            LogStreamEvent::Error { code, message },
                        )
                        .await;
                        break;
                    }
                    None => {
                        send_stream_event(
                            &sender,
                            LogStreamEvent::End { reason: "stream_closed" },
                        )
                        .await;
                        break;
                    }
                },
            }
        }
    });

    let inner = Box::pin(futures_util::stream::unfold(
        receiver,
        |mut receiver| async move { receiver.recv().await.map(|chunk| (Ok(chunk), receiver)) },
    ));
    PermitStream {
        inner,
        _permit: permit,
    }
}

/// Health check endpoint.
///
/// Returns service status and Docker reachability. Docker connectivity is
/// tested with a 5-second timeout to avoid blocking.
pub async fn health(docker_client: web::Data<DockerClient>) -> ActixResult<HttpResponse> {
    let docker_reachable = tokio::time::timeout(Duration::from_secs(5), docker_client.ping())
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false);

    let health_resp = serde_json::json!({
        "status": if docker_reachable { "healthy" } else { "degraded" },
        "docker": docker_reachable,
        "service": "docker-web-api",
        "timestamp": timestamp_now(),
        "version": env!("CARGO_PKG_VERSION")
    });

    Ok(HttpResponse::Ok().json(health_resp))
}

/// List all Docker containers, including inactive ones.
///
/// Inactive containers remain visible with their metadata but are not
/// eligible to contribute topology edges.
pub async fn get_containers(docker_client: web::Data<DockerClient>) -> ActixResult<HttpResponse> {
    match docker_client.list_containers().await {
        Ok(containers) => {
            log::info!("Successfully retrieved {} containers", containers.len());
            Ok(HttpResponse::Ok()
                .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
                .json(containers))
        }
        Err(err) => {
            log::error!("Container operation error: {}", err);
            Ok(docker_error_response())
        }
    }
}

/// List all Docker networks.
pub async fn get_networks(docker_client: web::Data<DockerClient>) -> ActixResult<HttpResponse> {
    match docker_client.list_networks().await {
        Ok(networks) => {
            log::info!("Successfully retrieved {} networks", networks.len());
            Ok(HttpResponse::Ok()
                .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
                .json(networks))
        }
        Err(err) => {
            log::error!("Network operation error: {}", err);
            Ok(docker_error_response())
        }
    }
}

/// Combined container and network topology with edges.
///
/// Fetches all containers and networks concurrently, then builds edges by
/// matching active containers' network memberships to network IDs. Inactive
/// containers remain as nodes without edges.
pub async fn get_network_topology(
    docker_client: web::Data<DockerClient>,
) -> ActixResult<HttpResponse> {
    let (containers_result, networks_result) = tokio::join!(
        docker_client.list_containers(),
        docker_client.list_networks()
    );

    match (containers_result, networks_result) {
        (Ok(containers), Ok(networks)) => {
            log::info!(
                "Successfully retrieved {} containers and {} networks",
                containers.len(),
                networks.len()
            );

            let edges = topology_edges(&containers, &networks);

            let topology = serde_json::json!({
                "containers": containers,
                "networks": networks,
                "edges": edges,
                "timestamp": timestamp_now()
            });

            Ok(HttpResponse::Ok()
                .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
                .json(topology))
        }
        (Err(container_err), _) => {
            log::error!("Failed to retrieve containers: {}", container_err);
            Ok(docker_error_response())
        }
        (_, Err(network_err)) => {
            log::error!("Failed to retrieve networks: {}", network_err);
            Ok(docker_error_response())
        }
    }
}

/// Return a finite snapshot of a container's recent log output.
///
/// The `tail` query parameter defaults to 200 and accepts values from 1 to
/// 1000. The response is never cached because logs change continuously.
pub async fn get_container_logs(
    docker_client: web::Data<DockerClient>,
    path: web::Path<String>,
    request: HttpRequest,
) -> ActixResult<HttpResponse> {
    let container_id = path.into_inner();
    if !is_valid_container_id(&container_id) {
        return Ok(invalid_request_response(
            "container id must be a 64-character lowercase hex string",
        ));
    }
    let Some(query) = parse_logs_query(&request) else {
        return Ok(invalid_request_response("invalid query parameters"));
    };
    let tail = match parse_tail(query.tail.as_deref(), 1) {
        Ok(tail) => tail,
        Err(message) => return Ok(invalid_request_response(message)),
    };

    let mut entries = Vec::new();
    let mut logs = docker_client.container_logs(&container_id, false, &tail.to_string());
    while let Some(item) = logs.next().await {
        match item {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                log::warn!("Failed to read logs for container {container_id}: {error}");
                return Ok(logs_error_response(&error));
            }
        }
    }

    let truncated = entries.iter().any(|entry| entry.truncated);
    let response = LogsHistoryResponse {
        container_id,
        entries,
        truncated,
        fetched_at: timestamp_now(),
    };
    Ok(HttpResponse::Ok()
        .insert_header((CACHE_CONTROL, "no-store"))
        .json(response))
}

/// Follow a container's logs as a long-lived NDJSON stream.
///
/// A finite `tail=0&follow=false` probe runs before streaming headers are sent
/// so Docker failures become real HTTP statuses. At most four streams may run
/// concurrently; each holds a permit until the response body is dropped.
pub async fn follow_container_logs(
    docker_client: web::Data<DockerClient>,
    log_stream_state: web::Data<LogStreamState>,
    path: web::Path<String>,
    request: HttpRequest,
) -> ActixResult<HttpResponse> {
    let container_id = path.into_inner();
    if !is_valid_container_id(&container_id) {
        return Ok(invalid_request_response(
            "container id must be a 64-character lowercase hex string",
        ));
    }
    let Some(query) = parse_logs_query(&request) else {
        return Ok(invalid_request_response("invalid query parameters"));
    };
    let tail = match parse_tail(query.tail.as_deref(), 0) {
        Ok(tail) => tail,
        Err(message) => return Ok(invalid_request_response(message)),
    };
    let permit = match log_stream_state.try_acquire() {
        Ok(permit) => permit,
        Err(_) => return Ok(too_many_streams_response()),
    };

    if let Err(error) = docker_client.probe_logs(&container_id).await {
        log::warn!("Failed to probe logs for container {container_id}: {error}");
        return Ok(logs_error_response(&error));
    }

    let logs = docker_client.container_logs(&container_id, true, &tail.to_string());
    let body = ndjson_stream(logs, permit, log_stream_state.shutdown_token());
    Ok(HttpResponse::Ok()
        .insert_header((CONTENT_TYPE, "application/x-ndjson"))
        .insert_header((CACHE_CONTROL, "no-store"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(body))
}

/// Runtime frontend configuration.
///
/// Returns `demo_mode`, `theme`, and `discovery_interval` so the frontend can
/// decide which color scheme to apply and when to poll for fresh topology.
pub async fn get_config(config: web::Data<Config>) -> ActixResult<HttpResponse> {
    let config_resp = serde_json::json!({
        "demo_mode": config.demo_mode,
        "theme": config.frontend_theme,
        "discovery_interval": config.discovery_interval,
    });

    Ok(HttpResponse::Ok().json(config_resp))
}

/// Register all API routes under the given service config scope.
pub fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/health", web::get().to(health))
        .route("/config", web::get().to(get_config))
        .route("/containers", web::get().to(get_containers))
        .route("/containers/{id}/logs", web::get().to(get_container_logs))
        .route(
            "/containers/{id}/logs/stream",
            web::get().to(follow_container_logs),
        )
        .route("/networks", web::get().to(get_networks))
        .route("/topology", web::get().to(get_network_topology));
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::docker::{ContainerNetworkInfo, IpamConfigInfo, PortInfo};

    fn network(id: &str, name: &str) -> NetworkInfo {
        NetworkInfo {
            id: id.to_string(),
            name: name.to_string(),
            driver: "bridge".to_string(),
            scope: "local".to_string(),
            subnet: None,
            ipam_configs: None::<Vec<IpamConfigInfo>>,
            internal: false,
            containers: Vec::new(),
        }
    }

    fn container(
        id: &str,
        state: Option<&str>,
        attachments: &[(&str, Option<&str>)],
    ) -> ContainerInfo {
        ContainerInfo {
            id: id.to_string(),
            name: id.to_string(),
            image: "alpine:3.20".to_string(),
            status: "Up 1 minute".to_string(),
            state: state.map(str::to_string),
            network_mode: None,
            created: 1_700_000_000,
            ports: Vec::<PortInfo>::new(),
            networks: attachments
                .iter()
                .map(|(name, network_id)| {
                    (
                        (*name).to_string(),
                        ContainerNetworkInfo {
                            network_id: network_id.map(str::to_string),
                            ipv4_address: None,
                            ipv6_address: None,
                            ip_address: None,
                            mac_address: None,
                        },
                    )
                })
                .collect::<HashMap<_, _>>(),
        }
    }

    fn edge_set(edges: Vec<Edge>) -> HashSet<(String, String)> {
        edges
            .into_iter()
            .map(|edge| (edge.source, edge.target))
            .collect()
    }

    #[test]
    fn attachment_full_id_is_preferred_over_network_name() {
        let networks = vec![network("network-a-id", "net-a")];
        let containers = vec![container(
            "container-id",
            Some("running"),
            &[("net-a", Some("network-a-id"))],
        )];

        assert_eq!(
            edge_set(topology_edges(&containers, &networks)),
            HashSet::from([("container-id".to_string(), "network-a-id".to_string())])
        );
    }

    #[test]
    fn stale_attachment_id_does_not_fall_back_to_network_name() {
        let networks = vec![network("current-network-id", "net-a")];
        let containers = vec![container(
            "container-id",
            Some("running"),
            &[("net-a", Some("stale-network-id"))],
        )];

        assert!(topology_edges(&containers, &networks).is_empty());
    }

    #[test]
    fn missing_attachment_id_uses_unique_network_name() {
        let networks = vec![
            network("network-a-id", "net-a"),
            network("network-b-id", "net-b"),
        ];
        let containers = vec![container(
            "container-id",
            Some("paused"),
            &[("net-b", None), ("net-a", Some(""))],
        )];

        assert_eq!(
            edge_set(topology_edges(&containers, &networks)),
            HashSet::from([
                ("container-id".to_string(), "network-a-id".to_string()),
                ("container-id".to_string(), "network-b-id".to_string()),
            ])
        );
    }

    #[test]
    fn ambiguous_network_name_without_attachment_id_produces_no_edge() {
        let networks = vec![
            network("network-a-id", "duplicate"),
            network("network-b-id", "duplicate"),
        ];
        let containers = vec![container(
            "container-id",
            Some("restarting"),
            &[("duplicate", None)],
        )];

        assert!(topology_edges(&containers, &networks).is_empty());
    }

    #[test]
    fn inactive_or_unknown_states_do_not_produce_edges() {
        let networks = vec![network("network-a-id", "net-a")];
        for state in [Some("created"), Some("exited"), Some("dead"), None] {
            let containers = vec![container(
                "container-id",
                state,
                &[("net-a", Some("network-a-id"))],
            )];
            assert!(
                topology_edges(&containers, &networks).is_empty(),
                "state {state:?} must not produce an edge"
            );
        }
    }

    #[test]
    fn edges_are_deduplicated() {
        let networks = vec![network("network-a-id", "net-a")];
        let containers = vec![container(
            "container-id",
            Some("running"),
            &[
                ("alias-a", Some("network-a-id")),
                ("alias-b", Some("network-a-id")),
            ],
        )];

        let edges = topology_edges(&containers, &networks);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].source, "container-id");
        assert_eq!(edges[0].target, "network-a-id");
    }

    #[test]
    fn parse_tail_default_and_boundaries_return_expected_value() {
        // GIVEN absent values and boundary values for each endpoint minimum.
        // WHEN the tail query value is parsed.
        // THEN the default and every inclusive boundary are accepted.
        assert_eq!(parse_tail(None, 0), Ok(DEFAULT_TAIL));
        assert_eq!(parse_tail(None, 1), Ok(DEFAULT_TAIL));
        assert_eq!(parse_tail(Some("0"), 0), Ok(0));
        assert_eq!(parse_tail(Some("1"), 1), Ok(1));
        assert_eq!(parse_tail(Some("1000"), 0), Ok(MAX_TAIL));
        assert_eq!(parse_tail(Some("1000"), 1), Ok(MAX_TAIL));
    }

    #[test]
    fn parse_tail_out_of_range_or_non_numeric_returns_error() {
        // GIVEN values outside the range or not representable as an unsigned integer.
        let invalid = [
            (Some("0"), 1),
            (Some("1001"), 0),
            (Some("1001"), 1),
            (Some("-1"), 0),
            (Some(""), 0),
            (Some("abc"), 0),
            (Some("1.5"), 0),
        ];

        // WHEN each value is parsed.
        // THEN every invalid value is rejected.
        for (value, minimum) in invalid {
            assert!(
                parse_tail(value, minimum).is_err(),
                "expected invalid tail: {value:?} with minimum {minimum}"
            );
        }
    }

    #[test]
    fn shared_namespace_child_links_only_to_exact_snapshot_parent() {
        // GIVEN a running child whose mode names a present parent by exact ID.
        let mut child = container(
            "child-id",
            Some("running"),
            &[("bridge", Some("network-id"))],
        );
        child.network_mode = Some("container:parent-id".to_string());
        let containers = vec![container("parent-id", Some("running"), &[]), child];
        let networks = vec![network("network-id", "bridge")];

        // WHEN Docker topology edges are derived.
        let edges = topology_edges(&containers, &networks);

        // THEN the child shares the namespace, emits no membership edge, and unresolved/name/self references vanish.
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].source, "child-id");
        assert_eq!(edges[0].target, "parent-id");
        assert_eq!(edges[0].kind, "namespace_share");

        let mut dangling = container(
            "dangling",
            Some("running"),
            &[("bridge", Some("network-id"))],
        );
        dangling.network_mode = Some("container:missing-parent".to_string());
        let mut name = container(
            "name-mode",
            Some("running"),
            &[("bridge", Some("network-id"))],
        );
        name.network_mode = Some("container:parent-name".to_string());
        let mut named_parent = container("parent-other-id", Some("running"), &[]);
        named_parent.name = "parent-name".to_string();
        let mut self_mode = container("self", Some("running"), &[]);
        self_mode.network_mode = Some("container:self".to_string());
        let snapshot = vec![
            containers[0].clone(),
            named_parent,
            dangling,
            name,
            self_mode,
        ];
        assert!(topology_edges(&snapshot, &networks).is_empty());
    }
}
