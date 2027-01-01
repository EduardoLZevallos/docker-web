use std::collections::{HashMap, HashSet};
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
    ContainerInfo, DockerClient, DockerError, EngineStatus, NetworkInfo, TopologyEvent, VolumeInfo,
    valid_container_id,
};

use crate::logs::{LogEntry, LogStreamEvent, LogStreamState, LogsHistoryResponse};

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
