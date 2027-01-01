use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bollard::container::LogOutput;
use bollard::models::{ContainerSummary, PortTypeEnum};
use bollard::query_parameters::{
    EventsOptionsBuilder, ListContainersOptionsBuilder, ListNetworksOptions, ListVolumesOptions,
    LogsOptionsBuilder,
};
use bollard::{ClientVersion, Docker};
use futures_util::StreamExt;
use futures_util::future::join_all;
use futures_util::stream::BoxStream;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::{Mutex, OnceCell, broadcast};

use crate::config::{Config, ConfigError, DockerEndpoint, parse_docker_endpoint};
use crate::logs::{LogEntry, parse_log_chunk_iter};

/// Number of parsed log entries buffered between Docker and the HTTP body.
const LOG_CHANNEL_CAPACITY: usize = 64;

const ENGINE_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const EVENT_RECONCILE_GRACE: std::time::Duration = std::time::Duration::from_secs(6);
const HEALTH_INSPECT_TIMEOUT: Duration = Duration::from_millis(600);
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(120);
const HEALTH_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const HEALTH_COLLECTION_BUDGET: usize = 2;
const HEALTH_COLLECTION_INTERVAL: Duration = Duration::from_secs(1);
const METRICS_TIMEOUT: Duration = Duration::from_millis(2500);
const METRICS_STALE_TTL: Duration = Duration::from_secs(30);
const METRICS_BODY_LIMIT: usize = 1024 * 1024;

/// Sanitized health state, separate from Docker's container lifecycle state.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerHealth {
    Starting,
    Healthy,
    Unhealthy,
    NoCheck,
    None,
    ConfiguredMissing,
    Unknown,
    Stopped,
}

#[derive(Default)]
struct HealthCache {
    entries: HashMap<String, (InspectedContainer, Instant)>,
    revisions: HashMap<String, u64>,
    invalidated: HashSet<String>,
    last_collection: Option<Instant>,
    epoch: u64,
}

#[derive(Clone)]
struct InspectedContainer {
    health: ContainerHealth,
    started_at: Option<String>,
    host_exposed_ports: Vec<(u16, String)>,
}

#[derive(Default)]
struct MetricsCache {
    entries: HashMap<String, (ContainerMetrics, Instant)>,
    revisions: HashMap<String, u64>,
    epoch: u64,
}

/// Sanitized status and resource values for one selected container's latest stats sample.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerMetrics {
    pub engine_id: String,
    pub container_id: String,
    pub status: &'static str,
    pub sampled_at: Option<String>,
    /// Milliseconds since this service received the sample, measured monotonically.
    pub age_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_rx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_tx_bytes: Option<u64>,
}

fn aged_metrics(sample: &ContainerMetrics, received: Instant) -> Option<ContainerMetrics> {
    let age_ms = sample
        .age_ms?
        .saturating_add(received.elapsed().as_millis());
    if age_ms > METRICS_STALE_TTL.as_millis() {
        return None;
    }
    let mut stale = sample.clone();
    stale.status = "stale";
    stale.age_ms = Some(age_ms);
    Some(stale)
}

async fn invalidate_metrics_engine(cache: &Mutex<MetricsCache>) {
    let mut cache = cache.lock().await;
    cache.epoch = cache.epoch.wrapping_add(1);
    cache.entries.clear();
    cache.revisions.clear();
}

async fn invalidate_metrics_resource(cache: &Mutex<MetricsCache>, id: &str) {
    let mut cache = cache.lock().await;
    if cache.entries.contains_key(id) || cache.revisions.contains_key(id) {
        cache.entries.remove(id);
        *cache.revisions.entry(id.to_owned()).or_default() += 1;
    }
}

async fn bounded_response(response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len().checked_add(chunk.len())? > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[derive(serde::Deserialize)]
struct SafeStatsResponse {
    id: Option<String>,
    read: Option<String>,
    preread: Option<String>,
    cpu_stats: Option<SafeCpuStats>,
    precpu_stats: Option<SafeCpuStats>,
    memory_stats: Option<SafeMemoryStats>,
    networks: Option<HashMap<String, SafeNetworkStats>>,
}

#[derive(serde::Deserialize)]
struct SafeCpuStats {
    cpu_usage: Option<SafeCpuUsage>,
    system_cpu_usage: Option<u64>,
    online_cpus: Option<u32>,
}

#[derive(serde::Deserialize)]
struct SafeCpuUsage {
    total_usage: Option<u64>,
    percpu_usage: Option<Vec<u64>>,
}

#[derive(serde::Deserialize)]
struct SafeMemoryStats {
    usage: Option<u64>,
    limit: Option<u64>,
    stats: Option<HashMap<String, serde_json::Value>>,
}

#[derive(serde::Deserialize)]
struct SafeNetworkStats {
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
}

fn metrics_from_stats(engine_id: &str, id: &str, stats: SafeStatsResponse) -> ContainerMetrics {
    let cpu_percent = stats.cpu_stats.as_ref().and_then(|cpu| {
        let previous = stats.precpu_stats.as_ref()?;
        let cpu_delta = cpu
            .cpu_usage
            .as_ref()?
            .total_usage?
            .checked_sub(previous.cpu_usage.as_ref()?.total_usage?)?;
        let system_delta = cpu
            .system_cpu_usage?
            .checked_sub(previous.system_cpu_usage?)?;
        if system_delta == 0 {
            return None;
        }
        let online = cpu.online_cpus.filter(|count| *count > 0).or_else(|| {
            cpu.cpu_usage
                .as_ref()?
                .percpu_usage
                .as_ref()
                .and_then(|cpus| u32::try_from(cpus.len()).ok())
                .filter(|count| *count > 0)
        })?;
        let value = cpu_delta as f64 / system_delta as f64 * f64::from(online) * 100.0;
        value.is_finite().then_some(value)
    });
    let (memory_used_bytes, memory_limit_bytes) =
        stats.memory_stats.map_or((None, None), |memory| {
            let inactive = memory
                .stats
                .as_ref()
                .and_then(|values| {
                    values
                        .get("total_inactive_file")
                        .or_else(|| values.get("inactive_file"))
                })
                .and_then(serde_json::Value::as_u64);
            (
                memory.usage.map(|usage| {
                    inactive
                        .filter(|cache| *cache < usage)
                        .map_or(usage, |cache| usage - cache)
                }),
                memory.limit,
            )
        });
    let (network_rx_bytes, network_tx_bytes) = stats.networks.map_or((None, None), |networks| {
        if networks.is_empty() {
            return (None, None);
        }
        let rx = networks
            .values()
            .try_fold(0_u64, |sum, network| sum.checked_add(network.rx_bytes?));
        let tx = networks
            .values()
            .try_fold(0_u64, |sum, network| sum.checked_add(network.tx_bytes?));
        (rx, tx)
    });
    let sampled_at = stats
        .read
        .as_deref()
        .and_then(|read| {
            time::OffsetDateTime::parse(read, &time::format_description::well_known::Rfc3339).ok()
        })
        .filter(|read| read.year() > 1)
        .and_then(|read| {
            read.format(&time::format_description::well_known::Rfc3339)
                .ok()
        });
    ContainerMetrics {
        engine_id: engine_id.to_owned(),
        container_id: id.to_owned(),
        status: "available",
        sampled_at,
        age_ms: Some(0),
        cpu_percent,
        memory_used_bytes,
        memory_limit_bytes,
        network_rx_bytes,
        network_tx_bytes,
    }
}

fn unavailable_metrics(engine_id: &str, id: &str, status: &'static str) -> ContainerMetrics {
    ContainerMetrics {
        engine_id: engine_id.to_owned(),
        container_id: id.to_owned(),
        status,
        sampled_at: None,
        age_ms: None,
        cpu_percent: None,
        memory_used_bytes: None,
        memory_limit_bytes: None,
        network_rx_bytes: None,
        network_tx_bytes: None,
    }
}

async fn invalidate_health_cache(cache: &Mutex<HealthCache>) {
    let mut cache = cache.lock().await;
    cache.epoch = cache.epoch.wrapping_add(1);
    cache.entries.clear();
    cache.revisions.clear();
    cache.invalidated.clear();
    cache.last_collection = None;
}

fn invalidate_tracked_health_entry(cache: &mut HealthCache, id: &str) {
    if let Some(revision) = cache.revisions.get_mut(id) {
        *revision = revision.wrapping_add(1);
        cache.entries.remove(id);
        cache.invalidated.insert(id.to_owned());
    }
}

#[derive(serde::Deserialize)]
struct SafeHealthInspect {
    #[serde(rename = "Config")]
    config: Option<SafeHealthConfig>,
    #[serde(rename = "State")]
    state: Option<SafeHealthState>,
}
#[derive(serde::Deserialize)]
struct SafeHealthConfig {
    #[serde(rename = "Healthcheck")]
    healthcheck: Option<SafeHealthCheck>,
    #[serde(rename = "ExposedPorts")]
    exposed_ports: Option<HashMap<String, serde_json::Value>>,
}
#[derive(serde::Deserialize)]
struct SafeHealthCheck {
    #[serde(rename = "Test")]
    test: Option<Vec<String>>,
}
#[derive(serde::Deserialize)]
struct SafeHealthState {
    #[serde(rename = "Status")]
    status: Option<String>,
    #[serde(rename = "Health")]
    health: Option<SafeHealthStatus>,
    #[serde(rename = "StartedAt")]
    started_at: Option<String>,
}
#[derive(serde::Deserialize)]
struct SafeHealthStatus {
    #[serde(rename = "Status")]
    status: Option<String>,
}

fn health_from_inspect(inspect: &SafeHealthInspect) -> ContainerHealth {
    let Some(config) = inspect.config.as_ref() else {
        return ContainerHealth::Unknown;
    };
    let Some(lifecycle) = inspect
        .state
        .as_ref()
        .and_then(|state| state.status.as_deref())
    else {
        return ContainerHealth::Unknown;
    };
    if !matches!(lifecycle, "running" | "paused" | "restarting") {
        return ContainerHealth::Stopped;
    }
    let Some(check) = config.healthcheck.as_ref() else {
        return ContainerHealth::NoCheck;
    };
    if check
        .test
        .as_ref()
        .and_then(|test| test.first())
        .is_some_and(|test| test == "NONE")
    {
        return ContainerHealth::None;
    }
    match inspect
        .state
        .as_ref()
        .and_then(|state| state.health.as_ref())
        .and_then(|health| health.status.as_deref())
    {
        Some("starting") => ContainerHealth::Starting,
        Some("healthy") => ContainerHealth::Healthy,
        Some("unhealthy") => ContainerHealth::Unhealthy,
        Some("none") | None => ContainerHealth::ConfiguredMissing,
        _ => ContainerHealth::ConfiguredMissing,
    }
}

pub(crate) fn valid_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Errors that can occur when interacting with the Docker daemon.
#[derive(Debug, Error)]
pub enum DockerError {
    /// The requested container does not exist.
    #[error("Container not found")]
    ContainerNotFound,
    /// The container's logging driver does not support reading logs.
    #[error("Container logs are not supported")]
    LogsUnsupported,
    /// Docker rejected the request because of rate limiting.
    #[error("Docker rate limit exceeded")]
    RateLimited,
    /// The Docker host configuration uses an unsupported or malformed endpoint.
    #[error(transparent)]
    ConfigError(#[from] ConfigError),
    /// The Docker daemon is unreachable or the connection was lost.
    #[error("Failed to connect to Docker daemon: {0}")]
    ConnectionError(#[from] bollard::errors::Error),
    /// Every configured Docker Engine timed out during the operation.
    #[error("No configured Docker Engine is reachable")]
    NoEnginesReachable,
}

/// Return whether a Docker 500 message says the logging driver cannot be read.
fn message_reports_unsupported_logs(message: &str) -> bool {
    message.contains("logging driver")
        || (message.contains("log")
            && (message.contains("unsupported") || message.contains("not supported")))
}

/// Map a bollard error from a logs request to a typed [`DockerError`].
fn map_logs_error(error: bollard::errors::Error) -> DockerError {
    if let bollard::errors::Error::DockerResponseServerError {
        status_code,
        message,
    } = &error
    {
        let message = message.to_ascii_lowercase();
        if *status_code == 404 || message.contains("no such container") {
            return DockerError::ContainerNotFound;
        }
        if *status_code == 501
            || (*status_code == 500 && message_reports_unsupported_logs(&message))
        {
            return DockerError::LogsUnsupported;
        }
        if *status_code == 429 {
            return DockerError::RateLimited;
        }
    }
    DockerError::ConnectionError(error)
}

/// Split a bollard log output into its stream name and decoded text.
fn log_output_parts(output: LogOutput) -> (&'static str, String) {
    let (stream, message) = match output {
        LogOutput::StdOut { message } => ("stdout", message),
        LogOutput::StdErr { message } => ("stderr", message),
        LogOutput::StdIn { message } => ("stdin", message),
        LogOutput::Console { message } => ("console", message),
    };
    (stream, String::from_utf8_lossy(&message).into_owned())
}

/// Client for querying the local Docker daemon via its Unix socket.
#[derive(Clone)]
pub struct DockerClient {
    engines: Vec<EngineClient>,
    last_successful_refresh: Arc<Mutex<HashMap<String, time::OffsetDateTime>>>,
    events: Arc<broadcast::Sender<TopologyEvent>>,
}

/// A container selected by exact Compose project and service labels.
#[derive(Debug, Clone)]
pub struct ProjectContainer {
    /// Full 64-character Docker identifier used for log requests.
    pub raw_id: String,
    /// Identifier matching the topology representation.
    pub topology_id: String,
    /// Container name without Docker's leading slash.
    pub name: String,
    /// Compose service label.
    pub service: String,
    /// Docker lifecycle state.
    pub state: String,
}

/// Sanitized Docker event used to invalidate a client topology snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct TopologyEvent {
    pub engine_id: String,
    pub kind: &'static str,
    pub resource_id: Option<String>,
    pub reconcile: bool,
}

fn sanitized_event(
    message: bollard::models::EventMessage,
    engine_id: &str,
    scoped: bool,
) -> Option<TopologyEvent> {
    let action = message.action.as_deref()?;
    let (kind, recognized) = match message.typ? {
        bollard::models::EventMessageTypeEnum::CONTAINER => (
            "container",
            matches!(
                action,
                "create"
                    | "destroy"
                    | "start"
                    | "die"
                    | "stop"
                    | "kill"
                    | "restart"
                    | "pause"
                    | "unpause"
                    | "rename"
            ),
        ),
        bollard::models::EventMessageTypeEnum::NETWORK => (
            "network",
            matches!(
                action,
                "create" | "destroy" | "remove" | "connect" | "disconnect"
            ),
        ),
        bollard::models::EventMessageTypeEnum::VOLUME => {
            ("volume", matches!(action, "create" | "destroy"))
        }
        _ => return None,
    };
    let health = kind == "container" && action.starts_with("health_status:");
    if !recognized && !health {
        return None;
    }
    let resource_id = message
        .actor
        .and_then(|actor| actor.id)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        })
        .map(|id| {
            if scoped {
                format!("{engine_id}:{id}")
            } else {
                id
            }
        });
    Some(TopologyEvent {
        engine_id: engine_id.to_owned(),
        kind: if health { "health_status" } else { kind },
        resource_id,
        reconcile: false,
    })
}

