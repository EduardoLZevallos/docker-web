use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use actix_web::http::StatusCode;
use actix_web::http::header::{self, CACHE_CONTROL, CONTENT_TYPE};
use actix_web::web::Bytes;
use actix_web::{HttpRequest, HttpResponse, Result as ActixResult, web};
use futures_util::{Stream, StreamExt, stream};
use serde::Serialize;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use time::OffsetDateTime;
use tokio::sync::{OwnedSemaphorePermit, broadcast, mpsc};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep};
use tokio_util::sync::CancellationToken;

use crate::alerts::AlertStore;
use crate::auth::{self, Sessions};
use crate::config::Config;
use crate::docker::{
    ContainerInfo, DockerClient, DockerError, EngineStatus, NetworkInfo, ProjectContainer,
    TopologyEvent, VolumeInfo, valid_container_id,
};

use crate::logs::{
    LogEntry, LogStreamEvent, LogStreamState, LogsHistoryResponse, ProjectFollowEvent,
    ProjectFollowSource, ProjectLogEntry, ProjectLogSource, ProjectLogSourceStatus,
    ProjectLogsHistoryResponse,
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
const PROJECT_HISTORY_MAX_REQUESTS: usize = 2;
const PROJECT_HISTORY_SOURCE_LIMIT: usize = 16;
const PROJECT_HISTORY_DEADLINE: Duration = Duration::from_secs(8);
const PROJECT_HISTORY_SOURCE_DEADLINE: Duration = Duration::from_secs(3);
const PROJECT_HISTORY_SOURCE_BYTES: usize = 512 * 1024;
const PROJECT_HISTORY_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
static PROJECT_HISTORY_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
static PROJECT_FOLLOW_REQUEST_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
static FOLLOW_PROBE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn invalidation_frame(event: &TopologyEvent) -> web::Bytes {
    let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_owned());
    web::Bytes::from(format!("event: invalidate\ndata: {data}\n\n"))
}

/// Stream sanitized invalidations; clients must reconcile from `/topology`.
pub async fn topology_events(
    request: HttpRequest,
    docker_client: web::Data<DockerClient>,
    config: web::Data<Config>,
    sessions: web::Data<Sessions>,
    shutdown: web::Data<tokio::sync::watch::Receiver<bool>>,
) -> HttpResponse {
    if config.auth.is_some() && !auth::session_valid(&request, &sessions) {
        return HttpResponse::Unauthorized().finish();
    }
    let receiver = docker_client.subscribe_events();
    let engine_id = docker_client.default_engine_id().to_owned();
    let authenticated = config.auth.is_some();
    let request = request.clone();
    let stream = stream::unfold(
        (
            receiver,
            request,
            sessions.get_ref().clone(),
            authenticated,
            engine_id,
            tokio::time::interval(Duration::from_secs(1)),
            true,
            shutdown.get_ref().clone(),
        ),
        |(
            mut receiver,
            request,
            sessions,
            authenticated,
            engine_id,
            mut heartbeat,
            initial,
            mut shutdown,
        )| async move {
            if initial {
                if *shutdown.borrow()
                    || (authenticated && !auth::session_valid(&request, &sessions))
                {
                    return None;
                }
                let event = TopologyEvent {
                    engine_id: engine_id.clone(),
                    kind: "reconcile",
                    resource_id: None,
                    reconcile: true,
                };
                return Some((
                    Ok::<_, actix_web::Error>(invalidation_frame(&event)),
                    (
                        receiver,
                        request,
                        sessions,
                        authenticated,
                        engine_id,
                        heartbeat,
                        false,
                        shutdown,
                    ),
                ));
            }
            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        if authenticated && !auth::session_valid(&request, &sessions) { return None; }
                        return Some((Ok::<_, actix_web::Error>(web::Bytes::from_static(b": keepalive\n\n")), (receiver, request, sessions, authenticated, engine_id, heartbeat, false, shutdown)));
                    }
                    _ = shutdown.changed() => { if *shutdown.borrow() { return None; } }
                    message = receiver.recv() => match message {
                        Ok(event) => {
                            if authenticated && !auth::session_valid(&request, &sessions) { return None; }
                        return Some((Ok(invalidation_frame(&event)), (receiver, request, sessions, authenticated, engine_id, heartbeat, false, shutdown)));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if authenticated && !auth::session_valid(&request, &sessions) { return None; }
                            let event = TopologyEvent { engine_id: engine_id.clone(), kind: "reconcile", resource_id: None, reconcile: true };
                        return Some((Ok(invalidation_frame(&event)), (receiver, request, sessions, authenticated, engine_id, heartbeat, false, shutdown)));
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        },
    );
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, "text/event-stream"))
        .insert_header((header::CACHE_CONTROL, "no-cache, no-store"))
        .insert_header((header::CONNECTION, "keep-alive"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(stream)
}

static COMPOSE_LOADER_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
static PROXY_ROUTE_LOADER_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
static HOST_LISTENER_LOADER_PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();

async fn host_listener_projection(
    config: &Config,
    docker_client: &DockerClient,
    containers: &[ContainerInfo],
    hosts: &[EngineStatus],
) -> (
    Vec<crate::host_listeners::ListenerSourceStatus>,
    Vec<crate::host_listeners::HostListener>,
) {
    let default_engine_id = docker_client.default_engine_id();
    let mut sources = Vec::new();
    let mut listeners = Vec::new();
    for source in &config.host_listener_sources {
        let engine_id = if source.engine_id == "default" {
            default_engine_id
        } else {
            source.engine_id.as_str()
        };
        if !docker_client.has_engine(engine_id)
            || !hosts.iter().any(|host| host.id == engine_id && host.online)
        {
            sources.push(crate::host_listeners::ListenerSourceStatus {
                engine_id: engine_id.to_owned(),
                state: "unavailable",
                provenance: "observer",
                sampled_at: None,
            });
            continue;
        }
        let listener_permit = HOST_LISTENER_LOADER_PERMITS
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone()
            .try_acquire_owned();
        let Ok(permit) = listener_permit else {
            sources.push(crate::host_listeners::ListenerSourceStatus {
                engine_id: engine_id.to_owned(),
                state: "unavailable",
                provenance: "observer",
                sampled_at: None,
            });
            continue;
        };
        let path = source.path.clone();
        let sample_engine_id = engine_id.to_owned();
        let accepts_default_alias = source.engine_id == "default";
        let collected = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                if accepts_default_alias {
                    crate::host_listeners::collect_for_engines(
                        std::path::Path::new(&path),
                        &sample_engine_id,
                        &["default", &sample_engine_id],
                    )
                } else {
                    crate::host_listeners::collect(std::path::Path::new(&path), &sample_engine_id)
                }
            }),
        )
        .await;
        match collected {
            Ok(Ok((mut status, mut rows))) => {
                status.engine_id = engine_id.to_owned();
                for listener in &mut rows {
                    listener.engine_id = engine_id.to_owned();
                    let Some(raw_id) = listener.container_id.as_deref() else {
                        continue;
                    };
                    let scoped_id = format!("{engine_id}:{raw_id}");
                    let container = containers.iter().find(|container| {
                        container.host_id.as_deref() == Some(engine_id)
                            && (container.id == raw_id || container.id == scoped_id)
                            && container.network_mode.as_deref() == Some("host")
                            && matches!(container.state.as_deref(), Some("running" | "paused"))
                    });
                    let inspected = if container.is_some() {
                        docker_client.inspected_started_at(engine_id, raw_id).await
                    } else {
                        None
                    };
                    let correlated = container.is_some_and(|_| {
                        let Some(sampled_started) =
                            listener.observed_container_started_at.as_deref()
                        else {
                            return false;
                        };
                        let (Some(expected), Some(actual)) = (
                            time::OffsetDateTime::parse(
                                sampled_started,
                                &time::format_description::well_known::Rfc3339,
                            )
                            .ok(),
                            inspected.as_deref().and_then(|value| {
                                time::OffsetDateTime::parse(
                                    value,
                                    &time::format_description::well_known::Rfc3339,
                                )
                                .ok()
                            }),
                        ) else {
                            return false;
                        };
                        expected == actual
                    });
                    if correlated {
                        if let Some(container) = container {
                            listener.attribution = "attributed";
                            listener.container_id = Some(container.id.clone());
                            listener.container_name = Some(container.name.clone());
                        }
                    } else {
                        listener.container_id = None;
                        listener.container_name = None;
                    }
                }
                if rows
                    .iter()
                    .any(|listener| listener.attribution == "unknown")
                {
                    status.state = "unknown";
                }
                sources.push(status);
                listeners.extend(rows);
            }
            _ => sources.push(crate::host_listeners::ListenerSourceStatus {
                engine_id: engine_id.to_owned(),
                state: "unavailable",
                provenance: "observer",
                sampled_at: None,
            }),
        }
    }
    for hint in &config.host_listener_hints {
        let engine_id = if hint.engine_id == "default" {
            default_engine_id
        } else {
            hint.engine_id.as_str()
        };
        if !docker_client.has_engine(engine_id)
            || !hosts.iter().any(|host| host.id == engine_id && host.online)
        {
            continue;
        }
        let matches: Vec<_> = containers
            .iter()
            .filter(|container| {
                container.host_id.as_deref() == Some(engine_id)
                    && container.network_mode.as_deref() == Some("host")
                    && hint.container_id.as_deref().is_none_or(|id| {
                        container.id == id || container.id == format!("{engine_id}:{id}")
                    })
                    && hint
                        .container_name
                        .as_deref()
                        .is_none_or(|name| container.name == name)
            })
            .collect();
        let matched = matches.first().copied().filter(|_| matches.len() == 1);
        if let Some(container) = matched
            && listeners.iter().any(|listener| {
                listener.provenance == "observed"
                    && listener.attribution == "attributed"
                    && listener.container_id.as_deref() == Some(container.id.as_str())
                    && listener.protocol == hint.protocol
                    && listener.address == hint.address
                    && listener.port == hint.port
            })
        {
            continue;
        }
        listeners.push(crate::host_listeners::HostListener {
            engine_id: engine_id.to_owned(),
            container_id: matched.map(|container| container.id.clone()),
            container_name: hint
                .container_name
                .clone()
                .or_else(|| matched.map(|container| container.name.clone())),
            protocol: hint.protocol.clone(),
            socket_state: None,
            address: hint.address.clone(),
            address_family: hint
                .address
                .as_deref()
                .and_then(|address| address.parse::<IpAddr>().ok())
                .map(|address| if address.is_ipv4() { "ipv4" } else { "ipv6" }.to_owned()),
            port: hint.port,
            provenance: "configured",
            attribution: if matched.is_some() {
                "attributed"
            } else {
                "unknown"
            },
            sampled_at: None,
            description: hint.description.clone(),
            observed_container_started_at: None,
            observer_process_identity: None,
        });
    }
    if config.host_listener_estimates_enabled {
        for container in containers.iter().filter(|container| {
            container.network_mode.as_deref() == Some("host")
                && matches!(container.state.as_deref(), Some("running" | "paused"))
        }) {
            let Some(engine_id) = container.host_id.as_deref() else {
                continue;
            };
            if !hosts.iter().any(|host| host.id == engine_id && host.online) {
                continue;
            }
            let raw_id = container
                .id
                .strip_prefix(&format!("{engine_id}:"))
                .unwrap_or(&container.id);
            for (port, protocol) in docker_client
                .inspected_exposed_ports(engine_id, raw_id)
                .await
            {
                let has_current_binding = container.ports.iter().any(|binding| {
                    binding.public.is_some()
                        && binding.private == port
                        && binding.protocol == protocol
                });
                let has_stronger_listener = listeners.iter().any(|listener| {
                    listener.attribution == "attributed"
                        && listener.container_id.as_deref() == Some(container.id.as_str())
                        && listener.protocol == protocol
                        && listener.port == port
                });
                if !has_current_binding && !has_stronger_listener {
                    listeners.push(crate::host_listeners::HostListener {
                        engine_id: engine_id.to_owned(),
                        container_id: Some(container.id.clone()),
                        container_name: Some(container.name.clone()),
                        protocol,
                        socket_state: None,
                        address: None,
                        address_family: None,
                        port,
                        provenance: "estimated",
                        attribution: "attributed",
                        sampled_at: None,
                        description: Some(
                            "Docker exposed-port metadata; listener not observed".into(),
                        ),
                        observed_container_started_at: None,
                        observer_process_identity: None,
                    });
                }
            }
        }
    }
    (sources, listeners)
}

