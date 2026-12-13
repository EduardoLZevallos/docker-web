use std::collections::{HashMap, HashSet};
use std::time::Duration;

use actix_web::{HttpRequest, http::header};
use actix_web::{HttpResponse, Result as ActixResult, web};
use futures_util::stream;
use serde::Serialize;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use time::OffsetDateTime;
use tokio::sync::broadcast;

use crate::alerts::AlertStore;
use crate::auth::{self, Sessions};
use crate::config::Config;
use crate::docker::{ContainerInfo, DockerClient, NetworkInfo, TopologyEvent};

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
    let authenticated = config.auth.is_some();
    let request = request.clone();
    let stream = stream::unfold(
        (
            receiver,
            request,
            sessions.get_ref().clone(),
            authenticated,
            tokio::time::interval(Duration::from_secs(1)),
            true,
            shutdown.get_ref().clone(),
        ),
        |(mut receiver, request, sessions, authenticated, mut heartbeat, initial, mut shutdown)| async move {
            if initial {
                if *shutdown.borrow()
                    || (authenticated && !auth::session_valid(&request, &sessions))
                {
                    return None;
                }
                let event = TopologyEvent {
                    engine_id: "default".into(),
                    kind: "reconcile",
                    resource_id: None,
                    reconcile: true,
                };
                let frame = format!(
                    "event: invalidate\ndata: {}\n\n",
                    serde_json::to_string(&event).unwrap_or_else(|_| "{}".into())
                );
                return Some((
                    Ok::<_, actix_web::Error>(web::Bytes::from(frame)),
                    (
                        receiver,
                        request,
                        sessions,
                        authenticated,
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
                        return Some((Ok::<_, actix_web::Error>(web::Bytes::from_static(b": keepalive\n\n")), (receiver, request, sessions, authenticated, heartbeat, false, shutdown)));
                    }
                    _ = shutdown.changed() => { if *shutdown.borrow() { return None; } }
                    message = receiver.recv() => match message {
                        Ok(event) => {
                            if authenticated && !auth::session_valid(&request, &sessions) { return None; }
                            let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_owned());
                            let frame = format!("event: invalidate\ndata: {data}\n\n");
                        return Some((Ok(web::Bytes::from(frame)), (receiver, request, sessions, authenticated, heartbeat, false, shutdown)));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if authenticated && !auth::session_valid(&request, &sessions) { return None; }
                            let event = TopologyEvent { engine_id: "default".into(), kind: "reconcile", resource_id: None, reconcile: true };
                            let frame = format!("event: invalidate\ndata: {}\n\n", serde_json::to_string(&event).unwrap_or_else(|_| "{}".into()));
                        return Some((Ok(web::Bytes::from(frame)), (receiver, request, sessions, authenticated, heartbeat, false, shutdown)));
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

fn ip_in_cidr(address: IpAddr, cidr: &str) -> bool {
    let Some((network, prefix)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(network) = network.parse::<IpAddr>() else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            u32::from(address) & mask == u32::from(network) & mask
        }
        (IpAddr::V6(address), IpAddr::V6(network)) if prefix <= 128 => {
            let a = u128::from(address);
            let n = u128::from(network);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            a & mask == n & mask
        }
        _ => false,
    }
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

fn classify_binding_host(
    host: &str,
    current: bool,
    lan_networks: &[crate::config::ExposureLanNetwork],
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
    if let Some(network) = lan_networks
        .iter()
        .find(|network| network.engine_id == "default" && ip_in_cidr(address, &network.cidr))
    {
        return ("lan", Some(network.cidr.clone()));
    }
    ("unknown", None)
}

#[derive(serde::Serialize)]
struct BindingEvidence {
    host_ip: Option<String>,
    published_port: u16,
    private_port: u16,
    protocol: String,
    lan_cidr: Option<String>,
}

#[derive(serde::Serialize)]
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
}

#[derive(serde::Serialize)]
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
    lan_networks: &[crate::config::ExposureLanNetwork],
) -> Vec<ExposureRow> {
    let mut rows = Vec::new();
    for container in containers {
        for (index, port) in container
            .ports
            .iter()
            .filter(|port| port.public.is_some())
            .enumerate()
        {
            let current = matches!(container.state.as_deref(), Some("running" | "paused"));
            let host = port.host_ip.as_deref().unwrap_or_default().trim();
            let (classification, lan_cidr) = classify_binding_host(host, current, lan_networks);
            let host_label = if host.is_empty() {
                "host IP unspecified".to_owned()
            } else {
                host.to_owned()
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
                id: format!("binding:{}:{}", container.id, index),
                engine_id: "default".into(),
                container_id: Some(container.id.clone()),
                container_name: Some(container.name.clone()),
                network_name: None,
                kind: "binding",
                classification,
                evidence,
                source: "Docker published port".into(),
                freshness: if current { "current" } else { "metadata" },
                binding: Some(BindingEvidence {
                    host_ip: port.host_ip.clone(),
                    published_port: port.public.unwrap_or_default(),
                    private_port: port.private,
                    protocol: port.protocol.clone(),
                    lan_cidr: lan_cidr.clone(),
                }),
                ingress: None,
            });
        }
    }
    for (route_index, route) in routes.iter().enumerate() {
        let resolved_container = route
            .container_id
            .as_ref()
            .and_then(|id| containers.iter().find(|container| &container.id == id));
        let current_container = resolved_container.is_some_and(|container| {
            matches!(container.state.as_deref(), Some("running" | "paused"))
        });
        let usable = route.enabled
            && route.freshness == "fresh"
            && route.resolution == "resolved"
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
                "route:{}:{}:{}:{}",
                route.provider, route.proxy_id, route.id, route_index
            ),
            engine_id: "default".into(),
            container_id: route.container_id.clone(),
            container_name: route.container_name.clone(),
            network_name: route.network_name.clone(),
            kind: "ingress",
            classification,
            evidence,
            source,
            freshness: if route.freshness == "stale"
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
            }),
        });
    }
    rows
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