fn reconciliation_event(engine_id: &str) -> TopologyEvent {
    TopologyEvent {
        engine_id: engine_id.to_owned(),
        kind: "reconcile",
        resource_id: None,
        reconcile: true,
    }
}

async fn wait_or_stop(
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    duration: std::time::Duration,
) -> bool {
    tokio::select! {
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
        _ = tokio::time::sleep(duration) => *shutdown.borrow(),
    }
}

#[derive(Clone)]
enum EngineConnection {
    Ready(Docker),
    DeferredUnix {
        path: String,
        timeout: u64,
        client: Arc<OnceCell<Docker>>,
    },
}

#[derive(Clone)]
enum EventConnection {
    Shared,
    Unix { path: String, timeout: u64 },
}

#[derive(Clone)]
struct EngineClient {
    id: String,
    name: String,
    lan_address: Option<String>,
    lan_subnets: Vec<String>,
    connection: EngineConnection,
    event_connection: EventConnection,
    named: bool,
    health_cache: Arc<Mutex<HealthCache>>,
    health_collector: Arc<Mutex<()>>,
    health_http: Option<reqwest::Client>,
    metrics_permit: Arc<tokio::sync::Semaphore>,
    metrics_cache: Arc<Mutex<MetricsCache>>,
}

impl EngineClient {
    fn health_http(event_connection: &EventConnection) -> Option<reqwest::Client> {
        let EventConnection::Unix { path, .. } = event_connection else {
            return None;
        };
        reqwest::Client::builder()
            .unix_socket(path.strip_prefix("unix://").unwrap_or(path))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()
    }

    async fn client(&self) -> Result<Docker, bollard::errors::Error> {
        match &self.connection {
            EngineConnection::Ready(client) => Ok(client.clone()),
            EngineConnection::DeferredUnix {
                path,
                timeout,
                client,
            } => client
                .get_or_try_init(|| async {
                    Docker::connect_with_socket(path, *timeout, &docker_api_version())
                })
                .await
                .cloned(),
        }
    }

    async fn event_client(&self) -> Result<Docker, bollard::errors::Error> {
        match &self.event_connection {
            EventConnection::Shared => self.client().await,
            EventConnection::Unix { path, timeout } => {
                Docker::connect_with_socket(path, *timeout, &docker_api_version())
            }
        }
    }
}