#[derive(Debug, Serialize)]
struct Edge {
    source: String,
    target: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only: Option<bool>,
}

fn timestamp_now() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn normalize_mapped_ip(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(address)),
        address => address,
    }
}

fn container_engine_id<'a>(container: &'a ContainerInfo, default_engine_id: &'a str) -> &'a str {
    container.host_id.as_deref().unwrap_or(default_engine_id)
}

fn classify_binding_host(
    host: &str,
    current: bool,
    engine_id: &str,
    default_engine_id: &str,
    host_lan_subnets: &[String],
    configured_lan_networks: &[crate::config::ExposureLanNetwork],
) -> (&'static str, Option<String>) {
    if !current {
        return ("unknown", None);
    }
    let Ok(address) = host.trim().parse::<IpAddr>() else {
        return ("unknown", None);
    };
    let normalized = normalize_mapped_ip(address);
    if normalized.is_loopback() {
        return ("loopback", None);
    }
    if normalized.is_unspecified() {
        return ("unknown", None);
    }
    if let Some(cidr) = host_lan_subnets
        .iter()
        .find(|cidr| crate::ip_network::contains(cidr, address))
    {
        return ("lan", Some(cidr.clone()));
    }
    if let Some(network) = configured_lan_networks.iter().find(|network| {
        (network.engine_id == engine_id
            || (network.engine_id == "default" && engine_id == default_engine_id))
            && crate::ip_network::contains(&network.cidr, address)
    }) {
        return ("lan", Some(network.cidr.clone()));
    }
    ("unknown", None)
}

#[derive(Serialize)]
struct BindingEvidence {
    host_ip: Option<String>,
    published_port: u16,
    private_port: u16,
    protocol: String,
    lan_cidr: Option<String>,
}

#[derive(Serialize)]
struct IngressEvidence {
    provider: String,
    proxy_id: String,
    route_id: String,
    hostnames: Vec<String>,
    upstream_scheme: String,
    upstream_host: String,
    upstream_port: u16,
    network_name: Option<String>,
    diagnostic: Option<String>,
    route_freshness: String,
    source: String,
    backend: Option<crate::proxy_routes::ProxyRouteBackend>,
}

#[derive(Serialize)]
struct ExposureRow {
    id: String,
    engine_id: String,
    container_id: Option<String>,
    container_name: Option<String>,
    network_name: Option<String>,
    kind: &'static str,
    classification: &'static str,
    evidence: String,
    source: String,
    freshness: &'static str,
    binding: Option<BindingEvidence>,
    ingress: Option<IngressEvidence>,
}

fn exposure_rows(
    containers: &[ContainerInfo],
    routes: &[crate::proxy_routes::ProxyRoute],
    hosts: &[EngineStatus],
    default_engine_id: &str,
    configured_lan_networks: &[crate::config::ExposureLanNetwork],
) -> Vec<ExposureRow> {
    let hosts_by_id: HashMap<&str, &EngineStatus> =
        hosts.iter().map(|host| (host.id.as_str(), host)).collect();
    let mut rows = Vec::new();
    for container in containers {
        let engine_id = container_engine_id(container, default_engine_id);
        let host_online = hosts_by_id.get(engine_id).is_some_and(|host| host.online);
        let lan_subnets = hosts_by_id
            .get(engine_id)
            .map_or(&[][..], |host| host.lan_subnets.as_slice());
        for (index, port) in container
            .ports
            .iter()
            .filter(|port| port.public.is_some())
            .enumerate()
        {
            let running = matches!(container.state.as_deref(), Some("running" | "paused"));
            let current = host_online && running;
            let host = port.host_ip.as_deref().unwrap_or_default().trim();
            let (classification, lan_cidr) = classify_binding_host(
                host,
                current,
                engine_id,
                default_engine_id,
                lan_subnets,
                configured_lan_networks,
            );
            let host_label = if host.is_empty() {
                "host IP unspecified"
            } else {
                host
            };
            let evidence = format!(
                "{host_label}:{} -> {}/{}{}",
                port.public.unwrap_or_default(),
                port.private,
                port.protocol,
                lan_cidr
                    .as_ref()
                    .map(|cidr| format!(" (configured LAN CIDR {cidr})"))
                    .unwrap_or_default()
            );
            rows.push(ExposureRow {
                id: format!("binding:{engine_id}:{}:{index}", container.id),
                engine_id: engine_id.to_owned(),
                container_id: Some(container.id.clone()),
                container_name: Some(container.name.clone()),
                network_name: None,
                kind: "binding",
                classification,
                evidence,
                source: "Docker published port".into(),
                freshness: if !host_online {
                    "unknown"
                } else if running {
                    "current"
                } else {
                    "metadata"
                },
                binding: Some(BindingEvidence {
                    host_ip: port.host_ip.clone(),
                    published_port: port.public.unwrap_or_default(),
                    private_port: port.private,
                    protocol: port.protocol.clone(),
                    lan_cidr,
                }),
                ingress: None,
            });
        }
    }
    for (route_index, route) in routes.iter().enumerate() {
        let engine_online = hosts_by_id
            .get(route.engine_id.as_str())
            .is_some_and(|host| host.online);
        let resolved_container = route
            .backend
            .as_ref()
            .map(|backend| &backend.container_id)
            .or(route.container_id.as_ref())
            .and_then(|id| {
                containers.iter().find(|container| {
                    &container.id == id
                        && container_engine_id(container, default_engine_id)
                            == route
                                .backend
                                .as_ref()
                                .map_or(route.engine_id.as_str(), |backend| {
                                    backend.engine_id.as_str()
                                })
                })
            });
        let backend_online = route.backend.as_ref().map_or(engine_online, |backend| {
            hosts_by_id
                .get(backend.engine_id.as_str())
                .is_some_and(|host| host.online)
        });
        let current_container = resolved_container.is_some_and(|container| {
            backend_online && container.state.as_deref() == Some("running")
        });
        let usable = engine_online
            && backend_online
            && route.enabled
            && route.freshness == "fresh"
            && route.resolution == "resolved"
            && route.backend.is_some()
            && current_container;
        let classification = if usable {
            match route.visibility.as_deref() {
                Some("public") => "public",
                Some("lan_only") => "lan",
                _ => "unknown",
            }
        } else {
            "unknown"
        };
        let source = format!("{} · {}/{}", route.source, route.provider, route.proxy_id);
        let mut evidence = format!(
            "{} -> {}:{}",
            route.hostnames.join(", "),
            route.upstream.host,
            route.upstream.port
        );
        if let Some(diagnostic) = &route.diagnostic {
            evidence.push_str(&format!(" · {diagnostic}"));
        } else if route.visibility.is_none() {
            evidence.push_str(" · no explicit LAN/public visibility configured");
        }
        rows.push(ExposureRow {
            id: format!(
                "route:{}:{}:{}:{}:{}",
                route.engine_id, route.provider, route.proxy_id, route.id, route_index
            ),
            engine_id: route.engine_id.clone(),
            container_id: route.container_id.clone(),
            container_name: route.container_name.clone(),
            network_name: route.network_name.clone(),
            kind: "ingress",
            classification,
            evidence,
            source,
            freshness: if !engine_online {
                "unknown"
            } else if route.freshness == "stale"
                || (resolved_container.is_some() && !current_container)
            {
                "metadata"
            } else {
                "current"
            },
            binding: None,
            ingress: Some(IngressEvidence {
                provider: route.provider.clone(),
                proxy_id: route.proxy_id.clone(),
                route_id: route.id.clone(),
                hostnames: route.hostnames.clone(),
                upstream_scheme: route.upstream.scheme.clone(),
                upstream_host: route.upstream.host.clone(),
                upstream_port: route.upstream.port,
                network_name: route.network_name.clone(),
                diagnostic: route.diagnostic.clone(),
                route_freshness: route.freshness.clone(),
                source: route.source.clone(),
                backend: route.backend.clone(),
            }),
        });
    }
    rows
}