fn docker_error_response() -> HttpResponse {
    let message = "Docker connection failed";
    let error_resp = serde_json::json!({
        "error": message,
        "message": message,
        "timestamp": timestamp_now()
    });
    HttpResponse::ServiceUnavailable()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .json(error_resp)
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
    let (containers_result, networks_result, volumes_result) = tokio::join!(
        docker_client.list_containers(),
        docker_client.list_networks(),
        docker_client.list_volumes()
    );

    match (containers_result, networks_result) {
        (Ok(containers), Ok(networks)) => {
            log::info!(
                "Successfully retrieved {} containers and {} networks",
                containers.len(),
                networks.len()
            );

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
                        let inventory = containers.clone();
                        let task = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            crate::compose::planned_services(&sources, &inventory)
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
                            project: String::new(),
                            source: String::new(),
                            error: error.into(),
                        }],
                    )
                }
            };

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
                        let inventory = containers.clone();
                        let network_inventory = networks.clone();
                        let task = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            crate::proxy_routes::collect(
                                &sources,
                                &inventory,
                                &network_inventory,
                                &visibility,
                            )
                        });
                        match tokio::time::timeout(Duration::from_millis(500), task).await {
                            Ok(Ok(result)) => Ok(result),
                            _ => Err("Reverse-proxy source loading exceeded its request budget"),
                        }
                    }
                }
            };
            let (proxy_routes, proxy_route_sources) = match proxy_routes_loaded {
                Ok(result) => result,
                Err(error) => {
                    log::warn!("Reverse-proxy sources unavailable: {error}");
                    (
                        Vec::new(),
                        vec![crate::proxy_routes::ProxyRouteSourceStatus {
                            provider: "configured".into(),
                            source: "Reverse-proxy configuration".into(),
                            state: "unavailable".into(),
                            observed_at: None,
                            diagnostic: Some(
                                "Configured reverse-proxy sources exceeded the processing budget."
                                    .into(),
                            ),
                        }],
                    )
                }
            };
            let exposures =
                exposure_rows(&containers, &proxy_routes, &config.exposure_lan_networks);

            let mut host_listener_sources = Vec::new();
            let mut host_listeners = Vec::new();
            for source in &config.host_listener_sources {
                let listener_permit = HOST_LISTENER_LOADER_PERMITS
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
                    .clone()
                    .try_acquire_owned();
                let Ok(permit) = listener_permit else {
                    host_listener_sources.push(crate::host_listeners::ListenerSourceStatus {
                        engine_id: source.engine_id.clone(),
                        state: "unavailable",
                        provenance: "observer",
                        sampled_at: None,
                    });
                    continue;
                };
                let path = source.path.clone();
                let engine_id = source.engine_id.clone();
                let collected = tokio::time::timeout(
                    Duration::from_millis(500),
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        crate::host_listeners::collect(std::path::Path::new(&path), &engine_id)
                    }),
                )
                .await;
                match collected {
                    Ok(Ok((mut status, mut listeners))) => {
                        for listener in &mut listeners {
                            let Some(id) = listener.container_id.as_deref() else {
                                continue;
                            };
                            let container = containers.iter().find(|container| {
                                container.id == id
                                    && container.network_mode.as_deref() == Some("host")
                                    && matches!(
                                        container.state.as_deref(),
                                        Some("running" | "paused")
                                    )
                            });
                            let inspected = docker_client.inspected_started_at(id).await;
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
                                listener.attribution = "attributed";
                                listener.container_name =
                                    container.map(|container| container.name.clone());
                            } else {
                                listener.container_id = None;
                                listener.container_name = None;
                            }
                        }
                        if listeners
                            .iter()
                            .any(|listener| listener.attribution == "unknown")
                        {
                            status.state = "unknown";
                        }
                        host_listener_sources.push(status);
                        host_listeners.extend(listeners);
                    }
                    _ => host_listener_sources.push(crate::host_listeners::ListenerSourceStatus {
                        engine_id: source.engine_id.clone(),
                        state: "unavailable",
                        provenance: "observer",
                        sampled_at: None,
                    }),
                }
            }
            for hint in &config.host_listener_hints {
                let matches: Vec<_> = containers
                    .iter()
                    .filter(|container| {
                        container.network_mode.as_deref() == Some("host")
                            && hint
                                .container_id
                                .as_deref()
                                .is_none_or(|id| container.id == id)
                            && hint
                                .container_name
                                .as_deref()
                                .is_none_or(|name| container.name == name)
                    })
                    .collect();
                if matches.len() == 1
                    && host_listeners.iter().any(|listener| {
                        listener.provenance == "observed"
                            && listener.attribution == "attributed"
                            && listener.container_id.as_deref() == Some(matches[0].id.as_str())
                            && listener.protocol == hint.protocol
                            && listener.address == hint.address
                            && listener.port == hint.port
                    })
                {
                    continue;
                }
                host_listeners.push(crate::host_listeners::HostListener {
                    engine_id: hint.engine_id.clone(),
                    container_id: (matches.len() == 1).then(|| matches[0].id.clone()),
                    container_name: hint
                        .container_name
                        .clone()
                        .or_else(|| (matches.len() == 1).then(|| matches[0].name.clone())),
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
                    attribution: if matches.len() == 1 {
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
                for container in &containers {
                    if container.network_mode.as_deref() != Some("host")
                        || !matches!(container.state.as_deref(), Some("running" | "paused"))
                    {
                        continue;
                    }
                    for (port, protocol) in &container.host_exposed_ports {
                        let has_current_binding = container.ports.iter().any(|binding| {
                            binding.public.is_some()
                                && binding.private == *port
                                && binding.protocol == *protocol
                        });
                        let has_stronger_listener = host_listeners.iter().any(|listener| {
                            listener.attribution == "attributed"
                                && listener.container_id.as_deref() == Some(container.id.as_str())
                                && listener.protocol == *protocol
                                && listener.port == *port
                        });
                        if *port > 0
                            && matches!(protocol.as_str(), "tcp" | "udp")
                            && !has_current_binding
                            && !has_stronger_listener
                        {
                            host_listeners.push(crate::host_listeners::HostListener {
                                engine_id: "default".into(),
                                container_id: Some(container.id.clone()),
                                container_name: Some(container.name.clone()),
                                protocol: protocol.clone(),
                                socket_state: None,
                                address: None,
                                address_family: None,
                                port: *port,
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

            let (volumes, volume_warning) = match volumes_result {
                Ok((volumes, warnings)) => (volumes, warnings),
                Err(error) => {
                    log::warn!("Volume inventory is unavailable: {error}");
                    (Vec::new(), true)
                }
            };
            let mut edges: Vec<serde_json::Value> = topology_edges(&containers, &networks)
                .into_iter().map(|edge| serde_json::json!({"source":edge.source,"target":edge.target,"kind":edge.kind})).collect();
            for container in &containers {
                for mount in &container.mounts {
                    if mount.kind == "volume"
                        && let Some(name) = mount
                            .name
                            .as_deref()
                            .filter(|name| volumes.iter().any(|volume| volume.name == *name))
                    {
                        edges.push(serde_json::json!({ "source": container.id, "target": name.to_string(), "kind": "mount", "destination": mount.destination, "read_only": mount.read_only }));
                    }
                }
            }
            let topology = serde_json::json!({
                "containers": containers,
                "networks": networks,
                "volumes": volumes,
                "volume_inventory_degraded": volume_warning,
                "health_inventory_degraded": containers.iter().any(|container| {
                    matches!(container.state.as_deref(), Some("running" | "paused" | "restarting"))
                        && matches!(container.health, Some(crate::docker::ContainerHealth::Unknown))
                }),
                "edges": edges,
                "planned_services": planned_services,
                "compose_diagnostics": compose_diagnostics,
                "compose_dependencies": compose_dependencies,
                "proxy_routes": proxy_routes,
                "proxy_route_sources": proxy_route_sources,
                "proxy_route_visibility": config.proxy_route_visibility,
                "exposures": exposures,
                "host_listener_sources": host_listener_sources,
                "host_listeners": host_listeners,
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

/// Return one bounded stats sample for a selected container on the default engine.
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
    if engine_id != "default"
        || container_id.len() != 64
        || !container_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(HttpResponse::NotFound()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .finish());
    }
    let metrics = docker_client.container_metrics(&container_id).await;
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
        .route("/networks", web::get().to(get_networks))
        .route("/topology", web::get().to(get_network_topology))
        .route("/topology/events", web::get().to(topology_events));
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::docker::{ContainerNetworkInfo, IpamConfigInfo, PortInfo};

    #[test]
    fn classify_binding_host_handles_mapped_and_inactive_addresses_conservatively() {
        // GIVEN a configured broad IPv4 LAN network and a specific binding
        let lan = vec![crate::config::ExposureLanNetwork {
            engine_id: "default".into(),
            cidr: "0.0.0.0/0".into(),
        }];

        // WHEN classifying saved or IPv4-mapped IPv6 Docker addresses
        // THEN inactive mappings and wildcard addresses remain unknown, while mapped loopback is loopback
        assert_eq!(
            classify_binding_host("192.168.1.4", false, &lan).0,
            "unknown"
        );
        assert_eq!(
            classify_binding_host("::ffff:0.0.0.0", true, &lan).0,
            "unknown"
        );
        assert_eq!(
            classify_binding_host("::ffff:127.0.0.1", true, &lan).0,
            "loopback"
        );
        let mapped_v6_lan = vec![crate::config::ExposureLanNetwork {
            engine_id: "default".into(),
            cidr: "::ffff:192.168.1.0/120".into(),
        }];
        assert_eq!(
            classify_binding_host("::ffff:192.168.1.4", true, &mapped_v6_lan).0,
            "lan"
        );
        assert_eq!(
            classify_binding_host("::ffff:192.168.1.4", true, &lan).0,
            "unknown"
        );
    }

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
            compose_project: None,
            compose_service: None,
            proxy_labels: HashMap::new(),
            status: "Up 1 minute".to_string(),
            state: state.map(str::to_string),
            health: None,
            network_mode: None,
            created: 1_700_000_000,
            ports: Vec::<PortInfo>::new(),
            host_exposed_ports: Vec::new(),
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