fn docker_api_version() -> ClientVersion {
    ClientVersion {
        major_version: 1,
        minor_version: 44,
    }
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

impl DockerClient {
    fn port_protocol_to_string(protocol_type: Option<PortTypeEnum>) -> &'static str {
        match protocol_type {
            Some(PortTypeEnum::TCP) => "tcp",
            Some(PortTypeEnum::UDP) => "udp",
            Some(PortTypeEnum::SCTP) => "sctp",
            Some(PortTypeEnum::EMPTY) => "tcp",
            None => "tcp",
        }
    }

    /// Create a new Docker client connected to the socket path from `config`.
    pub fn new(config: &Config) -> Result<Self, DockerError> {
        // API 1.44 is supported by both the Docker 26 fixture and Docker 29.
        let version = docker_api_version();
        let engines = if config.docker_hosts.is_empty() {
            let event_connection = EventConnection::Unix {
                path: config.docker_socket_path.clone(),
                timeout: config.docker_timeout_seconds,
            };
            vec![EngineClient {
                id: "local".into(),
                name: "Local Docker Engine".into(),
                lan_address: None,
                lan_subnets: Vec::new(),
                connection: EngineConnection::Ready(Docker::connect_with_socket(
                    &config.docker_socket_path,
                    config.docker_timeout_seconds,
                    &version,
                )?),
                health_http: EngineClient::health_http(&event_connection),
                event_connection,
                named: false,
                health_cache: Arc::default(),
                health_collector: Arc::default(),
                metrics_permit: Arc::new(tokio::sync::Semaphore::new(1)),
                metrics_cache: Arc::default(),
            }]
        } else {
            config
                .docker_hosts
                .iter()
                .map(|host| {
                    let endpoint = parse_docker_endpoint(host)?;
                    let event_connection = match &endpoint {
                        DockerEndpoint::Unix { path } => EventConnection::Unix {
                            path: (*path).to_owned(),
                            timeout: config.docker_timeout_seconds,
                        },
                        DockerEndpoint::MutualTls { .. } => EventConnection::Shared,
                    };
                    let connection =
                        Self::connect_endpoint(endpoint, config.docker_timeout_seconds, &version)?;
                    let health_http = EngineClient::health_http(&event_connection);
                    Ok(EngineClient {
                        id: host.id.clone(),
                        name: host.name.clone(),
                        lan_address: host.lan_address.clone(),
                        lan_subnets: host.lan_subnets.clone(),
                        connection,
                        event_connection,
                        named: true,
                        health_http,
                        health_cache: Arc::default(),
                        health_collector: Arc::default(),
                        metrics_permit: Arc::new(tokio::sync::Semaphore::new(1)),
                        metrics_cache: Arc::default(),
                    })
                })
                .collect::<Result<Vec<_>, DockerError>>()?
        };
        Ok(DockerClient {
            engines,
            last_successful_refresh: Arc::default(),
            events: Arc::new(broadcast::channel(32).0),
        })
    }

    /// Subscribe to sanitized topology invalidations.
    pub fn subscribe_events(&self) -> broadcast::Receiver<TopologyEvent> {
        self.events.subscribe()
    }

    /// Return the first configured engine ID for generic reconciliation events.
    pub fn default_engine_id(&self) -> &str {
        self.engines
            .first()
            .map_or("local", |engine| engine.id.as_str())
    }

    /// Whether the configured engine identifier is known to this client.
    pub fn has_engine(&self, engine_id: &str) -> bool {
        self.engines.iter().any(|engine| engine.id == engine_id)
    }

    /// Return a recent Docker lifecycle identity from the owning Engine's bounded inspect cache.
    pub async fn inspected_started_at(&self, engine_id: &str, id: &str) -> Option<String> {
        if !valid_container_id(id) {
            return None;
        }
        let engine = self.engines.iter().find(|engine| engine.id == engine_id)?;
        let cache = engine.health_cache.lock().await;
        let (inspection, received) = cache.entries.get(id)?;
        if received.elapsed() >= HEALTH_CACHE_TTL || cache.invalidated.contains(id) {
            return None;
        }
        inspection.started_at.clone()
    }

    /// Return exposed TCP/UDP metadata from the same recent lifecycle inspection as health.
    pub async fn inspected_exposed_ports(&self, engine_id: &str, id: &str) -> Vec<(u16, String)> {
        if !valid_container_id(id) {
            return Vec::new();
        }
        let Some(engine) = self.engines.iter().find(|engine| engine.id == engine_id) else {
            return Vec::new();
        };
        let cache = engine.health_cache.lock().await;
        let Some((inspection, received)) = cache.entries.get(id) else {
            return Vec::new();
        };
        if received.elapsed() >= HEALTH_CACHE_TTL || cache.invalidated.contains(id) {
            return Vec::new();
        }
        inspection.host_exposed_ports.clone()
    }

    /// Collect a bounded sanitized stats sample from one selected configured engine.
    pub async fn container_metrics(&self, engine_id: &str, id: &str) -> ContainerMetrics {
        let unavailable = || unavailable_metrics(engine_id, id, "unavailable");
        if !valid_container_id(id) {
            return unavailable();
        }
        let Some(engine) = self.engines.iter().find(|engine| engine.id == engine_id) else {
            return unavailable();
        };
        let key = id;
        let Ok(_permit) = engine.metrics_permit.clone().try_acquire_owned() else {
            return Self::stale_or_unavailable(&engine.metrics_cache, engine_id, id).await;
        };
        let Some(http) = engine.health_http.as_ref() else {
            return unavailable();
        };
        let (revision, epoch) = {
            let mut cache = engine.metrics_cache.lock().await;
            if cache.revisions.len() >= 512 && !cache.revisions.contains_key(key) {
                cache.revisions.clear();
                cache.epoch = cache.epoch.wrapping_add(1);
                cache.entries.clear();
            }
            let revision = *cache.revisions.entry(key.to_owned()).or_default();
            (revision, cache.epoch)
        };
        let sample = tokio::time::timeout(METRICS_TIMEOUT, async {
            let url =
                format!("http://localhost/v1.44/containers/{id}/stats?stream=false&one-shot=false");
            let response = http.get(url).send().await.ok()?;
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                || response.status().is_server_error()
            {
                return None;
            }
            if !response.status().is_success() {
                return Some(Err("gone"));
            }
            let body = bounded_response(response, METRICS_BODY_LIMIT).await?;
            let mut stats: SafeStatsResponse = serde_json::from_slice(&body).ok()?;
            if stats.id.as_deref() != Some(id) {
                return Some(Err("gone"));
            }
            let read = stats.read.as_deref().and_then(|value| {
                time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                    .ok()
            });
            let inactive = read.is_none_or(|read| read.year() <= 1)
                && stats
                    .cpu_stats
                    .as_ref()
                    .and_then(|cpu| cpu.cpu_usage.as_ref())
                    .and_then(|usage| usage.total_usage)
                    .unwrap_or(0)
                    == 0
                && stats
                    .memory_stats
                    .as_ref()
                    .and_then(|memory| memory.usage)
                    .unwrap_or(0)
                    == 0
                && stats.networks.as_ref().is_none_or(HashMap::is_empty);
            if inactive {
                return Some(Err("stopped"));
            }
            let preread = stats.preread.as_deref().and_then(|value| {
                time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                    .ok()
            });
            if preread.is_none_or(|preread| {
                preread.year() <= 1 || read.is_none_or(|read| read <= preread)
            }) {
                stats.precpu_stats = None;
            }
            let metrics = metrics_from_stats(engine_id, id, stats);
            if metrics.sampled_at.is_none()
                || (metrics.cpu_percent.is_none()
                    && metrics.memory_used_bytes.is_none()
                    && metrics.memory_limit_bytes.is_none()
                    && metrics.network_rx_bytes.is_none()
                    && metrics.network_tx_bytes.is_none())
            {
                return Some(Err("unavailable"));
            }
            Some(Ok(metrics))
        })
        .await;
        match sample {
            Ok(Some(Ok(metrics))) => {
                let mut cache = engine.metrics_cache.lock().await;
                if cache.revisions.get(key).copied().unwrap_or_default() != revision
                    || cache.epoch != epoch
                {
                    return unavailable();
                }
                if let Some((previous, received)) = cache
                    .entries
                    .get(key)
                    .map(|(previous, received)| (previous.clone(), *received))
                    && previous.sampled_at == metrics.sampled_at
                {
                    return aged_metrics(&previous, received).unwrap_or_else(unavailable);
                }
                if cache.entries.len() >= 128
                    && !cache.entries.contains_key(key)
                    && let Some(oldest) = cache
                        .entries
                        .iter()
                        .min_by_key(|(_, (_, received))| *received)
                        .map(|(key, _)| key.clone())
                {
                    cache.entries.remove(&oldest);
                }
                cache
                    .entries
                    .insert(key.to_owned(), (metrics.clone(), Instant::now()));
                metrics
            }
            Ok(Some(Err("stopped"))) => {
                let mut cache = engine.metrics_cache.lock().await;
                cache.entries.remove(key);
                unavailable_metrics(engine_id, id, "stopped")
            }
            Ok(Some(Err("gone"))) => {
                engine.metrics_cache.lock().await.entries.remove(key);
                unavailable()
            }
            Ok(Some(Err(_))) | Ok(None) | Err(_) => {
                Self::stale_or_unavailable(&engine.metrics_cache, engine_id, id).await
            }
        }
    }

    async fn stale_or_unavailable(
        metrics_cache: &Mutex<MetricsCache>,
        engine_id: &str,
        id: &str,
    ) -> ContainerMetrics {
        let cache = metrics_cache.lock().await;
        cache
            .entries
            .get(id)
            .and_then(|(sample, received)| aged_metrics(sample, *received))
            .unwrap_or_else(|| unavailable_metrics(engine_id, id, "unavailable"))
    }

    /// Watch each configured Engine using its existing Bollard connection.
    pub fn start_event_watcher_with_shutdown(&self, shutdown: tokio::sync::watch::Receiver<bool>) {
        let scoped = self.engines.len() > 1;
        for engine in self.engines.clone() {
            let events = self.events.clone();
            let health_cache = engine.health_cache.clone();
            let metrics_cache = engine.metrics_cache.clone();
            let mut stop = shutdown.clone();
            tokio::spawn(async move {
                let mut backoff = std::time::Duration::from_secs(1);
                let mut reconciliation_pending = true;
                loop {
                    if *stop.borrow() || stop.has_changed().is_err() {
                        break;
                    }
                    let Ok(client) = engine.event_client().await else {
                        invalidate_health_cache(&health_cache).await;
                        invalidate_metrics_engine(&metrics_cache).await;
                        if wait_or_stop(&mut stop, backoff).await {
                            break;
                        }
                        backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                        continue;
                    };
                    let mut filters = HashMap::new();
                    filters.insert("type", vec!["container", "network", "volume"]);
                    let mut stream =
                        client.events(Some(EventsOptionsBuilder::new().filters(&filters).build()));
                    let mut pending = HashMap::new();
                    let connected = tokio::time::Instant::now();
                    let quiet_reconciliation = tokio::time::sleep(EVENT_RECONCILE_GRACE);
                    tokio::pin!(quiet_reconciliation);
                    let mut stream_established = false;
                    let mut flush_at: Option<tokio::time::Instant> = None;
                    loop {
                        tokio::select! {
                            changed = stop.changed() => if changed.is_err() || *stop.borrow() { return; },
                            _ = &mut quiet_reconciliation, if !stream_established => {
                                stream_established = true;
                                if reconciliation_pending {
                                    invalidate_health_cache(&health_cache).await;
                                    let _ = events.send(reconciliation_event(&engine.id));
                                    reconciliation_pending = false;
                                }
                            },
                            _ = tokio::time::sleep_until(flush_at.unwrap_or_else(|| tokio::time::Instant::now() + std::time::Duration::from_secs(86400))), if flush_at.is_some() => {
                                for (_, event) in pending.drain() { let _ = events.send(event); }
                                flush_at = None;
                            },
                            message = stream.next() => match message {
                                Some(Ok(message)) => {
                                    if !stream_established {
                                        stream_established = true;
                                        if reconciliation_pending {
                                            invalidate_health_cache(&health_cache).await;
                                            let _ = events.send(reconciliation_event(&engine.id));
                                            reconciliation_pending = false;
                                        }
                                    }
                                    if let Some(event) = sanitized_event(message, &engine.id, scoped) {
                                        if event.reconcile {
                                            invalidate_health_cache(&health_cache).await;
                                            invalidate_metrics_engine(&metrics_cache).await;
                                        } else if (event.kind == "health_status" || event.kind == "container")
                                            && let Some(id) = event.resource_id.as_deref() {
                                            let raw_id = id.strip_prefix(&format!("{}:", engine.id)).unwrap_or(id);
                                            let mut cache = health_cache.lock().await;
                                            invalidate_tracked_health_entry(&mut cache, raw_id);
                                        }
                                        if event.kind == "container"
                                            && let Some(id) = event.resource_id.as_deref()
                                        {
                                            let raw_id = id.strip_prefix(&format!("{}:", engine.id)).unwrap_or(id);
                                            invalidate_metrics_resource(&metrics_cache, raw_id).await;
                                        }
                                        let key = (event.kind, event.resource_id.clone());
                                        if pending.len() < 32 || pending.contains_key(&key) { pending.insert(key, event); }
                                        else { pending.clear(); pending.insert(("reconcile", None), reconciliation_event(&engine.id)); }
                                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + std::time::Duration::from_millis(200));
                                    }
                                },
                                Some(Err(error)) => {
                                    invalidate_health_cache(&health_cache).await;
                                    invalidate_metrics_engine(&metrics_cache).await;
                                    if stream_established { reconciliation_pending = true; }
                                    log::warn!("Docker events unavailable for Engine {}: {error}", engine.id);
                                    break;
                                },
                                None => {
                                    invalidate_health_cache(&health_cache).await;
                                    invalidate_metrics_engine(&metrics_cache).await;
                                    if stream_established { reconciliation_pending = true; }
                                    break;
                                },
                            }
                        }
                    }
                    if connected.elapsed() >= std::time::Duration::from_secs(10) {
                        backoff = std::time::Duration::from_secs(1);
                    }
                    if wait_or_stop(&mut stop, backoff).await {
                        break;
                    }
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                }
            });
        }
    }

    fn connect_endpoint(
        endpoint: DockerEndpoint<'_>,
        timeout: u64,
        version: &ClientVersion,
    ) -> Result<EngineConnection, DockerError> {
        match endpoint {
            DockerEndpoint::MutualTls {
                authority,
                credentials: tls,
            } => Ok(EngineConnection::Ready(Docker::connect_with_ssl(
                authority.as_str(),
                &tls.client_key,
                &tls.client_cert,
                &tls.ca_cert,
                timeout,
                version,
            )?)),
            DockerEndpoint::Unix { path } => {
                match Docker::connect_with_socket(path, timeout, version) {
                    Ok(client) => Ok(EngineConnection::Ready(client)),
                    Err(bollard::errors::Error::SocketNotFoundError(_)) => {
                        Ok(EngineConnection::DeferredUnix {
                            path: path.to_owned(),
                            timeout,
                            client: Arc::new(OnceCell::new()),
                        })
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    /// Ping the Docker daemon to verify connectivity.
    pub async fn ping(&self) -> Result<(), DockerError> {
        let statuses = join_all(self.engines.iter().map(|engine| async move {
            match engine.client().await {
                Ok(client) => tokio::time::timeout(ENGINE_REFRESH_TIMEOUT, client.ping()).await,
                Err(error) => Ok(Err(error)),
            }
        }))
        .await;
        let mut failure = DockerError::NoEnginesReachable;
        for status in statuses {
            match status {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(error)) => failure = error.into(),
                Err(_) => {}
            }
        }
        Err(failure)
    }

    /// Ping only the first configured Docker Engine for per-engine consumers.
    pub async fn default_engine_ping(&self) -> Result<(), DockerError> {
        let engine = self
            .engines
            .first()
            .ok_or(DockerError::NoEnginesReachable)?;
        let client = match engine.client().await {
            Ok(client) => client,
            Err(error) => {
                invalidate_health_cache(&engine.health_cache).await;
                return Err(error.into());
            }
        };
        match tokio::time::timeout(ENGINE_REFRESH_TIMEOUT, client.ping()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => {
                invalidate_health_cache(&engine.health_cache).await;
                Err(error.into())
            }
            Err(_) => {
                invalidate_health_cache(&engine.health_cache).await;
                Err(bollard::errors::Error::RequestTimeoutError.into())
            }
        }
    }

    /// List containers from only the first configured Engine, preserving the IDs
    /// and health projection used by topology responses.
    pub async fn default_engine_containers(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        let engine = self
            .engines
            .first()
            .ok_or(DockerError::NoEnginesReachable)?;
        let scope_ids = self.engines.len() > 1;
        let items = match Self::fetch_containers(engine).await {
            Ok(items) => items,
            Err(error) => {
                invalidate_health_cache(&engine.health_cache).await;
                return Err(error);
            }
        };
        Ok(self
            .project_engine_containers(engine, items, scope_ids)
            .await)
    }

    /// Select real containers from one configured Engine by exact Compose labels.
    ///
    /// Inventory is fetched once and filtered locally because socket proxies may
    /// reject label-filter query parameters. Planned Compose services and
    /// one-off containers are never returned.
    pub async fn project_containers(
        &self,
        engine_id: &str,
        project: &str,
        services: Option<&[String]>,
    ) -> Result<Vec<ProjectContainer>, DockerError> {
        let engine = self
            .engines
            .iter()
            .find(|engine| engine.id == engine_id)
            .ok_or(DockerError::ContainerNotFound)?;
        let client = engine.client().await?;
        let summaries = Self::fetch_containers_with_client(engine, &client).await?;
        let scope_ids = self.engines.len() > 1;
        let requested: Option<HashSet<String>> =
            services.map(|items| items.iter().cloned().collect());
        let mut requested_present = HashSet::<String>::new();
        let mut result = Vec::new();
        for summary in summaries {
            let labels = summary.labels.as_ref().cloned().unwrap_or_default();
            if labels.get("com.docker.compose.project").map(String::as_str) != Some(project)
                || labels
                    .get("com.docker.compose.oneoff")
                    .is_some_and(|value| value.eq_ignore_ascii_case("true"))
            {
                continue;
            }
            let Some(service) = labels.get("com.docker.compose.service") else {
                continue;
            };
            if requested
                .as_ref()
                .is_some_and(|items| !items.contains(service))
            {
                continue;
            }
            requested_present.insert(service.clone());
            let Some(raw_id) = summary
                .id
                .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            else {
                continue;
            };
            let name = summary
                .names
                .unwrap_or_default()
                .first()
                .cloned()
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned();
            result.push(ProjectContainer {
                topology_id: if scope_ids {
                    format!("{engine_id}:{raw_id}")
                } else {
                    raw_id.clone()
                },
                raw_id,
                name,
                service: service.clone(),
                state: summary
                    .state
                    .map(|state| state.to_string())
                    .unwrap_or_else(|| "unknown".to_owned()),
            });
        }
        if requested
            .as_ref()
            .is_some_and(|items| !items.is_subset(&requested_present))
        {
            return Ok(Vec::new());
        }
        Ok(result)
    }

    fn logs_options(follow: bool, tail: &str) -> bollard::query_parameters::LogsOptions {
        LogsOptionsBuilder::new()
            .follow(follow)
            .stdout(true)
            .stderr(true)
            .since(0)
            .until(0)
            .timestamps(true)
            .tail(tail)
            .build()
    }

    async fn logs_client(&self, engine_id: &str) -> Result<Docker, DockerError> {
        let engine = self
            .engines
            .iter()
            .find(|engine| engine.id == engine_id)
            .ok_or(DockerError::ContainerNotFound)?;
        Ok(engine.client().await?)
    }

    /// Probe the logs endpoint without opening a follow stream.
    ///
    /// This drives a finite `tail=0&follow=false` request far enough to surface
    /// Docker response errors before the API commits to streaming headers.
    pub async fn probe_logs(&self, engine_id: &str, container_id: &str) -> Result<(), DockerError> {
        let docker = self.logs_client(engine_id).await?;
        let options = Self::logs_options(false, "0");
        let mut stream = docker.logs(container_id, Some(options));
        match stream.next().await {
            Some(Ok(_)) | None => Ok(()),
            Some(Err(error)) => Err(map_logs_error(error)),
        }
    }

    /// Stream parsed log entries for a container.
    ///
    /// The bollard stream borrows the Docker client, so an owned task drives it
    /// and forwards entries through a channel. The returned stream is therefore
    /// `'static`; dropping it closes the channel, stops the task, and cancels
    /// the underlying Docker request.
    pub async fn container_logs(
        &self,
        engine_id: &str,
        container_id: &str,
        follow: bool,
        tail: &str,
    ) -> Result<BoxStream<'static, Result<LogEntry, DockerError>>, DockerError> {
        self.container_logs_with_capacity(
            engine_id,
            container_id,
            follow,
            tail,
            LOG_CHANNEL_CAPACITY,
        )
        .await
    }

    /// Read container logs through a small cancellation-aware buffer.
    ///
    /// Project history uses capacity two because each decoded line is bounded
    /// to 64 KiB, keeping pending line payloads within 128 KiB per source.
    pub async fn project_container_logs(
        &self,
        engine_id: &str,
        container_id: &str,
        tail: &str,
    ) -> Result<BoxStream<'static, Result<LogEntry, DockerError>>, DockerError> {
        self.container_logs_with_capacity(engine_id, container_id, false, tail, 2)
            .await
    }

    /// Start a project follower that owns its shared upstream permit until Docker exits.
    pub async fn project_follow_container_logs(
        &self,
        engine_id: &str,
        container_id: &str,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<BoxStream<'static, Result<LogEntry, DockerError>>, DockerError> {
        self.container_logs_with_permit(engine_id, container_id, true, "0", 2, Some(permit))
            .await
    }

    async fn container_logs_with_capacity(
        &self,
        engine_id: &str,
        container_id: &str,
        follow: bool,
        tail: &str,
        channel_capacity: usize,
    ) -> Result<BoxStream<'static, Result<LogEntry, DockerError>>, DockerError> {
        self.container_logs_with_permit(
            engine_id,
            container_id,
            follow,
            tail,
            channel_capacity,
            None,
        )
        .await
    }

    async fn container_logs_with_permit(
        &self,
        engine_id: &str,
        container_id: &str,
        follow: bool,
        tail: &str,
        channel_capacity: usize,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<BoxStream<'static, Result<LogEntry, DockerError>>, DockerError> {
        let docker = self.logs_client(engine_id).await?;
        let container_id = container_id.to_owned();
        let options = Self::logs_options(follow, tail);
        let (sender, receiver) = tokio::sync::mpsc::channel(channel_capacity);

        tokio::spawn(async move {
            let _permit = permit;
            let mut stream = docker.logs(&container_id, Some(options));
            loop {
                tokio::select! {
                    _ = sender.closed() => break,
                    output = stream.next() => match output {
                        Some(Ok(output)) => {
                            let (stream_name, text) = log_output_parts(output);
                            for entry in parse_log_chunk_iter(&text, stream_name) {
                                if sender.send(Ok(entry)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Some(Err(error)) => {
                            let _ = sender.send(Err(map_logs_error(error))).await;
                            return;
                        }
                        None => return,
                    },
                }
            }
        });

        Ok(Box::pin(futures_util::stream::unfold(
            receiver,
            |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
        )))
    }

    /// List all containers, including inactive ones, with their ports and network attachments.
    pub async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        let scope_ids = self.engines.len() > 1;
        let mut all = Vec::new();
        let mut available = false;
        let mut failure = DockerError::NoEnginesReachable;
        for (engine, result) in join_all(
            self.engines
                .iter()
                .map(|engine| async move { (engine, Self::fetch_containers(engine).await) }),
        )
        .await
        {
            match result {
                Ok(items) => {
                    available = true;
                    all.extend(
                        self.project_engine_containers(engine, items, scope_ids)
                            .await,
                    );
                }
                Err(error) => {
                    invalidate_health_cache(&engine.health_cache).await;
                    log::warn!(
                        "Docker Engine {} unavailable during container refresh: {error}",
                        engine.id
                    );
                    failure = error;
                }
            }
        }
        if available { Ok(all) } else { Err(failure) }
    }

    async fn project_engine_containers(
        &self,
        engine: &EngineClient,
        summaries: Vec<ContainerSummary>,
        scope_ids: bool,
    ) -> Vec<ContainerInfo> {
        let mut containers: Vec<_> = summaries
            .into_iter()
            .map(Self::container_info_from_summary)
            .collect();
        let ids: HashSet<String> = containers
            .iter()
            .map(|container| container.id.clone())
            .collect();
        if let Ok(_collector) = engine.health_collector.try_lock() {
            let mut candidates: Vec<(usize, u8, Option<Instant>)> = {
                let cache = engine.health_cache.lock().await;
                containers
                    .iter()
                    .enumerate()
                    .filter_map(|(index, container)| {
                        if !matches!(
                            container.state.as_deref(),
                            Some("running" | "paused" | "restarting")
                        ) || !valid_container_id(&container.id)
                        {
                            return None;
                        }
                        let observed = cache.entries.get(&container.id).map(|(_, at)| *at);
                        if observed.is_some_and(|at| at.elapsed() < HEALTH_REFRESH_INTERVAL) {
                            None
                        } else {
                            let priority = if cache.invalidated.contains(&container.id) {
                                0
                            } else if observed.is_none() {
                                1
                            } else {
                                2
                            };
                            Some((index, priority, observed))
                        }
                    })
                    .collect()
            };
            candidates.sort_by_key(|(_, priority, observed)| (*priority, *observed));
            if !candidates.is_empty() {
                let selected = {
                    let mut cache = engine.health_cache.lock().await;
                    if cache
                        .last_collection
                        .is_some_and(|at| at.elapsed() < HEALTH_COLLECTION_INTERVAL)
                    {
                        Vec::new()
                    } else {
                        cache.last_collection = Some(Instant::now());
                        candidates
                            .into_iter()
                            .take(HEALTH_COLLECTION_BUDGET)
                            .map(|(index, _, _)| index)
                            .collect()
                    }
                };
                for index in selected {
                    let id = containers[index].id.clone();
                    let (epoch, revision) = {
                        let mut cache = engine.health_cache.lock().await;
                        let epoch = cache.epoch;
                        let revision = *cache.revisions.entry(id.clone()).or_default();
                        (epoch, revision)
                    };
                    let inspection = Self::inspect_health(engine, &id).await;
                    let mut cache = engine.health_cache.lock().await;
                    if cache.epoch == epoch && cache.revisions.get(&id) == Some(&revision) {
                        cache
                            .entries
                            .insert(id.clone(), (inspection, Instant::now()));
                        cache.invalidated.remove(&id);
                    }
                }
            }
        }
        let mut cache = engine.health_cache.lock().await;
        cache.entries.retain(|id, _| ids.contains(id));
        cache.revisions.retain(|id, _| ids.contains(id));
        cache.invalidated.retain(|id| ids.contains(id));
        for container in &mut containers {
            let health = match container.state.as_deref() {
                Some("running" | "paused" | "restarting") => cache
                    .entries
                    .get(&container.id)
                    .filter(|(_, at)| at.elapsed() < HEALTH_CACHE_TTL)
                    .map_or(ContainerHealth::Unknown, |(inspection, _)| {
                        inspection.health
                    }),
                Some(_) => ContainerHealth::Stopped,
                None => ContainerHealth::Unknown,
            };
            container.health = Some(health);
        }
        drop(cache);
        containers
            .into_iter()
            .map(|container| Self::scope_container(container, engine, scope_ids))
            .collect()
    }

    async fn inspect_health(engine: &EngineClient, id: &str) -> InspectedContainer {
        tokio::time::timeout(
            HEALTH_INSPECT_TIMEOUT,
            Self::inspect_health_response(engine, id),
        )
        .await
        .unwrap_or(InspectedContainer {
            health: ContainerHealth::Unknown,
            started_at: None,
            host_exposed_ports: Vec::new(),
        })
    }

    async fn inspect_health_response(engine: &EngineClient, id: &str) -> InspectedContainer {
        let unavailable = || InspectedContainer {
            health: ContainerHealth::Unknown,
            started_at: None,
            host_exposed_ports: Vec::new(),
        };
        if !valid_container_id(id) {
            return unavailable();
        }
        let Some(client) = &engine.health_http else {
            return unavailable();
        };
        let Ok(response) = client
            .get(format!("http://localhost/v1.44/containers/{id}/json"))
            .send()
            .await
        else {
            return unavailable();
        };
        if !response.status().is_success() {
            return unavailable();
        }
        let Some(body) = bounded_response(response, 65_536).await else {
            return unavailable();
        };
        serde_json::from_slice::<SafeHealthInspect>(&body)
            .map(|inspect| {
                let started_at = inspect.state.as_ref().and_then(|state| {
                    matches!(state.status.as_deref(), Some("running" | "paused"))
                        .then(|| normalize_optional_string(state.started_at.clone()))
                        .flatten()
                });
                let host_exposed_ports = started_at
                    .as_ref()
                    .and(inspect.config.as_ref())
                    .and_then(|config| config.exposed_ports.as_ref())
                    .map(|ports| {
                        ports
                            .keys()
                            .filter_map(|value| {
                                let (port, protocol) = value.split_once('/')?;
                                let port = port.parse::<u16>().ok().filter(|port| *port > 0)?;
                                matches!(protocol, "tcp" | "udp")
                                    .then(|| (port, protocol.to_owned()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                InspectedContainer {
                    health: health_from_inspect(&inspect),
                    started_at,
                    host_exposed_ports,
                }
            })
            .unwrap_or_else(|_| unavailable())
    }

    /// Read only selected Config.Env keys through the bounded Unix inspect transport.
    pub(crate) async fn inspect_application_environment(
        &self,
        engine_id: &str,
        scoped_id: &str,
        keys: &[String],
    ) -> Option<HashMap<String, Option<String>>> {
        let engine = self.engines.iter().find(|engine| engine.id == engine_id)?;
        let client = engine.health_http.as_ref()?;
        let id = scoped_id
            .strip_prefix(&format!("{engine_id}:"))
            .unwrap_or(scoped_id);
        if !valid_container_id(id) {
            return None;
        }
        let response = tokio::time::timeout(
            HEALTH_INSPECT_TIMEOUT,
            client
                .get(format!("http://localhost/v1.44/containers/{id}/json"))
                .send(),
        )
        .await
        .ok()?
        .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body = bounded_response(response, 65_536).await?;
        let inspect: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let env = inspect
            .get("Config")
            .and_then(|config| config.get("Env"))
            .and_then(serde_json::Value::as_array);
        let mut result = HashMap::new();
        for key in keys {
            let matches: Vec<_> = env
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .filter_map(|entry| entry.split_once('='))
                .filter(|(name, _)| *name == key)
                .map(|(_, value)| value.to_owned())
                .collect();
            result.insert(
                key.clone(),
                (matches.len() == 1).then(|| matches[0].clone()),
            );
        }
        Some(result)
    }

    async fn fetch_containers(engine: &EngineClient) -> Result<Vec<ContainerSummary>, DockerError> {
        let client = engine.client().await?;
        Self::fetch_containers_with_client(engine, &client).await
    }

    async fn fetch_networks(
        engine: &EngineClient,
    ) -> Result<Vec<bollard::models::Network>, DockerError> {
        let client = engine.client().await?;
        Self::fetch_networks_with_client(engine, &client).await
    }

    /// Fetch a complete container and network snapshot for every reachable engine.
    pub async fn refresh_topology(
        &self,
    ) -> Result<(Vec<ContainerInfo>, Vec<NetworkInfo>, Vec<EngineStatus>), DockerError> {
        let scope_ids = self.engines.len() > 1;
        let results = join_all(self.engines.iter().map(|engine| async move {
            let result = match engine.client().await {
                Ok(client) => {
                    let (containers, networks) = tokio::join!(
                        Self::fetch_containers_with_client(engine, &client),
                        Self::fetch_networks_with_client(engine, &client),
                    );
                    containers
                        .and_then(|containers| networks.map(|networks| (containers, networks)))
                }
                Err(error) => Err(error.into()),
            };
            (engine, result)
        }))
        .await;

        let mut containers = Vec::new();
        let mut networks = Vec::new();
        let mut hosts = Vec::with_capacity(results.len());
        let mut any_available = false;
        let mut failure = DockerError::NoEnginesReachable;
        for (engine, result) in results {
            let (online, last_successful_refresh) = match result {
                Ok((engine_containers, engine_networks)) => {
                    any_available = true;
                    let last_successful_refresh = self
                        .record_refresh(&engine.id, true)
                        .await
                        .map(format_timestamp);
                    containers.extend(
                        self.project_engine_containers(engine, engine_containers, scope_ids)
                            .await,
                    );
                    networks.extend(
                        engine_networks
                            .into_iter()
                            .map(Self::network_info_from_response)
                            .map(|item| Self::scope_network(item, engine, scope_ids)),
                    );
                    (true, last_successful_refresh)
                }
                Err(error) => {
                    invalidate_health_cache(&engine.health_cache).await;
                    log::warn!(
                        "Docker Engine {} unavailable during topology refresh: {error}",
                        engine.id
                    );
                    failure = error;
                    (
                        false,
                        self.record_refresh(&engine.id, false)
                            .await
                            .map(format_timestamp),
                    )
                }
            };
            hosts.push(EngineStatus {
                id: engine.id.clone(),
                name: engine.name.clone(),
                online,
                lan_address: engine.lan_address.clone(),
                lan_subnets: engine.lan_subnets.clone(),
                last_successful_refresh,
            });
        }
        if any_available {
            Ok((containers, networks, hosts))
        } else {
            Err(failure)
        }
    }

    /// List named volumes on every configured engine without affecting its
    /// container and network availability status.
    pub async fn list_volumes(&self) -> (Vec<VolumeInfo>, bool) {
        let scope_ids = self.engines.len() > 1;
        let results = join_all(self.engines.iter().map(|engine| async move {
            let result = match engine.client().await {
                Ok(client) => Self::data_read(
                    engine,
                    &client,
                    client.list_volumes(None::<ListVolumesOptions>),
                )
                .await
                .map(|response| {
                    let degraded = response.volumes.is_none()
                        || response
                            .warnings
                            .as_ref()
                            .is_some_and(|warnings| !warnings.is_empty());
                    let mut seen = HashSet::new();
                    let volumes = response
                        .volumes
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|volume| !volume.labels.contains_key("com.docker.volume.anonymous"))
                        .filter(|volume| {
                            !volume.name.trim().is_empty() && seen.insert(volume.name.clone())
                        })
                        .map(|volume| VolumeInfo {
                            host_id: Some(engine.id.clone()),
                            id: if scope_ids {
                                format!("{}:{}", engine.id, volume.name)
                            } else {
                                volume.name.clone()
                            },
                            name: volume.name,
                            driver: volume.driver,
                            scope: volume.scope.map(|scope| scope.to_string()),
                        })
                        .collect::<Vec<_>>();
                    (volumes, degraded)
                }),
                Err(error) => Err(error.into()),
            };
            (engine, result)
        }))
        .await;

        let mut volumes = Vec::new();
        let mut degraded = false;
        for (engine, result) in results {
            match result {
                Ok((engine_volumes, warned)) => {
                    degraded |= warned;
                    volumes.extend(engine_volumes);
                }
                Err(error) => {
                    log::warn!(
                        "Named volume inventory unavailable for Docker Engine {}: {error}",
                        engine.id
                    );
                    degraded = true;
                }
            }
        }
        (volumes, degraded)
    }

    async fn fetch_containers_with_client(
        engine: &EngineClient,
        client: &Docker,
    ) -> Result<Vec<ContainerSummary>, DockerError> {
        Self::data_read(
            engine,
            client,
            client.list_containers(Some(ListContainersOptionsBuilder::new().all(true).build())),
        )
        .await
    }

    async fn fetch_networks_with_client(
        engine: &EngineClient,
        client: &Docker,
    ) -> Result<Vec<bollard::models::Network>, DockerError> {
        Self::data_read(
            engine,
            client,
            client.list_networks(Some(ListNetworksOptions::default())),
        )
        .await
    }

    async fn data_read<T>(
        engine: &EngineClient,
        client: &Docker,
        operation: impl Future<Output = Result<T, bollard::errors::Error>>,
    ) -> Result<T, DockerError> {
        if !engine.named {
            return operation.await.map_err(Into::into);
        }
        // Bollard's client timeout ends at response headers, so this deadline also bounds body decoding.
        match tokio::time::timeout(client.timeout().min(ENGINE_REFRESH_TIMEOUT), operation).await {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(bollard::errors::Error::RequestTimeoutError.into()),
        }
    }

    fn scope_container(
        mut item: ContainerInfo,
        engine: &EngineClient,
        scope_ids: bool,
    ) -> ContainerInfo {
        item.host_id = Some(engine.id.clone());
        if scope_ids {
            item.id = format!("{}:{}", engine.id, item.id);
            item.network_mode =
                item.network_mode
                    .take()
                    .map(|mode| match mode.strip_prefix("container:") {
                        Some(parent) => format!("container:{}:{parent}", engine.id),
                        None => mode,
                    });
        }
        for endpoint in item.networks.values_mut() {
            endpoint.network_id = endpoint.network_id.take().map(|id| {
                if scope_ids {
                    format!("{}:{id}", engine.id)
                } else {
                    id
                }
            });
        }
        item
    }

    fn scope_network(mut item: NetworkInfo, engine: &EngineClient, scope_ids: bool) -> NetworkInfo {
        item.host_id = Some(engine.id.clone());
        if scope_ids {
            item.id = format!("{}:{}", engine.id, item.id);
            item.containers = item
                .containers
                .into_iter()
                .map(|id| format!("{}:{id}", engine.id))
                .collect();
        }
        item
    }

    fn container_info_from_summary(c: ContainerSummary) -> ContainerInfo {
        let network_mode = c
            .host_config
            .as_ref()
            .and_then(|config| normalize_optional_string(config.network_mode.clone()));
        let shares_namespace = network_mode
            .as_deref()
            .is_some_and(|mode| mode.starts_with("container:"));
        let labels = c.labels.unwrap_or_default();
        let (application_references, application_reference_errors, application_reference_limit) =
            parse_application_reference_labels(&labels);
        let compose_project = labels
            .get("com.docker.compose.project")
            .cloned()
            .and_then(|value| normalize_optional_string(Some(value)));
        let compose_service = labels
            .get("com.docker.compose.service")
            .cloned()
            .and_then(|value| normalize_optional_string(Some(value)));
        let compose_oneoff = labels
            .get("com.docker.compose.oneoff")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let proxy_labels = allowlisted_traefik_labels(labels);
        ContainerInfo {
            host_id: None,
            id: c.id.unwrap_or_default(),
            name: c
                .names
                .unwrap_or_default()
                .first()
                .cloned()
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_string(),
            image: c.image.unwrap_or_default(),
            compose_project,
            compose_service,
            proxy_labels,
            application_references,
            application_reference_errors,
            application_reference_limit,
            compose_oneoff,
            status: c.status.unwrap_or_default(),
            state: normalize_optional_string(c.state.map(|state| state.to_string())),
            health: None,
            network_mode,
            created: c.created.unwrap_or_default(),
            ports: if shares_namespace {
                Vec::new()
            } else {
                c.ports
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| PortInfo {
                        private: p.private_port,
                        public: p.public_port,
                        protocol: Self::port_protocol_to_string(p.typ).into(),
                        host_ip: normalize_optional_string(p.ip),
                    })
                    .collect()
            },
            networks: if shares_namespace {
                HashMap::new()
            } else {
                c.network_settings
                    .and_then(|ns| ns.networks)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(name, settings)| {
                        let ip_address = settings.ip_address;
                        (
                            name,
                            ContainerNetworkInfo {
                                network_id: normalize_optional_string(settings.network_id),
                                ipv4_address: normalize_optional_string(ip_address.clone()),
                                ipv6_address: normalize_optional_string(
                                    settings.global_ipv6_address,
                                ),
                                ip_address,
                                mac_address: settings.mac_address,
                            },
                        )
                    })
                    .collect()
            },
            mounts: c
                .mounts
                .unwrap_or_default()
                .into_iter()
                .filter_map(|mount| {
                    let kind = mount.typ.map(|kind| kind.to_string())?;
                    let destination = normalize_optional_string(mount.destination)?;
                    Some(MountInfo {
                        kind,
                        name: normalize_optional_string(mount.name),
                        destination,
                        read_only: mount.rw.map(|rw| !rw),
                    })
                })
                .collect(),
        }
    }

    /// List all Docker networks with subnet information and attached containers.
    pub async fn list_networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
        let scope_ids = self.engines.len() > 1;
        let mut all = Vec::new();
        let mut available = false;
        let mut failure = DockerError::NoEnginesReachable;
        for (engine, result) in join_all(
            self.engines
                .iter()
                .map(|engine| async move { (engine, Self::fetch_networks(engine).await) }),
        )
        .await
        {
            match result {
                Ok(items) => {
                    available = true;
                    all.extend(
                        items
                            .into_iter()
                            .map(Self::network_info_from_response)
                            .map(|item| Self::scope_network(item, engine, scope_ids)),
                    );
                }
                Err(error) => {
                    log::warn!(
                        "Docker Engine {} unavailable during network refresh: {error}",
                        engine.id
                    );
                    failure = error;
                }
            }
        }
        if available { Ok(all) } else { Err(failure) }
    }

    async fn record_refresh(&self, id: &str, succeeded: bool) -> Option<time::OffsetDateTime> {
        let mut timestamps = self.last_successful_refresh.lock().await;
        if succeeded {
            let refreshed_at = time::OffsetDateTime::now_utc();
            if timestamps
                .get(id)
                .is_none_or(|previous| refreshed_at > *previous)
            {
                timestamps.insert(id.to_owned(), refreshed_at);
            }
        }
        timestamps.get(id).copied()
    }

    fn network_info_from_response(n: bollard::models::Network) -> NetworkInfo {
        let ipam_configs = n
            .ipam
            .as_ref()
            .and_then(|ipam| ipam.config.as_ref())
            .map(|configs| {
                configs
                    .iter()
                    .map(|config| IpamConfigInfo {
                        subnet: normalize_optional_string(config.subnet.clone()),
                        gateway: normalize_optional_string(config.gateway.clone()),
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|configs| !configs.is_empty());

        NetworkInfo {
            id: n.id.unwrap_or_default(),
            name: n.name.unwrap_or_default(),
            driver: n.driver.unwrap_or_default(),
            scope: n.scope.unwrap_or_default(),
            subnet: n.ipam.and_then(|ipam| {
                ipam.config
                    .and_then(|configs| configs.into_iter().next().and_then(|c| c.subnet))
            }),
            ipam_configs,
            internal: n.internal.unwrap_or(false),
            containers: n.containers.unwrap_or_default().into_keys().collect(),
            host_id: None,
        }
    }
}

fn allowlisted_traefik_labels(labels: HashMap<String, String>) -> HashMap<String, String> {
    let mut projected = HashMap::new();
    for (key, value) in labels {
        let normalized = key.to_ascii_lowercase();
        let allowed = normalized == "traefik.enable"
            || normalized == "traefik.docker.network"
            || ["traefik.http.routers.", "traefik.tcp.routers."]
                .iter()
                .any(|prefix| {
                    normalized.strip_prefix(prefix).is_some_and(|tail| {
                        tail.split_once('.').is_some_and(|(name, field)| {
                            !name.is_empty() && matches!(field, "rule" | "service" | "tls")
                        })
                    })
                })
            || ["traefik.http.services.", "traefik.tcp.services."]
                .iter()
                .any(|prefix| {
                    normalized.strip_prefix(prefix).is_some_and(|tail| {
                        tail.split_once(".loadbalancer.server.")
                            .is_some_and(|(name, field)| {
                                !name.is_empty() && matches!(field, "port" | "scheme" | "url")
                            })
                    })
                });
        if !allowed {
            continue;
        }
        if projected.insert(normalized.clone(), value).is_some() {
            projected.insert(normalized, "__ambiguous_case_alias__".into());
        }
    }
    projected
}

/// A port mapping exposed by a container.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PortInfo {
    /// Container-side port number.
    pub private: u16,
    /// Host-side port number, or `null` when Docker reports no host binding.
    ///
    /// This is Docker list-endpoint metadata. Only running or paused containers
    /// should be interpreted as currently publishing the port.
    pub public: Option<u16>,
    /// Transport protocol (tcp, udp, or sctp).
    pub protocol: String,
    /// Host IP address that the container port is mapped to, if reported.
    pub host_ip: Option<String>,
}

/// Current configured engine status and its host network metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStatus {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub lan_address: Option<String>,
    pub lan_subnets: Vec<String>,
    pub last_successful_refresh: Option<String>,
}

fn format_timestamp(timestamp: time::OffsetDateTime) -> String {
    timestamp
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Network attachment details for a container.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ContainerNetworkInfo {
    /// Full Docker network ID reported by the container summary, if present.
    pub network_id: Option<String>,
    /// Docker-reported IPv4 address for this attachment, if present.
    pub ipv4_address: Option<String>,
    /// Docker-reported global IPv6 address for this attachment, if present.
    pub ipv6_address: Option<String>,
    /// Legacy IPv4/IPv6 address field retained for existing clients.
    pub ip_address: Option<String>,
    /// MAC address of the container's interface on this network.
    pub mac_address: Option<String>,
}

/// Validated, credential-free application reference label value.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplicationReferenceDeclaration {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) network: Option<String>,
    pub(crate) target_container: Option<String>,
}

fn parse_application_reference_labels(
    labels: &HashMap<String, String>,
) -> (
    Vec<(String, ApplicationReferenceDeclaration)>,
    Vec<Option<String>>,
    bool,
) {
    let mut declarations = Vec::new();
    let mut errors = Vec::new();
    let mut limit = false;
    let mut entries: Vec<_> = labels
        .iter()
        .filter_map(|(key, value)| {
            key.strip_prefix("docker-web.reference.")
                .map(|id| (id, value))
        })
        .collect();
    entries.sort_by_key(|entry| entry.0);
    for (id, raw) in entries {
        if declarations.len() >= 16 {
            limit = true;
            continue;
        }
        let valid_id = (1..=64).contains(&id.len())
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if !valid_id || raw.len() > 512 {
            if errors.len() < 16 {
                errors.push(valid_id.then(|| id.to_owned()));
            } else {
                limit = true;
            }
            continue;
        }
        let Ok(declaration) = serde_json::from_str::<ApplicationReferenceDeclaration>(raw) else {
            if errors.len() < 16 {
                errors.push(Some(id.to_owned()));
            } else {
                limit = true;
            }
            continue;
        };
        if declaration.port == 0
            || declaration.network.as_ref().is_some_and(|v| v.is_empty())
            || declaration
                .target_container
                .as_ref()
                .is_some_and(|v| v.is_empty())
        {
            if errors.len() < 16 {
                errors.push(Some(id.to_owned()));
            } else {
                limit = true;
            }
            continue;
        }
        let host_ok = declaration.host.len() <= 253
            && !declaration.host.is_empty()
            && (declaration.host.parse::<std::net::IpAddr>().is_ok()
                || (declaration.host.is_ascii()
                    && declaration.host.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                            && label.as_bytes()[0].is_ascii_alphanumeric()
                            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    })));
        let literal_ip = declaration.host.parse::<std::net::IpAddr>().is_ok();
        if !host_ok
            || (literal_ip && declaration.target_container.is_some())
            || (!literal_ip && declaration.network.is_none())
        {
            if errors.len() < 16 {
                errors.push(Some(id.to_owned()));
            } else {
                limit = true;
            }
            continue;
        }
        declarations.push((id.to_owned(), declaration));
    }
    (declarations, errors, limit)
}

/// A Docker container with its metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ContainerInfo {
    /// Stable configured Docker Engine ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub id: String,
    pub name: String,
    pub image: String,
    /// Docker Compose project label, when the container belongs to a Compose project.
    pub compose_project: Option<String>,
    /// Docker Compose service label, when the container belongs to a Compose service.
    pub compose_service: Option<String>,
    /// Allowlisted Traefik Docker-provider labels, never serialized to clients.
    #[serde(skip)]
    pub(crate) proxy_labels: HashMap<String, String>,
    /// Validated declarations, retained without raw label values.
    #[serde(skip)]
    pub(crate) application_references: Vec<(String, ApplicationReferenceDeclaration)>,
    /// Invalid declaration IDs that passed ID validation, or `None` for invalid IDs.
    #[serde(skip)]
    pub(crate) application_reference_errors: Vec<Option<String>>,
    #[serde(skip)]
    pub(crate) application_reference_limit: bool,
    /// Whether Compose marked this container as a one-off `compose run` container.
    pub compose_oneoff: bool,
    /// Human-readable Docker status string.
    pub status: String,
    /// Docker container state (for example `running`, `paused`, `exited`).
    ///
    /// `null` when Docker omits the state or reports an empty string.
    pub state: Option<String>,
    /// Sanitized Docker health-check state, when health could be collected.
    pub health: Option<ContainerHealth>,
    /// Docker HostConfig.NetworkMode from the container list response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<String>,
    pub created: i64,
    pub ports: Vec<PortInfo>,
    /// Map of network name to attachment details.
    pub networks: HashMap<String, ContainerNetworkInfo>,
    /// Mount metadata with private host source paths omitted.
    pub mounts: Vec<MountInfo>,
}

/// Safe mount metadata returned by Docker's container list endpoint.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MountInfo {
    pub kind: String,
    pub name: Option<String>,
    pub destination: String,
    pub read_only: Option<bool>,
}

/// Named volume metadata from Docker's volume list endpoint.
#[derive(Debug, Clone, serde::Serialize)]
pub struct VolumeInfo {
    pub host_id: Option<String>,
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: Option<String>,
}

impl ContainerInfo {
    /// Whether this container is eligible to appear in topology edges.
    pub(crate) fn is_edge_eligible(&self) -> bool {
        matches!(
            self.state.as_deref(),
            Some("running" | "paused" | "restarting")
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bollard::models::{
        ContainerSummaryNetworkSettings, ContainerSummaryStateEnum, EndpointSettings, Ipam,
        IpamConfig, Network, Port,
    };

    use super::*;

    fn summary(state: Option<&str>) -> ContainerSummary {
        ContainerSummary {
            id: Some("container-id".to_string()),
            names: Some(vec!["/fixture".to_string()]),
            image: Some("nginx:latest".to_string()),
            created: Some(1_700_000_000),
            state: state.map(|state| state.parse().expect("valid Docker container state")),
            status: Some("Exited (0) 2 minutes ago".to_string()),
            ..Default::default()
        }
    }

    fn network_with_ipam(configs: Option<Vec<IpamConfig>>) -> Network {
        Network {
            id: Some("network-id".to_string()),
            name: Some("fixture-net".to_string()),
            driver: Some("bridge".to_string()),
            scope: Some("local".to_string()),
            internal: Some(false),
            ipam: Some(Ipam {
                config: configs,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn container_summary_maps_state_and_edge_eligibility() {
        for state in ["running", "paused", "restarting"] {
            let info = DockerClient::container_info_from_summary(summary(Some(state)));
            assert_eq!(info.state.as_deref(), Some(state));
            assert!(
                info.is_edge_eligible(),
                "state {state:?} should be edge eligible"
            );
        }

        for state in ["exited", "created", "dead", "removing"] {
            let info = DockerClient::container_info_from_summary(summary(Some(state)));
            assert_eq!(info.state.as_deref(), Some(state));
            assert!(
                !info.is_edge_eligible(),
                "state {state:?} should not be edge eligible"
            );
        }

        let missing_state = DockerClient::container_info_from_summary(summary(None));
        assert_eq!(missing_state.state, None);
        assert!(!missing_state.is_edge_eligible());

        let empty_summary = ContainerSummary {
            state: Some(ContainerSummaryStateEnum::EMPTY),
            ..summary(None)
        };
        let empty_state = DockerClient::container_info_from_summary(empty_summary);
        assert_eq!(empty_state.state, None);
        assert!(!empty_state.is_edge_eligible());
    }

    #[test]
    fn inactive_summary_preserves_metadata_without_serializing_eligibility() {
        let mut inactive = summary(Some("exited"));
        inactive.ports = Some(vec![Port {
            ip: Some("0.0.0.0".to_string()),
            private_port: 8080,
            public_port: Some(18080),
            typ: Some(PortTypeEnum::TCP),
        }]);
        inactive.network_settings = Some(ContainerSummaryNetworkSettings {
            networks: Some(HashMap::from([(
                "fixture-net".to_string(),
                EndpointSettings {
                    network_id: Some("network-id".to_string()),
                    ip_address: Some("172.30.0.2".to_string()),
                    global_ipv6_address: Some("fd00::2".to_string()),
                    mac_address: Some("02:42:ac:1e:00:02".to_string()),
                    ..Default::default()
                },
            )])),
        });

        let info = DockerClient::container_info_from_summary(inactive);

        assert_eq!(info.id, "container-id");
        assert_eq!(info.name, "fixture");
        assert_eq!(info.image, "nginx:latest");
        assert_eq!(info.status, "Exited (0) 2 minutes ago");
        assert_eq!(info.state.as_deref(), Some("exited"));
        assert_eq!(info.created, 1_700_000_000);
        assert!(!info.is_edge_eligible());
        assert_eq!(info.ports.len(), 1);
        assert_eq!(info.ports[0].private, 8080);
        assert_eq!(info.ports[0].public, Some(18080));
        assert_eq!(info.ports[0].protocol, "tcp");
        assert_eq!(info.ports[0].host_ip.as_deref(), Some("0.0.0.0"));
        let attachment = info
            .networks
            .get("fixture-net")
            .expect("network attachment is preserved");
        assert_eq!(attachment.network_id.as_deref(), Some("network-id"));
        assert_eq!(attachment.ipv4_address.as_deref(), Some("172.30.0.2"));
        assert_eq!(attachment.ipv6_address.as_deref(), Some("fd00::2"));
        assert_eq!(attachment.ip_address.as_deref(), Some("172.30.0.2"));
        assert_eq!(attachment.mac_address.as_deref(), Some("02:42:ac:1e:00:02"));

        let json = serde_json::to_value(&info).expect("container info serializes");
        assert_eq!(json["status"], "Exited (0) 2 minutes ago");
        assert_eq!(json["state"], "exited");
        assert_eq!(json["networks"]["fixture-net"]["network_id"], "network-id");
        assert_eq!(
            json["networks"]["fixture-net"]["ipv4_address"],
            "172.30.0.2"
        );
        assert_eq!(json["networks"]["fixture-net"]["ipv6_address"], "fd00::2");
        assert_eq!(json["networks"]["fixture-net"]["ip_address"], "172.30.0.2");
        assert_eq!(
            json["networks"]["fixture-net"]["mac_address"],
            "02:42:ac:1e:00:02"
        );
        assert_eq!(json["ports"][0]["host_ip"], "0.0.0.0");
        assert!(
            json.get("edge_eligible").is_none(),
            "private eligibility must not be serialized: {json}"
        );
    }

    #[test]
    fn blank_new_nullable_strings_serialize_as_null_and_legacy_ip_is_retained() {
        let mut summary = summary(Some("running"));
        summary.ports = Some(vec![Port {
            ip: Some("   ".to_string()),
            private_port: 8080,
            public_port: None,
            typ: Some(PortTypeEnum::UDP),
        }]);
        summary.network_settings = Some(ContainerSummaryNetworkSettings {
            networks: Some(HashMap::from([(
                "fixture-net".to_string(),
                EndpointSettings {
                    network_id: Some("".to_string()),
                    ip_address: Some("".to_string()),
                    global_ipv6_address: Some("   ".to_string()),
                    mac_address: Some("".to_string()),
                    ..Default::default()
                },
            )])),
        });

        let info = DockerClient::container_info_from_summary(summary);
        let attachment = &info.networks["fixture-net"];
        assert_eq!(attachment.network_id, None);
        assert_eq!(attachment.ipv4_address, None);
        assert_eq!(attachment.ipv6_address, None);
        assert_eq!(attachment.ip_address.as_deref(), Some(""));
        assert_eq!(info.ports[0].host_ip, None);

        let json = serde_json::to_value(&info).expect("container info serializes");
        assert!(json["state"].is_string());
        assert!(json["networks"]["fixture-net"]["network_id"].is_null());
        assert!(json["networks"]["fixture-net"]["ipv4_address"].is_null());
        assert!(json["networks"]["fixture-net"]["ipv6_address"].is_null());
        assert_eq!(json["networks"]["fixture-net"]["ip_address"], "");
        assert!(json["ports"][0]["host_ip"].is_null());
        assert!(json["ports"][0]["public"].is_null());
    }

    #[test]
    fn each_reported_port_binding_is_preserved() {
        let mut published = summary(Some("running"));
        published.ports = Some(vec![
            Port {
                ip: Some("127.0.0.1".to_string()),
                private_port: 8080,
                public_port: Some(18080),
                typ: Some(PortTypeEnum::TCP),
            },
            Port {
                ip: Some("::1".to_string()),
                private_port: 8080,
                public_port: Some(18081),
                typ: Some(PortTypeEnum::TCP),
            },
            Port {
                ip: None,
                private_port: 5353,
                public_port: None,
                typ: Some(PortTypeEnum::UDP),
            },
        ]);

        let info = DockerClient::container_info_from_summary(published);
        assert_eq!(info.ports.len(), 3);
        assert_eq!(
            info.ports
                .iter()
                .filter(|port| port.private == 8080)
                .count(),
            2,
            "both host bindings must remain visible"
        );
        assert_eq!(info.ports[0].host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(info.ports[1].host_ip.as_deref(), Some("::1"));
        assert_eq!(info.ports[2].public, None);
        assert_eq!(info.ports[2].host_ip, None);
    }

    #[test]
    fn network_summary_maps_ordered_ipam_configs_and_legacy_subnet() {
        let info = DockerClient::network_info_from_response(network_with_ipam(Some(vec![
            IpamConfig {
                subnet: Some("172.30.0.0/16".to_string()),
                gateway: Some("172.30.0.1".to_string()),
                ..Default::default()
            },
            IpamConfig {
                subnet: Some("fd00::/64".to_string()),
                gateway: Some("fd00::1".to_string()),
                ..Default::default()
            },
        ])));

        assert_eq!(info.id, "network-id");
        assert_eq!(info.name, "fixture-net");
        assert_eq!(info.subnet.as_deref(), Some("172.30.0.0/16"));
        let configs = info.ipam_configs.as_ref().expect("IPAM configs present");
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].subnet.as_deref(), Some("172.30.0.0/16"));
        assert_eq!(configs[0].gateway.as_deref(), Some("172.30.0.1"));
        assert_eq!(configs[1].subnet.as_deref(), Some("fd00::/64"));
        assert_eq!(configs[1].gateway.as_deref(), Some("fd00::1"));

        let json = serde_json::to_value(&info).expect("network info serializes");
        assert_eq!(json["subnet"], "172.30.0.0/16");
        assert_eq!(json["ipam_configs"][0]["subnet"], "172.30.0.0/16");
        assert_eq!(json["ipam_configs"][0]["gateway"], "172.30.0.1");
        assert_eq!(json["ipam_configs"][1]["subnet"], "fd00::/64");
        assert_eq!(json["ipam_configs"][1]["gateway"], "fd00::1");
    }

    #[test]
    fn absent_or_empty_network_ipam_maps_to_null_configs() {
        for network in [
            Network {
                ipam: None,
                ..network_with_ipam(None)
            },
            network_with_ipam(Some(Vec::new())),
        ] {
            let info = DockerClient::network_info_from_response(network);
            assert!(info.ipam_configs.is_none());
            let json = serde_json::to_value(&info).expect("network info serializes");
            assert!(json["ipam_configs"].is_null());
        }
    }

    #[test]
    fn blank_network_ipam_values_normalize_to_null() {
        let info =
            DockerClient::network_info_from_response(network_with_ipam(Some(vec![IpamConfig {
                subnet: Some("   ".to_string()),
                gateway: Some("".to_string()),
                ..Default::default()
            }])));
        let configs = info.ipam_configs.as_ref().expect("IPAM configs present");
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].subnet, None);
        assert_eq!(configs[0].gateway, None);

        let json = serde_json::to_value(&info).expect("network info serializes");
        assert!(json["ipam_configs"][0]["subnet"].is_null());
        assert!(json["ipam_configs"][0]["gateway"].is_null());
    }

    #[test]
    fn valid_container_id_full_lowercase_hex_accepts_valid_and_rejects_invalid() {
        // GIVEN full IDs that differ only in length, case, or alphabet.
        let valid = "0123456789abcdef".repeat(4);
        let invalid = [
            String::new(),
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            format!("{}g", "a".repeat(63)),
        ];

        // WHEN each candidate is validated.
        // THEN only the 64-character lowercase hex value is accepted.
        assert!(valid_container_id(&valid));
        for candidate in invalid {
            assert!(
                !valid_container_id(&candidate),
                "expected invalid container id: {candidate:?}"
            );
        }
    }

    fn docker_status(status_code: u16, message: &str) -> bollard::errors::Error {
        bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: message.to_owned(),
        }
    }

    #[test]
    fn map_logs_error_docker_statuses_map_to_typed_variants() {
        // GIVEN Docker responses for missing containers, unsupported drivers, and rate limits.
        // WHEN each response is mapped to a DockerError.
        // THEN the dedicated variants are selected without exposing daemon text.
        assert!(matches!(
            map_logs_error(docker_status(404, "page not found")),
            DockerError::ContainerNotFound
        ));
        assert!(matches!(
            map_logs_error(docker_status(400, "No such container: deadbeef")),
            DockerError::ContainerNotFound
        ));
        assert!(matches!(
            map_logs_error(docker_status(
                500,
                "configured logging driver does not support reading"
            )),
            DockerError::LogsUnsupported
        ));
        assert!(matches!(
            map_logs_error(docker_status(501, "not implemented")),
            DockerError::LogsUnsupported
        ));
        assert!(matches!(
            map_logs_error(docker_status(429, "too many requests")),
            DockerError::RateLimited
        ));
    }

    #[test]
    fn map_logs_error_unrelated_failure_stays_connection_error() {
        // GIVEN an unrelated Docker server failure.
        let error = docker_status(503, "service unavailable");

        // WHEN the response is mapped to a DockerError.
        let mapped = map_logs_error(error);

        // THEN it remains the generic connection error variant.
        assert!(matches!(mapped, DockerError::ConnectionError(_)));
    }

    #[test]
    fn health_events_ignore_untracked_container_ids() {
        // GIVEN a health cache with no active inspection and one tracked inspection
        let mut cache = HealthCache::default();
        cache.revisions.insert("tracked".into(), 4);
        cache.entries.insert(
            "tracked".into(),
            (
                InspectedContainer {
                    health: ContainerHealth::Healthy,
                    started_at: None,
                    host_exposed_ports: Vec::new(),
                },
                Instant::now(),
            ),
        );

        // WHEN an event arrives for an untracked ID and then the tracked ID
        invalidate_tracked_health_entry(&mut cache, "untracked");
        assert_eq!(cache.revisions.len(), 1);
        assert!(!cache.invalidated.contains("untracked"));
        invalidate_tracked_health_entry(&mut cache, "tracked");

        // THEN only the active inspection is invalidated and its revision advances
        assert_eq!(cache.revisions.get("tracked"), Some(&5));
        assert!(cache.entries.is_empty());
        assert!(cache.invalidated.contains("tracked"));
    }
}

/// One Docker network IPAM configuration entry.
#[derive(Debug, Clone, serde::Serialize)]
pub struct IpamConfigInfo {
    /// Subnet CIDR reported by Docker, if present.
    pub subnet: Option<String>,
    /// Gateway address reported by Docker, if present.
    pub gateway: Option<String>,
}

/// A Docker network with its configuration and member containers.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NetworkInfo {
    /// Stable configured Docker Engine ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    /// Legacy primary subnet CIDR (the first IPAM config's subnet), if reported.
    pub subnet: Option<String>,
    /// Ordered Docker IPAM configurations, or `null` when Docker reports none.
    pub ipam_configs: Option<Vec<IpamConfigInfo>>,
    /// Whether the network is internal-only.
    pub internal: bool,
    /// IDs of containers attached to this network.
    ///
    /// Note: `list_networks()` does not populate this field because Docker's
    /// `/networks` endpoint requires `verbose=true` to return container
    /// memberships. In v0.1, the topology endpoint derives edges from
    /// container-side network data instead.
    pub containers: Vec<String>,
}