/// Builds container-to-network edges from Docker list data.
///
/// The attachment's full Docker network ID is preferred. A network name is
/// used only when the attachment has no ID, and only when it identifies one
/// network on the container's host. An attachment with a stale or unknown ID
/// never falls back to name matching.
fn topology_edges(containers: &[ContainerInfo], networks: &[NetworkInfo]) -> Vec<Edge> {
    let network_ids: HashSet<(Option<&str>, &str)> = networks
        .iter()
        .map(|network| (network.host_id.as_deref(), network.id.as_str()))
        .collect();
    let mut unique_name_ids: HashMap<(Option<&str>, &str), Option<&str>> = HashMap::new();
    for network in networks {
        unique_name_ids
            .entry((network.host_id.as_deref(), network.name.as_str()))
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
                network_ids
                    .contains(&(container.host_id.as_deref(), network_id))
                    .then_some(network_id)
            } else {
                unique_name_ids
                    .get(&(container.host_id.as_deref(), name.as_str()))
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
                    destination: None,
                    read_only: None,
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
            destination: None,
            read_only: None,
        });
    }
    edges
}

fn mount_edges(containers: &[ContainerInfo], volumes: &[VolumeInfo]) -> Vec<Edge> {
    let volume_ids: HashMap<(Option<&str>, &str), &str> = volumes
        .iter()
        .map(|volume| {
            (
                (volume.host_id.as_deref(), volume.name.as_str()),
                volume.id.as_str(),
            )
        })
        .collect();
    let mut seen = HashSet::new();
    let mut edges = Vec::new();
    for container in containers {
        for mount in &container.mounts {
            if mount.kind != "volume" {
                continue;
            }
            let Some(name) = mount.name.as_deref() else {
                continue;
            };
            let Some(target) = volume_ids.get(&(container.host_id.as_deref(), name)) else {
                continue;
            };
            let key = (container.id.as_str(), *target, mount.destination.as_str());
            if seen.insert(key) {
                edges.push(Edge {
                    source: container.id.clone(),
                    target: (*target).to_owned(),
                    kind: "mount",
                    destination: Some(mount.destination.clone()),
                    read_only: mount.read_only,
                });
            }
        }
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
    let error_resp = serde_json::json!({
        "error": message,
        "message": message,
        "timestamp": timestamp_now()
    });
    HttpResponse::ServiceUnavailable()
        .insert_header((CACHE_CONTROL, "no-store"))
        .json(error_resp)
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
        DockerError::ConnectionError(_)
        | DockerError::ConfigError(_)
        | DockerError::NoEnginesReachable => json_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Docker connection failed",
            "docker_unavailable",
            "Docker connection failed",
        ),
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
    engine_id: Option<String>,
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

struct ProjectHistoryQuery {
    engine_id: String,
    project: String,
    services: Option<Vec<String>>,
    limit: usize,
}

fn valid_project_identifier(value: &str, service: bool) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes.iter().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_') || (service && *byte == b'.')
    })
}

fn parse_project_history_query(request: &HttpRequest) -> Result<ProjectHistoryQuery, &'static str> {
    parse_project_history_query_string(request.query_string())
}

fn parse_project_history_query_string(raw: &str) -> Result<ProjectHistoryQuery, &'static str> {
    if raw.len() > 4096 {
        return Err("query string exceeds 4 KiB");
    }
    let mut values = HashMap::<String, String>::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        if !matches!(key.as_ref(), "engine_id" | "project" | "services" | "limit") {
            return Err("unknown query parameter");
        }
        if values
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err("duplicate query parameter");
        }
    }
    let engine_id = values.remove("engine_id").ok_or("engine_id is required")?;
    let project = values.remove("project").ok_or("project is required")?;
    if !valid_project_identifier(&engine_id, false) || !valid_project_identifier(&project, false) {
        return Err("engine_id and project must be valid identifiers");
    }
    let services = values
        .remove("services")
        .map(|value| {
            let items = value.split(',').map(str::to_owned).collect::<Vec<_>>();
            if items.is_empty()
                || items.len() > 16
                || items
                    .iter()
                    .any(|item| !valid_project_identifier(item, true))
            {
                return Err("services must contain 1 to 16 valid names");
            }
            let unique = items.iter().collect::<HashSet<_>>();
            if unique.len() != items.len() {
                return Err("services must not contain duplicates");
            }
            Ok(items)
        })
        .transpose()?;
    let limit = match values.remove("limit") {
        Some(value) => value
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=1000).contains(value))
            .ok_or("limit must be between 1 and 1000")?,
        None => 200,
    };
    Ok(ProjectHistoryQuery {
        engine_id,
        project,
        services,
        limit,
    })
}

fn project_history_error(status: StatusCode, code: &str, message: &str) -> HttpResponse {
    json_error_response(status, message, code, message)
}

