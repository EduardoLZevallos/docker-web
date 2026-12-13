use std::collections::{HashMap, HashSet};

use bollard::models::{ContainerSummary, PortTypeEnum};
use bollard::query_parameters::{
    ListContainersOptionsBuilder, ListNetworksOptions, ListVolumesOptions,
};
use bollard::{ClientVersion, Docker};
use serde::Serialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{Mutex, broadcast};

use crate::config::Config;

/// Errors that can occur when interacting with the Docker daemon.
#[derive(Debug, Error)]
pub enum DockerError {
    /// The Docker event transport could not be initialized.
    #[error("Failed to initialize Docker event transport: {0}")]
    EventTransport(#[from] reqwest::Error),
    /// The Docker daemon is unreachable or the connection was lost.
    #[error("Failed to connect to Docker daemon: {0}")]
    ConnectionError(#[from] bollard::errors::Error),
}

/// Client for querying the local Docker daemon via its Unix socket.
#[derive(Clone)]
pub struct DockerClient {
    client: Docker,
    events: Arc<broadcast::Sender<TopologyEvent>>,
    events_http: Option<reqwest::Client>,
    metrics_http: Option<reqwest::Client>,
    metrics_cache: Arc<Mutex<MetricsCache>>,
    health_cache: Arc<Mutex<HealthCache>>,
    health_collector: Arc<Mutex<()>>,
}

const METRICS_TIMEOUT: Duration = Duration::from_millis(2500);
const METRICS_STALE_TTL: Duration = Duration::from_secs(30);
const METRICS_BODY_LIMIT: usize = 1024 * 1024;
static METRICS_PERMITS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

#[derive(Default)]
struct MetricsCache {
    entries: HashMap<String, (ContainerMetrics, Instant)>,
    revisions: HashMap<String, u64>,
    epoch: u64,
}

/// Status and sanitized values for one selected container's latest stats sample.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerMetrics {
    pub engine_id: &'static str,
    pub container_id: String,
    pub status: &'static str,
    pub sampled_at: Option<String>,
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

fn metrics_from_stats(id: &str, stats: SafeStatsResponse) -> ContainerMetrics {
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
    let age_ms = sampled_at
        .as_deref()
        .and_then(|value| {
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
        })
        .and_then(|sampled| {
            u128::try_from((time::OffsetDateTime::now_utc() - sampled).whole_milliseconds()).ok()
        });
    ContainerMetrics {
        engine_id: "default",
        container_id: id.to_string(),
        status: "available",
        sampled_at,
        age_ms,
        cpu_percent,
        memory_used_bytes,
        memory_limit_bytes,
        network_rx_bytes,
        network_tx_bytes,
    }
}

fn unavailable_metrics(id: &str, status: &'static str) -> ContainerMetrics {
    ContainerMetrics {
        engine_id: "default",
        container_id: id.to_string(),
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

async fn bounded_response(response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len().checked_add(chunk.len())? > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

const HEALTH_COLLECTION_BUDGET: usize = 2;
const HEALTH_COLLECTION_INTERVAL: Duration = Duration::from_secs(1);
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(120);
const HEALTH_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const HEALTH_INSPECT_TIMEOUT: Duration = Duration::from_millis(600);

#[derive(Default)]
struct HealthCache {
    entries: HashMap<String, (ContainerHealth, Instant)>,
    lifecycle_started_at: HashMap<String, String>,
    host_exposed_ports: HashMap<String, Vec<(u16, String)>>,
    revisions: HashMap<String, u64>,
    last_collection: Option<Instant>,
    invalidated: HashSet<String>,
    epoch: u64,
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

/// Sanitized topology invalidation emitted from the Docker engine.
#[derive(Debug, Clone, Serialize)]
pub struct TopologyEvent {
    pub engine_id: String,
    pub kind: &'static str,
    pub resource_id: Option<String>,
    pub reconcile: bool,
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn valid_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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
    let configured = config.healthcheck.as_ref();
    let Some(check) = configured else {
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
        Some("none") => ContainerHealth::ConfiguredMissing,
        _ => ContainerHealth::ConfiguredMissing,
    }
}

fn sanitized_event(message: bollard::models::EventMessage) -> Option<TopologyEvent> {
    let action = message.action.as_deref()?;
    let (kind, allowed) = match message.typ? {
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
    if !allowed && !health {
        return None;
    }
    let id = message.actor.and_then(|actor| actor.id).filter(|id| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    });
    if health && id.is_none() {
        return None;
    }
    Some(TopologyEvent {
        engine_id: "default".into(),
        kind: if health { "health_status" } else { kind },
        resource_id: id,
        reconcile: false,
    })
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
        let client = Docker::connect_with_socket(
            &config.docker_socket_path,
            config.docker_timeout_seconds,
            &ClientVersion {
                major_version: 1,
                minor_version: 44,
            },
        )?;
        let (events, _) = broadcast::channel(32);
        let health_cache = Arc::new(Mutex::new(HealthCache::default()));
        let health_collector = Arc::new(Mutex::new(()));
        #[cfg(unix)]
        let events_http = Some(
            reqwest::Client::builder()
                .unix_socket(
                    config
                        .docker_socket_path
                        .strip_prefix("unix://")
                        .unwrap_or(&config.docker_socket_path),
                )
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        );
        #[cfg(windows)]
        let events_http = {
            let pipe = config
                .docker_socket_path
                .strip_prefix("npipe://")
                .unwrap_or(&config.docker_socket_path)
                .replace('/', "\\");
            Some(
                reqwest::Client::builder()
                    .windows_named_pipe(pipe)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
            )
        };
        #[cfg(not(any(unix, windows)))]
        let events_http = None;
        #[cfg(unix)]
        let metrics_http = Some(
            reqwest::Client::builder()
                .unix_socket(
                    config
                        .docker_socket_path
                        .strip_prefix("unix://")
                        .unwrap_or(&config.docker_socket_path),
                )
                .redirect(reqwest::redirect::Policy::none())
                .timeout(METRICS_TIMEOUT)
                .build()?,
        );
        #[cfg(windows)]
        let metrics_http = {
            let pipe = config
                .docker_socket_path
                .strip_prefix("npipe://")
                .unwrap_or(&config.docker_socket_path)
                .replace('/', "\\");
            Some(
                reqwest::Client::builder()
                    .windows_named_pipe(pipe)
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(METRICS_TIMEOUT)
                    .build()?,
            )
        };
        #[cfg(not(any(unix, windows)))]
        let metrics_http = None;
        Ok(DockerClient {
            client,
            events: Arc::new(events),
            events_http,
            metrics_http,
            metrics_cache: Arc::new(Mutex::new(MetricsCache::default())),
            health_cache,
            health_collector,
        })
    }

    /// Read one bounded, sanitized Docker stats sample for a full container ID.
    pub async fn container_metrics(&self, id: &str) -> ContainerMetrics {
        if !valid_container_id(id) {
            return unavailable_metrics(id, "unavailable");
        }
        let permits = METRICS_PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)));
        let Ok(_permit) = permits.clone().try_acquire_owned() else {
            return self.stale_or_unavailable(id).await;
        };
        let Some(http) = self.metrics_http.as_ref() else {
            return unavailable_metrics(id, "unavailable");
        };
        let (revision, epoch) = {
            let mut cache = self.metrics_cache.lock().await;
            if cache.revisions.len() >= 512 && !cache.revisions.contains_key(id) {
                cache.revisions.clear();
                cache.epoch = cache.epoch.wrapping_add(1);
                cache.entries.clear();
            }
            let revision = *cache.revisions.entry(id.to_string()).or_default();
            (revision, cache.epoch)
        };
        let sample = tokio::time::timeout(METRICS_TIMEOUT, async {
            let stats_url =
                format!("http://localhost/v1.44/containers/{id}/stats?stream=false&one-shot=false");
            let response = http.get(stats_url).send().await.ok()?;
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                || response.status().is_server_error()
            {
                return None;
            }
            if !response.status().is_success() {
                return Some(Err("unavailable".to_string()));
            }
            let body = bounded_response(response, METRICS_BODY_LIMIT).await?;
            let stats: SafeStatsResponse = serde_json::from_slice(&body).ok()?;
            if stats.id.as_deref() != Some(id) {
                return Some(Err("unavailable".to_string()));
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
                return Some(Err("stopped".to_string()));
            }
            let preread = stats.preread.as_deref().and_then(|value| {
                time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                    .ok()
            });
            let stats = if preread.is_none_or(|preread| {
                preread.year() <= 1 || read.is_none_or(|read| read <= preread)
            }) {
                SafeStatsResponse {
                    precpu_stats: None,
                    ..stats
                }
            } else {
                stats
            };
            let metrics = metrics_from_stats(id, stats);
            if metrics.sampled_at.is_none() || metrics.age_ms.is_none() {
                return Some(Err("unavailable".to_string()));
            }
            if metrics
                .age_ms
                .is_some_and(|age| age > METRICS_STALE_TTL.as_millis())
            {
                return Some(Err("unavailable".to_string()));
            }
            Some(Ok(metrics))
        })
        .await;
        match sample {
            Ok(Some(Ok(metrics))) => {
                let mut cache = self.metrics_cache.lock().await;
                if cache.revisions.get(id).copied().unwrap_or_default() != revision
                    || cache.epoch != epoch
                {
                    return unavailable_metrics(id, "unavailable");
                }
                cache
                    .entries
                    .retain(|_, (_, received)| received.elapsed() <= METRICS_STALE_TTL);
                if cache.entries.len() >= 128
                    && !cache.entries.contains_key(id)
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
                    .insert(id.to_string(), (metrics.clone(), Instant::now()));
                metrics
            }
            Ok(Some(Err(state))) => {
                self.metrics_cache.lock().await.entries.remove(id);
                unavailable_metrics(
                    id,
                    if state == "stopped" {
                        "stopped"
                    } else {
                        "unavailable"
                    },
                )
            }
            _ => self.stale_or_unavailable(id).await,
        }
    }

    async fn stale_or_unavailable(&self, id: &str) -> ContainerMetrics {
        let mut cache = self.metrics_cache.lock().await;
        match cache.entries.get(id) {
            Some((sample, received))
                if sample
                    .age_ms
                    .unwrap_or(u128::MAX)
                    .saturating_add(received.elapsed().as_millis())
                    <= METRICS_STALE_TTL.as_millis() =>
            {
                let mut stale = sample.clone();
                stale.status = "stale";
                stale.age_ms = sample
                    .age_ms
                    .map(|age| age.saturating_add(received.elapsed().as_millis()));
                stale
            }
            _ => {
                cache.entries.remove(id);
                unavailable_metrics(id, "unavailable")
            }
        }
    }

    /// Subscribe to sanitized topology invalidations.
    pub fn subscribe_events(&self) -> broadcast::Receiver<TopologyEvent> {
        self.events.subscribe()
    }

    /// Run the event watcher until the service shutdown signal is raised.
    pub fn start_event_watcher_with_shutdown(
        &self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let Some(http) = self.events_http.clone() else {
            return;
        };
        let events = self.events.clone();
        let health_cache = self.health_cache.clone();
        let metrics_cache = self.metrics_cache.clone();
        tokio::spawn(async move {
            let mut backoff = std::time::Duration::from_secs(1);
            let filters = r#"{"type":["container","network","volume"]}"#;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let request = http
                    .get("http://localhost/v1.44/events")
                    .query(&[("filters", filters)])
                    .send();
                let response = tokio::select! {
                    _ = shutdown.changed() => { if *shutdown.borrow() { return; } continue; },
                    response = tokio::time::timeout(std::time::Duration::from_secs(5), request) => match response {
                        Ok(Ok(response)) if response.status().is_success() => Some(response),
                        Ok(Ok(response)) => { log::warn!("Docker event endpoint returned {}", response.status()); None },
                        Ok(Err(error)) => { log::warn!("Docker event stream failed: {error}"); None },
                        Err(_) => { log::warn!("Docker event stream handshake timed out"); None },
                    }
                };
                let Some(response) = response else {
                    {
                        let mut cache = health_cache.lock().await;
                        cache.lifecycle_started_at.clear();
                        cache.host_exposed_ports.clear();
                        cache.epoch = cache.epoch.wrapping_add(1);
                    }
                    tokio::select! { _ = shutdown.changed() => { if *shutdown.borrow() { return; } }, _ = tokio::time::sleep(backoff) => {} }
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                    continue;
                };
                {
                    let mut cache = metrics_cache.lock().await;
                    cache.epoch = cache.epoch.wrapping_add(1);
                    cache.revisions.clear();
                    cache.entries.clear();
                }
                {
                    let mut cache = health_cache.lock().await;
                    cache.epoch = cache.epoch.wrapping_add(1);
                    cache.entries.clear();
                    cache.lifecycle_started_at.clear();
                    cache.host_exposed_ports.clear();
                    cache.invalidated.clear();
                }
                let _ = events.send(TopologyEvent {
                    engine_id: "default".into(),
                    kind: "reconcile",
                    resource_id: None,
                    reconcile: true,
                });
                let mut body = response.bytes_stream();
                let mut line = Vec::new();
                let mut pending = std::collections::HashMap::new();
                let mut deadline = None;
                let mut overflow = false;
                let mut disconnected = false;
                let connected_at = tokio::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => { if *shutdown.borrow() { return; } }
                        _ = tokio::time::sleep_until(deadline.unwrap_or_else(|| tokio::time::Instant::now() + std::time::Duration::from_secs(86400))), if deadline.is_some() => {
                            for (_, event) in pending.drain() { let _ = events.send(event); }
                            if overflow { let _ = events.send(TopologyEvent { engine_id: "default".into(), kind: "reconcile", resource_id: None, reconcile: true }); }
                            overflow = false;
                            deadline = None;
                        }
                        chunk = futures_util::StreamExt::next(&mut body) => match chunk {
                            Some(Ok(bytes)) => {
                                for byte in bytes {
                                    if byte == b'\n' {
                                        if let Ok(message) = serde_json::from_slice::<bollard::models::EventMessage>(&line)
                                            && let Some(event) = sanitized_event(message) {
                                            if (event.kind == "health_status" || event.kind == "container")
                                                && let Some(id) = event.resource_id.as_deref() {
                                                {
                                                    let mut cache = health_cache.lock().await;
                                                    cache.entries.remove(id);
                                                    cache.lifecycle_started_at.remove(id);
                                                    cache.host_exposed_ports.remove(id);
                                                    *cache.revisions.entry(id.to_string()).or_default() += 1;
                                                    cache.invalidated.insert(id.to_string());
                                                }
                                                if event.kind == "container" {
                                                    let mut cache = metrics_cache.lock().await;
                                                    if cache.revisions.len() >= 512 && !cache.revisions.contains_key(id) {
                                                        cache.revisions.clear();
                                                        cache.epoch = cache.epoch.wrapping_add(1);
                                                        cache.entries.clear();
                                                    }
                                                    *cache.revisions.entry(id.to_string()).or_default() += 1;
                                                    cache.entries.remove(id);
                                                }
                                            }
                                            if pending.len() < 32 || pending.contains_key(&(event.kind, event.resource_id.clone())) {
                                                pending.insert((event.kind, event.resource_id.clone()), event);
                                            } else {
                                                overflow = true;
                                            }
                                            deadline.get_or_insert_with(|| tokio::time::Instant::now() + std::time::Duration::from_millis(200));
                                        }
                                        line.clear();
                                    } else if line.len() < 65_536 { line.push(byte); } else { disconnected = true; break; }
                                }
                                if disconnected { break; }
                            }
                            Some(Err(error)) => { log::warn!("Docker event stream body failed: {error}"); disconnected = true; break; }
                            None => { disconnected = true; break; }
                        }
                    }
                }
                if disconnected {
                    {
                        let mut cache = health_cache.lock().await;
                        cache.lifecycle_started_at.clear();
                        cache.host_exposed_ports.clear();
                        cache.epoch = cache.epoch.wrapping_add(1);
                    }
                    if connected_at.elapsed() >= std::time::Duration::from_secs(10) {
                        backoff = std::time::Duration::from_secs(1);
                    }
                    tokio::select! { _ = shutdown.changed() => { if *shutdown.borrow() { return; } }, _ = tokio::time::sleep(backoff) => {} }
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                }
            }
        });
    }

    /// Ping the Docker daemon to verify connectivity.
    pub async fn ping(&self) -> Result<(), DockerError> {
        self.client.ping().await?;
        Ok(())
    }

    /// Invalidate cached health samples after a daemon outage so recovery must re-inspect.
    pub async fn clear_health_cache(&self) {
        let mut cache = self.health_cache.lock().await;
        cache.entries.clear();
        cache.lifecycle_started_at.clear();
        cache.host_exposed_ports.clear();
        cache.invalidated.clear();
        cache.epoch = cache.epoch.wrapping_add(1);
    }

    /// List all containers, including inactive ones, with their ports and network attachments.
    pub async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        let options = Some(ListContainersOptionsBuilder::new().all(true).build());

        let containers = match self.client.list_containers(options).await {
            Ok(containers) => containers,
            Err(error) => {
                let mut cache = self.health_cache.lock().await;
                cache.entries.clear();
                cache.lifecycle_started_at.clear();
                cache.host_exposed_ports.clear();
                cache.invalidated.clear();
                cache.epoch = cache.epoch.wrapping_add(1);
                return Err(error.into());
            }
        };

        let mut containers: Vec<_> = containers
            .into_iter()
            .map(Self::container_info_from_summary)
            .collect();
        self.enrich_container_health(&mut containers).await;
        Ok(containers)
    }

    async fn enrich_container_health(&self, containers: &mut [ContainerInfo]) {
        for container in containers.iter_mut() {
            container.health = Some(ContainerHealth::Unknown);
        }
        let mut cache = self.health_cache.lock().await;
        let now = Instant::now();
        for container in containers.iter_mut() {
            container.host_exposed_ports =
                if matches!(container.state.as_deref(), Some("running" | "paused"))
                    && !cache.invalidated.contains(&container.id)
                    && cache
                        .entries
                        .get(&container.id)
                        .is_some_and(|(_, cached_at)| {
                            now.duration_since(*cached_at) < HEALTH_CACHE_TTL
                        })
                {
                    cache
                        .host_exposed_ports
                        .get(&container.id)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
            if container.state.is_none() {
                container.health = Some(ContainerHealth::Unknown);
                cache.lifecycle_started_at.remove(&container.id);
                cache.host_exposed_ports.remove(&container.id);
            } else if !matches!(
                container.state.as_deref(),
                Some("running" | "paused" | "restarting")
            ) {
                container.health = Some(ContainerHealth::Stopped);
                cache.entries.remove(&container.id);
                cache.lifecycle_started_at.remove(&container.id);
                cache.host_exposed_ports.remove(&container.id);
            } else if let Some((health, cached_at)) = cache.entries.get(&container.id)
                && now.duration_since(*cached_at) < HEALTH_CACHE_TTL
            {
                container.health = Some(*health);
            } else {
                container.health = Some(ContainerHealth::Unknown);
            }
        }
        drop(cache);
        let Ok(_collector) = self.health_collector.try_lock() else {
            return;
        };
        let mut cache = self.health_cache.lock().await;
        let now = Instant::now();
        let mut eligible: Vec<usize> = containers
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (matches!(
                    item.state.as_deref(),
                    Some("running" | "paused" | "restarting")
                ) && cache
                    .entries
                    .get(&item.id)
                    .is_none_or(|(_, at)| now.duration_since(*at) >= HEALTH_REFRESH_INTERVAL)
                    && valid_container_id(&item.id))
                .then_some(index)
            })
            .collect();
        if eligible.is_empty() {
            return;
        }
        if let Some(last) = cache
            .last_collection
            .filter(|last| now.duration_since(*last) < HEALTH_COLLECTION_INTERVAL)
        {
            if !eligible
                .iter()
                .any(|index| cache.invalidated.contains(&containers[*index].id))
            {
                return;
            }
            let delay = HEALTH_COLLECTION_INTERVAL.saturating_sub(now.duration_since(last));
            drop(cache);
            tokio::time::sleep(delay).await;
            cache = self.health_cache.lock().await;
            let now = Instant::now();
            eligible.retain(|index| {
                let id = &containers[*index].id;
                cache.invalidated.contains(id)
                    || cache
                        .entries
                        .get(id)
                        .is_none_or(|(_, at)| now.duration_since(*at) >= HEALTH_REFRESH_INTERVAL)
            });
            if eligible.is_empty()
                || cache
                    .last_collection
                    .is_some_and(|last| now.duration_since(last) < HEALTH_COLLECTION_INTERVAL)
            {
                return;
            }
        }
        eligible.sort_by_key(|index| {
            let id = &containers[*index].id;
            (
                !cache.invalidated.contains(id),
                cache.entries.get(id).map(|(_, at)| *at),
            )
        });
        let mut batch = Vec::with_capacity(HEALTH_COLLECTION_BUDGET);
        if let Some(first) = eligible.first().copied() {
            batch.push(first);
            let first_is_invalidated = cache.invalidated.contains(&containers[first].id);
            let second = if first_is_invalidated {
                eligible
                    .iter()
                    .copied()
                    .skip(1)
                    .find(|index| !cache.invalidated.contains(&containers[*index].id))
                    .or_else(|| eligible.get(1).copied())
            } else {
                eligible.get(1).copied()
            };
            if let Some(second) = second {
                batch.push(second);
            }
        }
        cache.last_collection = Some(Instant::now());
        let epoch = cache.epoch;
        let versions: Vec<_> = batch
            .iter()
            .map(|index| {
                let id = &containers[*index].id;
                (id.clone(), *cache.revisions.get(id).unwrap_or(&0))
            })
            .collect();
        drop(cache);

        for (index, (id, revision)) in batch.into_iter().zip(versions) {
            let (health, started_at, exposed_ports) = self.inspect_health(&id).await;
            let mut cache = self.health_cache.lock().await;
            if cache.epoch == epoch && cache.revisions.get(&id).copied().unwrap_or(0) == revision {
                cache.entries.insert(id.clone(), (health, Instant::now()));
                if let Some(started_at) = started_at {
                    cache.lifecycle_started_at.insert(id.clone(), started_at);
                } else {
                    cache.lifecycle_started_at.remove(&id);
                }
                cache.host_exposed_ports.insert(id.clone(), exposed_ports);
                cache.invalidated.remove(&id);
                containers[index].health = Some(health);
            }
        }
        let inventory_ids: HashSet<&str> = containers.iter().map(|item| item.id.as_str()).collect();
        let mut cache = self.health_cache.lock().await;
        cache
            .entries
            .retain(|id, _| inventory_ids.contains(id.as_str()));
        cache
            .revisions
            .retain(|id, _| inventory_ids.contains(id.as_str()));
        cache
            .lifecycle_started_at
            .retain(|id, _| inventory_ids.contains(id.as_str()));
        cache
            .host_exposed_ports
            .retain(|id, _| inventory_ids.contains(id.as_str()));
        cache
            .invalidated
            .retain(|id| inventory_ids.contains(id.as_str()));
        for container in containers.iter_mut() {
            container.host_exposed_ports =
                if matches!(container.state.as_deref(), Some("running" | "paused"))
                    && !cache.invalidated.contains(&container.id)
                    && cache
                        .entries
                        .get(&container.id)
                        .is_some_and(|(_, cached_at)| {
                            Instant::now().duration_since(*cached_at) < HEALTH_CACHE_TTL
                        })
                {
                    cache
                        .host_exposed_ports
                        .get(&container.id)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
            if !matches!(
                container.state.as_deref(),
                Some("running" | "paused" | "restarting")
            ) {
                cache.lifecycle_started_at.remove(&container.id);
                cache.host_exposed_ports.remove(&container.id);
                continue;
            }
            container.health = Some(if cache.invalidated.contains(&container.id) {
                ContainerHealth::Unknown
            } else {
                cache
                    .entries
                    .get(&container.id)
                    .filter(|(_, cached_at)| {
                        Instant::now().duration_since(*cached_at) < HEALTH_CACHE_TTL
                    })
                    .map_or(ContainerHealth::Unknown, |(health, _)| *health)
            });
        }
    }

    async fn inspect_health(
        &self,
        id: &str,
    ) -> (ContainerHealth, Option<String>, Vec<(u16, String)>) {
        tokio::time::timeout(HEALTH_INSPECT_TIMEOUT, self.inspect_health_response(id))
            .await
            .unwrap_or((ContainerHealth::Unknown, None, Vec::new()))
    }

    async fn inspect_health_response(
        &self,
        id: &str,
    ) -> (ContainerHealth, Option<String>, Vec<(u16, String)>) {
        let Some(http) = self.events_http.as_ref() else {
            return (ContainerHealth::Unknown, None, Vec::new());
        };
        let Ok(response) = tokio::time::timeout(
            HEALTH_INSPECT_TIMEOUT,
            http.get(format!("http://localhost/v1.44/containers/{id}/json"))
                .send(),
        )
        .await
        else {
            return (ContainerHealth::Unknown, None, Vec::new());
        };
        let Ok(response) = response else {
            return (ContainerHealth::Unknown, None, Vec::new());
        };
        if !response.status().is_success() {
            return (ContainerHealth::Unknown, None, Vec::new());
        }
        let mut body = Vec::with_capacity(16_384);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let Ok(chunk) = chunk else {
                return (ContainerHealth::Unknown, None, Vec::new());
            };
            if body.len() + chunk.len() > 65_536 {
                return (ContainerHealth::Unknown, None, Vec::new());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice::<SafeHealthInspect>(&body)
            .map(|inspect| {
                let started = inspect.state.as_ref().and_then(|state| {
                    matches!(state.status.as_deref(), Some("running" | "paused"))
                        .then(|| normalize_optional_string(state.started_at.clone()))
                        .flatten()
                });
                let exposed = inspect
                    .config
                    .as_ref()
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
                (health_from_inspect(&inspect), started, exposed)
            })
            .unwrap_or((ContainerHealth::Unknown, None, Vec::new()))
    }

    /// Lifecycle identity corroboration from the shared bounded inspect cache.
    pub async fn inspected_started_at(&self, id: &str) -> Option<String> {
        let cache = self.health_cache.lock().await;
        let cached_at = cache.entries.get(id).map(|(_, cached_at)| *cached_at)?;
        if Instant::now().duration_since(cached_at) >= HEALTH_CACHE_TTL
            || cache.invalidated.contains(id)
        {
            return None;
        }
        cache.lifecycle_started_at.get(id).cloned()
    }

    fn container_info_from_summary(c: ContainerSummary) -> ContainerInfo {
        let network_mode = c
            .host_config
            .as_ref()
            .and_then(|config| normalize_optional_string(config.network_mode.clone()));
        let shares_namespace = network_mode
            .as_deref()
            .is_some_and(|mode| mode.starts_with("container:"));
        ContainerInfo {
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
            compose_project: c
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.project").cloned())
                .and_then(|value| normalize_optional_string(Some(value))),
            compose_service: c
                .labels
                .as_ref()
                .and_then(|labels| labels.get("com.docker.compose.service").cloned())
                .and_then(|value| normalize_optional_string(Some(value))),
            proxy_labels: allowlisted_traefik_labels(c.labels.unwrap_or_default()),
            status: c.status.unwrap_or_default(),
            state: normalize_optional_string(c.state.map(|state| state.to_string())),
            health: None,
            network_mode,
            host_exposed_ports: Vec::new(),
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
        let options = Some(ListNetworksOptions::default());

        let networks = match self.client.list_networks(options).await {
            Ok(networks) => networks,
            Err(error) => {
                let mut cache = self.health_cache.lock().await;
                cache.entries.clear();
                cache.invalidated.clear();
                cache.epoch = cache.epoch.wrapping_add(1);
                return Err(error.into());
            }
        };

        Ok(networks
            .into_iter()
            .map(Self::network_info_from_response)
            .collect())
    }

    /// List Docker named volumes without inspecting volume details.
    pub async fn list_volumes(&self) -> Result<(Vec<VolumeInfo>, bool), DockerError> {
        let response = self.client.list_volumes(None::<ListVolumesOptions>).await?;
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
            .filter(|volume| !volume.name.trim().is_empty() && seen.insert(volume.name.clone()))
            .map(|volume| VolumeInfo {
                id: volume.name.clone(),
                name: volume.name,
                driver: volume.driver,
                scope: volume.scope.map(|scope| scope.to_string()),
            })
            .collect();
        Ok((volumes, degraded))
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

/// A Docker container with its metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ContainerInfo {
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
    /// Human-readable Docker status string.
    pub status: String,
    /// Docker container state (for example `running`, `paused`, `exited`).
    ///
    /// `null` when Docker omits the state or reports an empty string.
    pub state: Option<String>,
    /// Sanitized Docker health-check state, independent of container lifecycle state.
    pub health: Option<ContainerHealth>,
    /// Docker HostConfig.NetworkMode from the container list response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<String>,
    pub created: i64,
    pub ports: Vec<PortInfo>,
    /// Map of network name to attachment details.
    pub networks: HashMap<String, ContainerNetworkInfo>,
    /// Mounts from Docker's list endpoint; host source paths are omitted.
    pub mounts: Vec<MountInfo>,
    /// Sanitized exposed-port metadata from the bounded inspect projection; never sent to clients.
    #[serde(skip)]
    pub(crate) host_exposed_ports: Vec<(u16, String)>,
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

    #[test]
    fn health_projection_separates_config_and_runtime_states() {
        // GIVEN partial inspect projections that contain no health command or execution output.
        let configured_missing: SafeHealthInspect = serde_json::from_value(serde_json::json!({
            "Config": {"Healthcheck": {"Test": ["CMD-SHELL", "private-command"]}, "Env": ["TOKEN=private-env"]},
            "State": {"Status": "running", "Health": {"Log": [{"Output": "private-output"}]}}
        })).unwrap();
        let disabled: SafeHealthInspect = serde_json::from_value(serde_json::json!({
            "Config": {"Healthcheck": {"Test": ["NONE"]}},
            "State": {"Status": "running"}
        }))
        .unwrap();
        let no_check: SafeHealthInspect = serde_json::from_value(serde_json::json!({
            "Config": {"Healthcheck": null}, "State": {"Status": "running"}
        }))
        .unwrap();
        let stopped: SafeHealthInspect = serde_json::from_value(serde_json::json!({
            "Config": {"Healthcheck": {"Test": ["CMD", "check"]}},
            "State": {"Status": "exited", "Health": {"Status": "healthy"}}
        }))
        .unwrap();
        let unavailable: SafeHealthInspect = serde_json::from_value(serde_json::json!({
            "State": {"Status": "running"}
        }))
        .unwrap();

        // WHEN the health projection maps configured and runtime state separately.
        let results = [
            health_from_inspect(&configured_missing),
            health_from_inspect(&disabled),
            health_from_inspect(&no_check),
            health_from_inspect(&stopped),
            health_from_inspect(&unavailable),
        ];

        // THEN missing runtime data, NONE, no check, stopped, and unavailable config stay distinct and sanitized.
        assert!(matches!(results[0], ContainerHealth::ConfiguredMissing));
        assert!(matches!(results[1], ContainerHealth::None));
        assert!(matches!(results[2], ContainerHealth::NoCheck));
        assert!(matches!(results[3], ContainerHealth::Stopped));
        assert!(matches!(results[4], ContainerHealth::Unknown));
        let serialized = serde_json::to_string(&results).unwrap();
        assert!(!serialized.contains("private-command"));
        assert!(!serialized.contains("private-env"));
        assert!(!serialized.contains("private-output"));
    }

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
    fn sanitized_event_health_signal_keeps_only_bounded_resource_key() {
        // GIVEN a Docker health event with a valid resource ID and private actor attributes
        let message = serde_json::from_value(serde_json::json!({
            "Type": "container",
            "Action": "health_status: unhealthy",
            "Actor": { "ID": "a".repeat(64), "Attributes": { "name": "secret-name" } }
        }))
        .unwrap();
        // WHEN the event is sanitized for browser invalidation
        let event = sanitized_event(message).unwrap();
        let json = serde_json::to_value(event).unwrap();
        // THEN only the bounded resource key survives
        assert_eq!(json["kind"], "health_status");
        assert_eq!(json["resource_id"], "a".repeat(64));
        assert!(json.get("Actor").is_none());
    }

    #[test]
    fn sanitized_event_health_signal_rejects_missing_or_unbounded_resource_key() {
        // GIVEN health events with no actor ID or a key outside the allowlist
        for id in [None, Some("../private/name")] {
            let actor = id
                .map(|id| serde_json::json!({ "ID": id }))
                .unwrap_or_default();
            let message = serde_json::from_value(serde_json::json!({
                "Type": "container", "Action": "health_status: healthy", "Actor": actor
            }))
            .unwrap();
            // WHEN each event is sanitized
            let event = sanitized_event(message);
            // THEN neither unsafe nor unkeyed signals are forwarded
            assert!(event.is_none());
        }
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