/// Follow logs from up to four selected project containers as bounded NDJSON.
pub async fn follow_project_logs(
    docker_client: web::Data<DockerClient>,
    log_stream_state: web::Data<LogStreamState>,
    config: web::Data<Config>,
    sessions: web::Data<Sessions>,
    request: HttpRequest,
) -> ActixResult<HttpResponse> {
    if url::form_urlencoded::parse(request.query_string().as_bytes()).any(|(key, _)| key == "limit")
    {
        return Ok(invalid_request_response(
            "limit is only accepted by project log history",
        ));
    }
    let query = match parse_project_history_query(&request) {
        Ok(query) => query,
        Err(message) => return Ok(invalid_request_response(message)),
    };
    if !docker_client.has_engine(&query.engine_id) {
        return Ok(project_history_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Unknown Engine",
        ));
    }
    let permits =
        PROJECT_FOLLOW_REQUEST_PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)));
    let _request_permit = match permits.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return Ok(project_history_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_log_requests",
                "Too many project log requests are active",
            ));
        }
    };
    let inventory = tokio::time::timeout(
        PROJECT_HISTORY_SOURCE_DEADLINE,
        docker_client.project_containers(
            &query.engine_id,
            &query.project,
            query.services.as_deref(),
        ),
    )
    .await;
    let selected = match inventory {
        Ok(Ok(items)) => items,
        Ok(Err(_)) | Err(_) => {
            return Ok(project_history_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "docker_unavailable",
                "Docker inventory is unavailable",
            ));
        }
    };
    if selected.is_empty() {
        return Ok(project_history_error(
            StatusCode::NOT_FOUND,
            "project_scope_not_found",
            "No matching Compose project or requested service was found on this Engine",
        ));
    }
    let eligible = selected
        .into_iter()
        .filter(|item| matches!(item.state.as_str(), "running" | "paused" | "restarting"))
        .collect::<Vec<_>>();
    if eligible.is_empty() {
        return Ok(project_history_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_follow_sources",
            "The selected project has no running, paused, or restarting containers",
        ));
    }
    if eligible.len() > 4 {
        return Ok(HttpResponse::UnprocessableEntity().insert_header((CACHE_CONTROL, "no-store")).json(serde_json::json!({"error":"Project source limit","code":"project_source_limit","message":"Narrow the project logs by selecting fewer services","selected":eligible.len(),"max":4,"timestamp":timestamp_now()})));
    }
    let sources = eligible
        .iter()
        .map(|item| ProjectFollowSource {
            container_id: item.topology_id.clone(),
            container_name: item.name.clone(),
            service: item.service.clone(),
        })
        .collect::<Vec<_>>();
    let mut all_permits = match log_stream_state.try_acquire_many(eligible.len() as u32) {
        Ok(permit) => permit,
        Err(_) => {
            return Ok(project_history_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_log_requests",
                "The shared Docker log follower budget is full",
            ));
        }
    };
    let mut worker_permits = Vec::with_capacity(eligible.len());
    for _ in 0..eligible.len() {
        if let Some(permit) = all_permits.split(1) {
            worker_permits.push(permit);
        }
    }
    let (event_sender, mut event_receiver) = mpsc::channel::<ProjectFollowEvent>(8);
    let (sender, receiver) = mpsc::channel::<web::Bytes>(8);
    let start = ProjectFollowEvent::Start {
        engine_id: query.engine_id.clone(),
        project: query.project.clone(),
        sources,
    };
    let session_token = auth::session_token(&request);
    if !send_project_event(
        &event_sender,
        start,
        &log_stream_state.shutdown_token(),
        config.auth.is_some(),
        session_token.as_deref(),
        sessions.get_ref(),
    )
    .await
    {
        return Ok(HttpResponse::Unauthorized()
            .insert_header((CACHE_CONTROL, "no-store"))
            .finish());
    }
    let shutdown = log_stream_state.shutdown_token();
    let follow_cancel = CancellationToken::new();
    let body_cancel = follow_cancel.clone();
    let heartbeat_stop = CancellationToken::new();
    let authenticated = config.auth.is_some();
    let session_token = session_token.clone();
    let body_sessions = sessions.get_ref().clone();
    let sessions = sessions.get_ref().clone();
    let docker = docker_client.get_ref().clone();
    tokio::spawn(async move {
        let heartbeat_sender = event_sender.clone();
        let heartbeat_shutdown = shutdown.clone();
        let heartbeat_cancel = heartbeat_stop.clone();
        let worker_cancel = follow_cancel.clone();
        let heartbeat_token = session_token.clone();
        let heartbeat_sessions = sessions.clone();
        let heartbeat_auth = authenticated;
        let heartbeat = tokio::spawn(async move {
            let mut interval = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut session_check = interval_at(
                Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            session_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let duration = sleep(STREAM_DURATION_LIMIT);
            tokio::pin!(duration);
            loop {
                tokio::select! {
                    _ = heartbeat_sender.closed() => break,
                    _ = heartbeat_cancel.cancelled() => break,
                    _ = heartbeat_shutdown.cancelled() => { heartbeat_cancel.cancel(); break; },
                    _ = &mut duration => {
                        if !send_project_event(&heartbeat_sender, ProjectFollowEvent::End { reason: "duration_limit" }, &heartbeat_shutdown, heartbeat_auth, heartbeat_token.as_deref(), &heartbeat_sessions).await {
                            worker_cancel.cancel();
                        }
                        heartbeat_cancel.cancel();
                        break;
                    }
                    _ = session_check.tick() => {
                        if heartbeat_auth && !heartbeat_token.as_deref().is_some_and(|token| auth::session_token_valid(token, &heartbeat_sessions)) { worker_cancel.cancel(); heartbeat_cancel.cancel(); break; }
                    }
                    _ = interval.tick() => {
                        if !send_project_event(&heartbeat_sender, ProjectFollowEvent::Heartbeat { at: timestamp_now() }, &heartbeat_shutdown, heartbeat_auth, heartbeat_token.as_deref(), &heartbeat_sessions).await { worker_cancel.cancel(); heartbeat_cancel.cancel(); break; }
                    }
                }
            }
        });
        let mut workers = tokio::task::JoinSet::new();
        for (source, permit) in eligible.into_iter().zip(worker_permits) {
            let docker = docker.clone();
            let engine_id = query.engine_id.clone();
            let sender = event_sender.clone();
            let shutdown = follow_cancel.clone();
            let session_token = session_token.clone();
            let sessions = sessions.clone();
            workers.spawn(async move {
                let _permit = permit;
                let _probe_gate = tokio::select! { _ = shutdown.cancelled() => return, gate = FOLLOW_PROBE_GATE.acquire() => gate.ok() };
                let probe = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    result = tokio::time::timeout(PROJECT_HISTORY_SOURCE_DEADLINE, docker.probe_logs(&engine_id, &source.raw_id)) => result,
                };
                let status = match probe {
                    Ok(Ok(())) => Some(("following", None)),
                    Ok(Err(error)) => Some((follow_source_state(&error), Some(follow_source_code(&error)))),
                    Err(_) => Some(("timeout", Some("docker_timeout"))),
                };
                let Some((state, code)) = status else { return; };
                if !send_project_event(&sender, ProjectFollowEvent::SourceStatus { container_id: source.topology_id.clone(), state, code }, &shutdown, authenticated, session_token.as_deref(), &sessions).await { return; }
                if state != "following" { return; }
                let start_logs = tokio::select! { _ = shutdown.cancelled() => return, result = tokio::time::timeout(PROJECT_HISTORY_SOURCE_DEADLINE, docker.project_follow_container_logs(&engine_id, &source.raw_id, _permit)) => result };
                let mut logs = match start_logs { Ok(Ok(logs)) => logs, Ok(Err(error)) => { let _ = send_project_event(&sender, ProjectFollowEvent::SourceStatus { container_id: source.topology_id, state: follow_source_state(&error), code: Some(follow_source_code(&error)) }, &shutdown, authenticated, session_token.as_deref(), &sessions).await; return; }, Err(_) => { let _ = send_project_event(&sender, ProjectFollowEvent::SourceStatus { container_id: source.topology_id, state: "timeout", code: Some("docker_timeout") }, &shutdown, authenticated, session_token.as_deref(), &sessions).await; return; } };
                drop(_probe_gate);
                let mut sequence = 0usize;
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = sender.closed() => break,
                        item = logs.next() => match item {
                            Some(Ok(entry)) => {
                                let event = ProjectFollowEvent::Line { container_id: source.topology_id.clone(), sequence, timestamp: entry.timestamp, stream: entry.stream, line: entry.line, truncated: entry.truncated, late: false };
                                sequence += 1;
                                if !send_project_event(&sender, event, &shutdown, authenticated, session_token.as_deref(), &sessions).await { break; }
                            }
                            Some(Err(error)) => { let _ = send_project_event(&sender, ProjectFollowEvent::SourceStatus { container_id: source.topology_id.clone(), state: follow_source_state(&error), code: Some(follow_source_code(&error)) }, &shutdown, authenticated, session_token.as_deref(), &sessions).await; break; }
                            None => { let _ = send_project_event(&sender, ProjectFollowEvent::SourceStatus { container_id: source.topology_id.clone(), state: "closed", code: None }, &shutdown, authenticated, session_token.as_deref(), &sessions).await; break; }
                        }
                    }
                }
            });
        }
        drop(event_sender);
        let mut batch = Vec::<ProjectFollowEvent>::new();
        let mut batch_started = None::<Instant>;
        let mut batch_bytes = 0usize;
        let mut highest = None::<OffsetDateTime>;
        let mut end_reason = None;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = sender.closed() => { follow_cancel.cancel(); heartbeat_stop.cancel(); break; }
                _ = shutdown.cancelled() => { end_reason = Some("server_shutdown"); follow_cancel.cancel(); heartbeat_stop.cancel(); break; }
                _ = tick.tick() => {
                    if !batch.is_empty() && batch_started.is_some_and(|started| started.elapsed() >= Duration::from_millis(500))
                        && !flush_project_batch(&sender, &mut batch, &mut batch_started, &mut batch_bytes, &mut highest, &follow_cancel, authenticated, session_token.as_deref(), &sessions).await {
                        end_reason = Some("client_too_slow"); follow_cancel.cancel(); break;
                    }
                }
                event = event_receiver.recv() => match event {
                    Some(event @ ProjectFollowEvent::Line { .. }) => {
                        let event_bytes = serde_json::to_vec(&event).map_or(64 * 1024, |json| json.len());
                        if !batch.is_empty() && batch_bytes + event_bytes > 256 * 1024
                            && !flush_project_batch(&sender, &mut batch, &mut batch_started, &mut batch_bytes, &mut highest, &follow_cancel, authenticated, session_token.as_deref(), &sessions).await {
                            end_reason = Some("client_too_slow"); follow_cancel.cancel(); break;
                        }
                        if batch.is_empty() { batch_started = Some(Instant::now()); }
                        batch_bytes += event_bytes;
                        batch.push(event);
                        if (batch.len() >= 128 || batch_bytes >= 256 * 1024)
                            && !flush_project_batch(&sender, &mut batch, &mut batch_started, &mut batch_bytes, &mut highest, &follow_cancel, authenticated, session_token.as_deref(), &sessions).await {
                            end_reason = Some("client_too_slow"); follow_cancel.cancel(); break;
                        }
                    }
                    Some(event @ ProjectFollowEvent::End { reason }) => {
                        follow_cancel.cancel();
                        if !batch.is_empty() {
                            let batch_cancel = CancellationToken::new();
                            if !flush_project_batch(&sender, &mut batch, &mut batch_started, &mut batch_bytes, &mut highest, &batch_cancel, authenticated, session_token.as_deref(), &sessions).await { end_reason = Some("client_too_slow"); follow_cancel.cancel(); break; }
                        }
                        if !write_project_event(&sender, event, &CancellationToken::new(), authenticated, session_token.as_deref(), &sessions).await { follow_cancel.cancel(); break; }
                        end_reason = Some(reason);
                        break;
                    }
                    Some(event) => { if !write_project_event(&sender, event, &follow_cancel, authenticated, session_token.as_deref(), &sessions).await { follow_cancel.cancel(); break; } }
                    None => { if !follow_cancel.is_cancelled() { end_reason = Some("all_sources_closed"); } break; }
                },
                joined = workers.join_next(), if !workers.is_empty() => { let _ = joined; if workers.is_empty() { heartbeat_stop.cancel(); } }
            }
        }
        if !batch.is_empty()
            && !sender.is_closed()
            && !follow_cancel.is_cancelled()
            && !flush_project_batch(
                &sender,
                &mut batch,
                &mut batch_started,
                &mut batch_bytes,
                &mut highest,
                &CancellationToken::new(),
                authenticated,
                session_token.as_deref(),
                &sessions,
            )
            .await
        {
            end_reason = Some("client_too_slow");
        }
        follow_cancel.cancel();
        heartbeat_stop.cancel();
        let _ = heartbeat.await;
        if let Some(reason) = end_reason
            && !matches!(reason, "duration_limit")
        {
            let _ = write_project_event(
                &sender,
                ProjectFollowEvent::End { reason },
                &CancellationToken::new(),
                authenticated,
                session_token.as_deref(),
                &sessions,
            )
            .await;
        }
    });
    let inner = Box::pin(stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|item| (Ok::<_, io::Error>(item), receiver))
    }));
    let body = ProjectPermitStream {
        inner,
        _permit: _request_permit,
        cancel: body_cancel,
        authenticated: config.auth.is_some(),
        session_token: auth::session_token(&request),
        sessions: body_sessions,
    };
    Ok(HttpResponse::Ok()
        .insert_header((CONTENT_TYPE, "application/x-ndjson"))
        .insert_header((CACHE_CONTROL, "no-store"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(body))
}

/// Project response stream that keeps its request permit and cancels workers when dropped.
struct ProjectPermitStream {
    inner: futures_util::stream::BoxStream<'static, Result<web::Bytes, io::Error>>,
    _permit: OwnedSemaphorePermit,
    cancel: CancellationToken,
    authenticated: bool,
    session_token: Option<String>,
    sessions: Sessions,
}

impl Stream for ProjectPermitStream {
    type Item = Result<web::Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.authenticated
            && !self
                .session_token
                .as_deref()
                .is_some_and(|token| auth::session_token_valid(token, &self.sessions))
        {
            self.cancel.cancel();
            return Poll::Ready(None);
        }
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for ProjectPermitStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn send_project_event(
    sender: &mpsc::Sender<ProjectFollowEvent>,
    event: ProjectFollowEvent,
    shutdown: &CancellationToken,
    authenticated: bool,
    session_token: Option<&str>,
    sessions: &Sessions,
) -> bool {
    if shutdown.is_cancelled()
        || (authenticated
            && !session_token.is_some_and(|token| auth::session_token_valid(token, sessions)))
    {
        return false;
    }
    tokio::select! { _ = shutdown.cancelled() => false, result = tokio::time::timeout(Duration::from_secs(2), sender.send(event)) => matches!(result, Ok(Ok(()))) }
}

async fn write_project_event(
    sender: &mpsc::Sender<web::Bytes>,
    event: ProjectFollowEvent,
    cancel: &CancellationToken,
    authenticated: bool,
    session_token: Option<&str>,
    sessions: &Sessions,
) -> bool {
    if cancel.is_cancelled()
        || (authenticated
            && !session_token.is_some_and(|token| auth::session_token_valid(token, sessions)))
    {
        return false;
    }
    let Ok(mut line) = serde_json::to_string(&event) else {
        return false;
    };
    line.push('\n');
    tokio::select! { _ = cancel.cancelled() => false, result = tokio::time::timeout(Duration::from_secs(2), sender.send(web::Bytes::from(line))) => matches!(result, Ok(Ok(()))) }
}

#[allow(clippy::too_many_arguments)]
async fn flush_project_batch(
    sender: &mpsc::Sender<web::Bytes>,
    batch: &mut Vec<ProjectFollowEvent>,
    started: &mut Option<Instant>,
    bytes: &mut usize,
    highest: &mut Option<OffsetDateTime>,
    cancel: &CancellationToken,
    authenticated: bool,
    session_token: Option<&str>,
    sessions: &Sessions,
) -> bool {
    batch.sort_by(|left, right| match (left, right) {
        (
            ProjectFollowEvent::Line {
                container_id: left_id,
                sequence: left_seq,
                timestamp: left_ts,
                ..
            },
            ProjectFollowEvent::Line {
                container_id: right_id,
                sequence: right_seq,
                timestamp: right_ts,
                ..
            },
        ) => project_entry_key_cmp(
            left_ts.as_deref(),
            left_id,
            *left_seq,
            right_ts.as_deref(),
            right_id,
            *right_seq,
        ),
        _ => std::cmp::Ordering::Equal,
    });
    for event in batch.drain(..) {
        let event = match event {
            ProjectFollowEvent::Line {
                container_id,
                sequence,
                timestamp,
                stream,
                line,
                truncated,
                ..
            } => {
                let instant = timestamp.as_deref().and_then(|value| {
                    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                        .ok()
                });
                let late = instant
                    .zip(*highest)
                    .is_some_and(|(instant, high)| instant < high);
                if let Some(instant) = instant
                    && highest.is_none_or(|high| instant > high)
                {
                    *highest = Some(instant);
                }
                ProjectFollowEvent::Line {
                    container_id,
                    sequence,
                    timestamp: instant.map(|value| {
                        value
                            .format(&time::format_description::well_known::Rfc3339)
                            .unwrap_or_default()
                    }),
                    stream,
                    line,
                    truncated,
                    late,
                }
            }
            other => other,
        };
        if authenticated
            && !session_token.is_some_and(|token| auth::session_token_valid(token, sessions))
        {
            cancel.cancel();
            *started = None;
            *bytes = 0;
            return false;
        }
        if !write_project_event(
            sender,
            event,
            cancel,
            authenticated,
            session_token,
            sessions,
        )
        .await
        {
            cancel.cancel();
            *started = None;
            *bytes = 0;
            return false;
        }
    }
    *started = None;
    *bytes = 0;
    true
}

fn follow_source_state(error: &DockerError) -> &'static str {
    match error {
        DockerError::LogsUnsupported => "unsupported",
        DockerError::RateLimited => "rate_limited",
        _ => "unavailable",
    }
}
fn follow_source_code(error: &DockerError) -> &'static str {
    match error {
        DockerError::LogsUnsupported => "logs_unsupported",
        DockerError::RateLimited => "too_many_requests",
        _ => "docker_unavailable",
    }
}

fn project_history_state(error: &DockerError) -> &'static str {
    match error {
        DockerError::LogsUnsupported => "unsupported",
        DockerError::RateLimited => "rate_limited",
        _ => "unavailable",
    }
}

struct ProjectSourceRead {
    source: ProjectContainer,
    state: &'static str,
    entries: Vec<ProjectLogEntry>,
    truncated: bool,
}

async fn read_project_history_source(
    docker: DockerClient,
    engine_id: String,
    source: ProjectContainer,
    limit: usize,
) -> ProjectSourceRead {
    let mut entries = VecDeque::<(ProjectLogEntry, usize)>::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    let collected = tokio::time::timeout(PROJECT_HISTORY_SOURCE_DEADLINE, async {
        let logs = docker
            .project_container_logs(&engine_id, &source.raw_id, &limit.min(200).to_string())
            .await?;
        let mut logs = logs.enumerate();
        while let Some((sequence, item)) = logs.next().await {
            let entry = item?;
            let size = entry
                .line
                .len()
                .saturating_add(entry.stream.len())
                .saturating_add(64);
            if size > PROJECT_HISTORY_SOURCE_BYTES {
                truncated = true;
                continue;
            }
            while entries.len() >= limit || bytes + size > PROJECT_HISTORY_SOURCE_BYTES {
                let Some((_, discarded_bytes)) = entries.pop_front() else {
                    break;
                };
                bytes -= discarded_bytes;
                truncated = true;
            }
            bytes += size;
            entries.push_back((
                ProjectLogEntry {
                    container_id: source.topology_id.clone(),
                    sequence,
                    timestamp: entry.timestamp.filter(|value| {
                        time::OffsetDateTime::parse(
                            value,
                            &time::format_description::well_known::Rfc3339,
                        )
                        .is_ok()
                    }),
                    stream: entry.stream,
                    line: entry.line,
                    truncated: entry.truncated,
                },
                size,
            ));
            truncated |= entry.truncated;
        }
        Ok::<_, DockerError>(())
    })
    .await;
    let state = match collected {
        Ok(Ok(())) if truncated => "truncated",
        Ok(Ok(())) => "ok",
        Ok(Err(error)) => project_history_state(&error),
        Err(_) => "timeout",
    };
    ProjectSourceRead {
        source,
        state,
        entries: entries.into_iter().map(|(entry, _)| entry).collect(),
        truncated,
    }
}

fn project_entry_instant(entry: &ProjectLogEntry) -> Option<OffsetDateTime> {
    entry.timestamp.as_deref().and_then(|value| {
        OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
    })
}

fn project_entry_cmp(left: &ProjectLogEntry, right: &ProjectLogEntry) -> std::cmp::Ordering {
    project_entry_key_cmp(
        left.timestamp.as_deref(),
        &left.container_id,
        left.sequence,
        right.timestamp.as_deref(),
        &right.container_id,
        right.sequence,
    )
}

fn project_entry_key_cmp(
    left_timestamp: Option<&str>,
    left_id: &str,
    left_sequence: usize,
    right_timestamp: Option<&str>,
    right_id: &str,
    right_sequence: usize,
) -> std::cmp::Ordering {
    let instant = |value: Option<&str>| {
        value.and_then(|text| {
            OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
        })
    };
    instant(left_timestamp)
        .cmp(&instant(right_timestamp))
        .then_with(|| left_id.cmp(right_id))
        .then_with(|| left_sequence.cmp(&right_sequence))
}

fn round_robin_undated(
    mut groups: HashMap<String, Vec<ProjectLogEntry>>,
    cap: usize,
    mut bytes_left: usize,
) -> Vec<ProjectLogEntry> {
    for entries in groups.values_mut() {
        entries.sort_by_key(|entry| entry.sequence);
    }
    let mut ids = groups.keys().cloned().collect::<Vec<_>>();
    ids.sort();
    let mut selected = HashMap::<String, Vec<ProjectLogEntry>>::new();
    let mut remaining = cap;
    while remaining > 0 {
        let mut advanced = false;
        for id in &ids {
            if remaining == 0 {
                break;
            }
            if let Some(entry) = groups.get_mut(id).and_then(Vec::pop) {
                let cost = serde_json::to_vec(&entry)
                    .map_or(bytes_left.saturating_add(1), |bytes| {
                        bytes.len().saturating_add(1)
                    });
                if cost > bytes_left {
                    continue;
                }
                bytes_left -= cost;
                selected.entry(id.clone()).or_default().push(entry);
                remaining -= 1;
                advanced = true;
            }
        }
        if !advanced {
            break;
        }
    }
    let mut result = Vec::new();
    for id in ids {
        if let Some(mut entries) = selected.remove(&id) {
            entries.sort_by_key(|entry| entry.sequence);
            result.extend(entries);
        }
    }
    result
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
pub async fn health(
    docker_client: web::Data<DockerClient>,
    config: web::Data<Config>,
) -> ActixResult<HttpResponse> {
    let docker_reachable = tokio::time::timeout(Duration::from_secs(5), docker_client.ping())
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false);

    let status = if docker_reachable {
        "healthy"
    } else {
        "degraded"
    };
    let health_resp = if config.auth.is_some() {
        serde_json::json!({"status": status})
    } else {
        serde_json::json!({
            "status": status,
            "docker": docker_reachable,
            "service": "docker-web-api",
            "timestamp": timestamp_now(),
            "version": env!("CARGO_PKG_VERSION")
        })
    };

    Ok(HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .json(health_resp))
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
    config: web::Data<Config>,
) -> ActixResult<HttpResponse> {
    let (snapshot, (volumes, volume_inventory_degraded)) = tokio::join!(
        docker_client.refresh_topology(),
        docker_client.list_volumes(),
    );
    match snapshot {
        Ok((containers, networks, hosts)) => {
            log::info!(
                "Successfully retrieved {} containers and {} networks",
                containers.len(),
                networks.len()
            );

            let inventory = Arc::new(containers);
            let mut edges = topology_edges(inventory.as_ref(), &networks);
            edges.extend(mount_edges(inventory.as_ref(), &volumes));
            let online_host_ids = hosts
                .iter()
                .filter(|host| host.online)
                .map(|host| host.id.clone())
                .collect::<HashSet<_>>();
            let loaded = if config.compose_sources.is_empty() {
                Ok((Vec::new(), Vec::new(), Vec::new()))
            } else {
                let semaphore = COMPOSE_LOADER_PERMITS
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
                    .clone();
                match semaphore.try_acquire_owned() {
                    Err(_) => Err("Compose loader is at capacity"),
                    Ok(permit) => {
                        let sources = config.compose_sources.clone();
                        let inventory = Arc::clone(&inventory);
                        let online_host_ids = online_host_ids.clone();
                        let task = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            crate::compose::planned_services(
                                &sources,
                                inventory.as_ref(),
                                &online_host_ids,
                            )
                        });
                        match tokio::time::timeout(Duration::from_millis(500), task).await {
                            Ok(Ok(result)) => Ok(result),
                            Ok(Err(_)) => Err("Compose loader failed"),
                            Err(_) => {
                                Err("Compose source loading exceeded the 500 ms request deadline")
                            }
                        }
                    }
                }
            };
            let (planned_services, compose_dependencies, compose_diagnostics) = match loaded {
                Ok(result) => result,
                Err(error) => {
                    log::error!("Compose source loader failed: {error}");
                    (
                        Vec::new(),
                        Vec::new(),
                        vec![crate::compose::ComposeDiagnostic {
                            host_id: None,
                            project: String::new(),
                            source: String::new(),
                            error: error.into(),
                        }],
                    )
                }
            };

            let default_engine_id = docker_client.default_engine_id().to_owned();
            let default_inventory_available = hosts
                .iter()
                .any(|host| host.id == default_engine_id && host.online);
            let proxy_routes_loaded = if config.proxy_route_sources.is_empty() {
                Ok((Vec::new(), Vec::new()))
            } else {
                let semaphore = PROXY_ROUTE_LOADER_PERMITS
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
                    .clone();
                match semaphore.try_acquire_owned() {
                    Err(_) => Err("Reverse-proxy source loader is at capacity"),
                    Ok(permit) => {
                        let sources = config.proxy_route_sources.clone();
                        let visibility = config.proxy_route_visibility.clone();
                        let engine_id = default_engine_id.clone();
                        let inventory = Arc::clone(&inventory);
                        let networks = networks.clone();
                        let task = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            let route_containers: Vec<_> = if default_inventory_available {
                                inventory
                                    .iter()
                                    .filter(|container| {
                                        container.host_id.as_deref() == Some(&engine_id)
                                    })
                                    .cloned()
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            let route_networks: Vec<_> = if default_inventory_available {
                                networks
                                    .iter()
                                    .filter(|network| {
                                        network.host_id.as_deref() == Some(&engine_id)
                                    })
                                    .cloned()
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            crate::proxy_routes::collect(
                                &sources,
                                &route_containers,
                                &route_networks,
                                &visibility,
                                &engine_id,
                                default_inventory_available,
                            )
                        });
                        match tokio::time::timeout(Duration::from_millis(500), task).await {
                            Ok(Ok(result)) => Ok(result),
                            _ => Err("Reverse-proxy source loading exceeded its request budget"),
                        }
                    }
                }
            };
            let (mut proxy_routes, proxy_route_sources) = match proxy_routes_loaded {
                Ok(result) => result,
                Err(error) => {
                    log::warn!("Reverse-proxy sources unavailable: {error}");
                    (
                        Vec::new(),
                        vec![crate::proxy_routes::ProxyRouteSourceStatus {
                            engine_id: docker_client.default_engine_id().to_owned(),
                            provider: "configured".into(),
                            proxy_id: None,
                            source: "Reverse-proxy configuration".into(),
                            state: "unavailable".into(),
                            observed_at: None,
                            diagnostic: Some(
                                "Configured reverse-proxy sources exceeded the processing budget."
                                    .into(),
                            ),
                            files_seen: None,
                            files_skipped: None,
                        }],
                    )
                }
            };
            let published_bindings =
                crate::published_bindings::PublishedBindingIndex::new(&hosts, &inventory);
            for route in &mut proxy_routes {
                if !route.published_lookup_allowed
                    || !route.enabled
                    || route.freshness != "fresh"
                    || route.resolution != "external"
                {
                    continue;
                }
                match published_bindings.lookup(&route.upstream.host, route.upstream.port) {
                    crate::published_bindings::Lookup::Resolved(backend) => {
                        route.resolution = "resolved".into();
                        route.backend = Some(backend);
                    }
                    crate::published_bindings::Lookup::Ambiguous => {
                        route.resolution = "ambiguous".into();
                        route.diagnostic = Some("Published backend binding is ambiguous.".into());
                    }
                    crate::published_bindings::Lookup::Unavailable => {
                        route.resolution = "unresolved".into();
                        route.diagnostic =
                            Some("Published backend Engine or container is unavailable.".into());
                    }
                    crate::published_bindings::Lookup::NotFound => {
                        route.diagnostic = Some(
                            "No unique configured TCP published binding matches this upstream."
                                .into(),
                        );
                    }
                }
            }
            let (mut application_references, mut application_reference_diagnostics) =
                crate::application_references::collect(
                    &inventory,
                    &networks,
                    &hosts,
                    &published_bindings,
                );
            crate::application_references::collect_inferred(
                config.as_ref(),
                crate::application_references::InferenceContext {
                    docker: docker_client.as_ref(),
                    containers: &inventory,
                    networks: &networks,
                    engines: &hosts,
                    published: &published_bindings,
                },
                &mut application_references,
                &mut application_reference_diagnostics,
            )
            .await;
            let exposures = exposure_rows(
                inventory.as_ref(),
                &proxy_routes,
                &hosts,
                &default_engine_id,
                &config.exposure_lan_networks,
            );
            let (host_listener_sources, host_listeners) = host_listener_projection(
                config.as_ref(),
                docker_client.as_ref(),
                &inventory,
                &hosts,
            )
            .await;

            let topology = serde_json::json!({
                "containers": inventory.as_ref(),
                "networks": networks,
                "volumes": volumes,
                "volume_inventory_degraded": volume_inventory_degraded,
                "health_inventory_degraded": inventory.iter().any(|container| {
                    matches!(container.state.as_deref(), Some("running" | "paused" | "restarting"))
                        && matches!(container.health, Some(crate::docker::ContainerHealth::Unknown))
                }),
                "edges": edges,
                "planned_services": planned_services,
                "compose_diagnostics": compose_diagnostics,
                "compose_dependencies": compose_dependencies,
                "application_references": application_references,
                "application_reference_diagnostics": application_reference_diagnostics,
                "proxy_routes": proxy_routes,
                "proxy_route_sources": proxy_route_sources,
                "proxy_route_visibility": config.proxy_route_visibility,
                "exposures": exposures,
                "host_listener_sources": host_listener_sources,
                "host_listeners": host_listeners,
                "hosts": hosts,
                "timestamp": timestamp_now()
            });

            Ok(HttpResponse::Ok()
                .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
                .json(topology))
        }
        Err(error) => {
            log::error!("Failed to retrieve complete Docker topology: {}", error);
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
    if !valid_container_id(&container_id) {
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

    let engine_id = query
        .engine_id
        .as_deref()
        .unwrap_or(docker_client.default_engine_id());
    let mut logs = match docker_client
        .container_logs(engine_id, &container_id, false, &tail.to_string())
        .await
    {
        Ok(logs) => logs,
        Err(error) => return Ok(logs_error_response(&error)),
    };
    let mut entries = Vec::new();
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

/// Return a bounded, source-aware merge of recent logs from one Compose project.
pub async fn get_project_logs(
    docker_client: web::Data<DockerClient>,
    request: HttpRequest,
) -> ActixResult<HttpResponse> {
    let query = match parse_project_history_query(&request) {
        Ok(query) => query,
        Err(message) => return Ok(invalid_request_response(message)),
    };
    if !docker_client.has_engine(&query.engine_id) {
        return Ok(project_history_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Unknown Engine",
        ));
    }
    let permits = PROJECT_HISTORY_PERMITS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(PROJECT_HISTORY_MAX_REQUESTS)));
    let _permit = match permits.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return Ok(project_history_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_log_requests",
                "Too many project log requests are active",
            ));
        }
    };
    let request_started = Instant::now();
    let inventory = tokio::time::timeout(
        PROJECT_HISTORY_SOURCE_DEADLINE,
        docker_client.project_containers(
            &query.engine_id,
            &query.project,
            query.services.as_deref(),
        ),
    )
    .await;
    let selected = match inventory {
        Ok(Ok(selected)) => selected,
        Ok(Err(_)) => {
            return Ok(project_history_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "docker_unavailable",
                "Docker inventory is unavailable",
            ));
        }
        Err(_) => {
            return Ok(project_history_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "docker_unavailable",
                "Docker inventory timed out",
            ));
        }
    };
    if selected.is_empty() {
        return Ok(project_history_error(
            StatusCode::NOT_FOUND,
            "project_scope_not_found",
            "No matching Compose project or requested service was found on this Engine",
        ));
    }
    if selected.len() > PROJECT_HISTORY_SOURCE_LIMIT {
        return Ok(HttpResponse::UnprocessableEntity()
            .insert_header((CACHE_CONTROL, "no-store"))
            .json(serde_json::json!({"error":"Project source limit","code":"project_source_limit","message":"Narrow the project logs by selecting fewer services","selected":selected.len(),"max":PROJECT_HISTORY_SOURCE_LIMIT,"timestamp":timestamp_now()})));
    }
    let sources = selected
        .iter()
        .map(|source| ProjectLogSource {
            container_id: source.topology_id.clone(),
            container_name: source.name.clone(),
            service: source.service.clone(),
            state: source.state.clone(),
        })
        .collect::<Vec<_>>();
    let limit = query.limit;
    let reads = futures_util::stream::iter(selected.into_iter().map(|source| {
        let docker = docker_client.get_ref().clone();
        let engine_id = query.engine_id.clone();
        async move { read_project_history_source(docker, engine_id, source, limit).await }
    }))
    .buffer_unordered(2);
    let deadline = request_started + PROJECT_HISTORY_DEADLINE;
    futures_util::pin_mut!(reads);
    let mut collected = Vec::new();
    while let Ok(Some(read)) = tokio::time::timeout_at(deadline, reads.next()).await {
        collected.push(read);
    }
    let finished_ids = collected
        .iter()
        .map(|read| read.source.topology_id.as_str())
        .collect::<HashSet<_>>();
    let mut statuses = collected
        .iter()
        .map(|read| ProjectLogSourceStatus {
            container_id: read.source.topology_id.clone(),
            container_name: read.source.name.clone(),
            service: read.source.service.clone(),
            state: read.state,
        })
        .collect::<Vec<_>>();
    for source in &sources {
        if !finished_ids.contains(source.container_id.as_str()) {
            statuses.push(ProjectLogSourceStatus {
                container_id: source.container_id.clone(),
                container_name: source.container_name.clone(),
                service: source.service.clone(),
                state: "timeout",
            });
        }
    }
    statuses.sort_by(|left, right| left.container_id.cmp(&right.container_id));
    let truncated = collected.iter().any(|source| source.truncated);
    let all_entries = collected
        .into_iter()
        .flat_map(|read| read.entries)
        .collect::<Vec<_>>();
    let (mut dated, undated): (Vec<_>, Vec<_>) = all_entries
        .into_iter()
        .partition(|entry| project_entry_instant(entry).is_some());
    let mut undated_groups = HashMap::<String, Vec<ProjectLogEntry>>::new();
    for entry in undated {
        undated_groups
            .entry(entry.container_id.clone())
            .or_default()
            .push(entry);
    }
    dated.sort_by(project_entry_cmp);
    let complete = statuses.iter().all(|source| source.state == "ok");
    let undated_total = undated_groups.values().map(Vec::len).sum::<usize>();
    let mut response = ProjectLogsHistoryResponse {
        engine_id: query.engine_id.clone(),
        project: query.project,
        fetched_at: timestamp_now(),
        complete,
        truncated,
        sources: statuses,
        entries: Vec::new(),
        undated_entries: Vec::new(),
    };
    let envelope_bytes =
        serde_json::to_vec(&response).map_or(PROJECT_HISTORY_RESPONSE_BYTES, |body| body.len());
    let mut bytes_left = PROJECT_HISTORY_RESPONSE_BYTES.saturating_sub(envelope_bytes);
    let mut count_left = query.limit;
    let mut entries = Vec::new();
    for entry in dated.into_iter().rev() {
        if count_left == 0 {
            response.truncated = true;
            break;
        }
        let cost = serde_json::to_vec(&entry).map_or(bytes_left.saturating_add(1), |body| {
            body.len().saturating_add(1)
        });
        if cost > bytes_left {
            response.truncated = true;
            break;
        }
        bytes_left -= cost;
        count_left -= 1;
        entries.push(entry);
    }
    entries.reverse();
    response.entries = entries;
    response.undated_entries = round_robin_undated(undated_groups, count_left.min(100), bytes_left);
    if response.undated_entries.len() < undated_total {
        response.truncated = true;
    }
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
    config: web::Data<Config>,
    sessions: web::Data<Sessions>,
    path: web::Path<String>,
    request: HttpRequest,
) -> ActixResult<HttpResponse> {
    let container_id = path.into_inner();
    if !valid_container_id(&container_id) {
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

    let engine_id = query
        .engine_id
        .as_deref()
        .unwrap_or(docker_client.default_engine_id());
    if let Err(error) = docker_client.probe_logs(engine_id, &container_id).await {
        log::warn!("Failed to probe logs for container {container_id}: {error}");
        return Ok(logs_error_response(&error));
    }

    let logs = match docker_client
        .container_logs(engine_id, &container_id, true, &tail.to_string())
        .await
    {
        Ok(logs) => logs,
        Err(error) => return Ok(logs_error_response(&error)),
    };
    let body =
        ndjson_stream(logs, permit, log_stream_state.shutdown_token()).take_while(move |_| {
            std::future::ready(config.auth.is_none() || auth::session_valid(&request, &sessions))
        });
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

    Ok(HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .json(config_resp))
}

/// Read recent sanitized host and container alerts.
pub async fn get_alerts(store: web::Data<AlertStore>) -> ActixResult<HttpResponse> {
    Ok(HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .json(store.snapshot().await))
}

/// Return one bounded stats sample for a selected container on a configured engine.
pub async fn get_container_metrics(
    request: HttpRequest,
    path: web::Path<(String, String)>,
    docker_client: web::Data<DockerClient>,
) -> ActixResult<HttpResponse> {
    let (engine_id, container_id) = path.into_inner();
    if !request.query_string().is_empty() {
        return Ok(HttpResponse::BadRequest()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .finish());
    }
    if !docker_client.has_engine(&engine_id) || !valid_container_id(&container_id) {
        return Ok(HttpResponse::NotFound()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .finish());
    }
    let metrics = docker_client
        .container_metrics(&engine_id, &container_id)
        .await;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(metrics))
}

/// Register all API routes under the given service config scope.
pub fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/health", web::get().to(health))
        .route("/alerts", web::get().to(get_alerts))
        .route("/config", web::get().to(get_config))
        .route(
            "/engines/{engine_id}/containers/{id}/metrics",
            web::get().to(get_container_metrics),
        )
        .route("/containers", web::get().to(get_containers))
        .route("/containers/{id}/logs", web::get().to(get_container_logs))
        .route("/project-logs", web::get().to(get_project_logs))
        .route("/project-logs/stream", web::get().to(follow_project_logs))
        .route(
            "/containers/{id}/logs/stream",
            web::get().to(follow_container_logs),
        )
        .route("/networks", web::get().to(get_networks))
        .route("/topology", web::get().to(get_network_topology))
        .route("/topology/events", web::get().to(topology_events));
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::docker::{ContainerNetworkInfo, IpamConfigInfo, PortInfo};

    fn network(id: &str, name: &str) -> NetworkInfo {
        NetworkInfo {
            host_id: None,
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
            host_id: None,
            id: id.to_string(),
            name: id.to_string(),
            image: "alpine:3.20".to_string(),
            compose_project: None,
            compose_service: None,
            proxy_labels: HashMap::new(),
            application_references: Vec::new(),
            application_reference_errors: Vec::new(),
            application_reference_limit: false,
            compose_oneoff: false,
            status: "Up 1 minute".to_string(),
            state: state.map(str::to_string),
            health: None,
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
            mounts: Vec::new(),
        }
    }

    fn edge_set(edges: Vec<Edge>) -> HashSet<(String, String)> {
        edges
            .into_iter()
            .map(|edge| (edge.source, edge.target))
            .collect()
    }

    #[test]
    fn project_history_undated_selection_is_fair_and_keeps_each_source_order() {
        // GIVEN two sources with three undated lines each, newest sequence first in each source.
        let mut groups = HashMap::new();
        for id in ["a", "b"] {
            groups.insert(
                id.to_owned(),
                (0..3)
                    .map(|sequence| ProjectLogEntry {
                        container_id: id.to_owned(),
                        sequence,
                        timestamp: None,
                        stream: "stdout".to_owned(),
                        line: format!("{id}-{sequence}"),
                        truncated: false,
                    })
                    .collect(),
            );
        }

        // WHEN retention allows four records.
        let selected = round_robin_undated(groups, 4, 100_000);

        // THEN sources share the budget round-robin, each retaining its newest records in local order.
        assert_eq!(
            selected
                .iter()
                .map(|entry| (entry.container_id.as_str(), entry.sequence))
                .collect::<Vec<_>>(),
            vec![("a", 1), ("a", 2), ("b", 1), ("b", 2)]
        );
    }

    #[test]
    fn project_history_comparator_compares_offset_instants_and_breaks_ties_by_source() {
        // GIVEN timestamps with different textual offsets that represent the same instant.
        let make = |id: &str, timestamp: &str, sequence| ProjectLogEntry {
            container_id: id.to_owned(),
            sequence,
            timestamp: Some(timestamp.to_owned()),
            stream: "stdout".to_owned(),
            line: String::new(),
            truncated: false,
        };
        let utc = make("b", "2026-12-31T12:00:00Z", 0);
        let offset = make("a", "2026-12-31T14:00:00+02:00", 4);

        // WHEN the merge comparator compares them.
        // THEN numeric instants tie and the scoped source ID decides the order.
        assert_eq!(project_entry_cmp(&offset, &utc), std::cmp::Ordering::Less);
    }

    #[tokio::test]
    async fn flush_project_batch_out_of_order_arrival_marks_only_dated_late_lines() {
        // GIVEN a follower with a bounded response channel and an initially unordered batch.
        let (sender, mut receiver) = mpsc::channel(4);
        let sessions = Sessions::default();
        let cancel = CancellationToken::new();
        let mut highest = None;
        let mut started = Some(Instant::now());
        let mut bytes = 0;
        let event = |timestamp: &str, sequence, line: &str| ProjectFollowEvent::Line {
            container_id: "local:source".into(),
            sequence,
            timestamp: Some(timestamp.into()),
            stream: "stdout".into(),
            line: line.into(),
            truncated: false,
            late: false,
        };
        let mut batch = vec![
            event("2026-12-31T08:00:00.200+01:00", 0, "newer"),
            event("2026-12-31T07:00:00.100Z", 1, "earlier"),
        ];

        // WHEN two successive batches are flushed, including a delayed line and an invalid timestamp.
        for incoming in [
            None,
            Some(vec![
                event("2026-12-31T07:00:00.150Z", 2, "delayed"),
                event("2026-13-31T07:00:00Z", 3, "undated"),
            ]),
        ] {
            if let Some(incoming) = incoming {
                batch = incoming;
            }
            assert!(
                flush_project_batch(
                    &sender,
                    &mut batch,
                    &mut started,
                    &mut bytes,
                    &mut highest,
                    &cancel,
                    false,
                    None,
                    &sessions,
                )
                .await
            );
        }

        // THEN dated lines sort by instant within a batch and only the delayed dated line is late.
        let events: Vec<serde_json::Value> = (0..4)
            .map(|_| serde_json::from_slice(&receiver.try_recv().unwrap()).unwrap())
            .collect();
        assert_eq!(events[0]["line"], "earlier");
        assert_eq!(events[1]["line"], "newer");
        assert_eq!(events[2]["line"], "undated");
        assert!(events[2]["timestamp"].is_null());
        assert_eq!(events[2]["late"], false);
        assert_eq!(events[3]["line"], "delayed");
        assert_eq!(events[3]["late"], true);
    }

    #[test]
    fn project_history_query_validation_rejects_unknown_duplicates_and_invalid_services() {
        // GIVEN valid required scope fields.
        let valid = "engine_id=nas&project=media";

        // WHEN the query has duplicate or unknown keys, invalid list tokens, or oversized raw text.
        // THEN strict parsing rejects each malformed form and accepts valid encoded names.
        assert!(parse_project_history_query_string(&format!("{valid}&limit=10&limit=20")).is_err());
        assert!(parse_project_history_query_string(&format!("{valid}&unexpected=x")).is_err());
        assert!(parse_project_history_query_string(&format!("{valid}&services=api,,db")).is_err());
        assert!(parse_project_history_query_string(&format!("{valid}&services=api,api")).is_err());
        assert!(parse_project_history_query_string(&format!("{valid}&services=.api")).is_err());
        assert!(
            parse_project_history_query_string(&format!("{valid}&{}", "x".repeat(4096))).is_err()
        );
        let parsed =
            parse_project_history_query_string(&format!("{valid}&services=api.v1,db&limit=1000"))
                .expect("valid project log query");
        assert_eq!(
            parsed.services,
            Some(vec!["api.v1".to_owned(), "db".to_owned()])
        );
        assert_eq!(parsed.limit, 1000);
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
    fn missing_attachment_id_matches_same_named_network_on_each_host() {
        let mut alpha_network = network("alpha:shared-id", "shared");
        alpha_network.host_id = Some("alpha".into());
        let mut beta_network = network("beta:shared-id", "shared");
        beta_network.host_id = Some("beta".into());
        let networks = vec![alpha_network, beta_network];
        let mut alpha_container =
            container("alpha:container", Some("running"), &[("shared", None)]);
        alpha_container.host_id = Some("alpha".into());
        let mut beta_container = container("beta:container", Some("running"), &[("shared", None)]);
        beta_container.host_id = Some("beta".into());

        assert_eq!(
            edge_set(topology_edges(
                &[alpha_container, beta_container],
                &networks
            )),
            HashSet::from([
                ("alpha:container".into(), "alpha:shared-id".into()),
                ("beta:container".into(), "beta:shared-id".into()),
            ])
        );
    }

    #[test]
    fn missing_attachment_id_does_not_match_network_from_only_peer_host() {
        let mut beta_network = network("beta:shared-id", "shared");
        beta_network.host_id = Some("beta".into());
        let mut alpha_container =
            container("alpha:container", Some("running"), &[("shared", None)]);
        alpha_container.host_id = Some("alpha".into());

        assert!(topology_edges(&[alpha_container], &[beta_network]).is_empty());
    }

    #[test]
    fn explicit_network_id_is_resolved_within_container_host_when_ids_repeat() {
        let mut alpha_network = network("shared-id", "shared");
        alpha_network.host_id = Some("alpha".into());
        let mut beta_network = network("shared-id", "shared");
        beta_network.host_id = Some("beta".into());
        let mut alpha_container = container(
            "alpha:container",
            Some("running"),
            &[("other-name", Some("shared-id"))],
        );
        alpha_container.host_id = Some("alpha".into());

        assert_eq!(
            edge_set(topology_edges(
                &[alpha_container],
                &[alpha_network, beta_network]
            )),
            HashSet::from([("alpha:container".into(), "shared-id".into())])
        );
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
