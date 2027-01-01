//! Read-only, opt-in reverse proxy route projection.

mod npm_config;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    net::IpAddr,
};

use serde::{Deserialize, Serialize};

use crate::{
    config::{ProxyRouteSource, ProxyRouteVisibility},
    docker::{ContainerInfo, NetworkInfo},
};

const MAX_EXPORT_BYTES: u64 = 1_048_576;
const MAX_ROUTES: usize = 2_000;

#[derive(Debug, Clone, Serialize)]
/// A sanitized reverse-proxy route and its conservative Docker resolution.
pub struct ProxyRoute {
    /// Stable Docker Engine whose authoritative inventory resolved this route.
    pub engine_id: String,
    /// Provider route identifier, scoped by provider and proxy identity.
    pub id: String,
    /// Supported provider key.
    pub provider: String,
    /// Configured stable proxy identity.
    pub proxy_id: String,
    /// Literal hostnames extracted from the source rule.
    pub hostnames: Vec<String>,
    /// Sanitized upstream authority.
    pub upstream: ProxyUpstream,
    /// Human-readable source provenance.
    pub source: String,
    /// Source freshness state.
    pub freshness: String,
    /// Whether source settings indicate that the route is enabled.
    pub enabled: bool,
    /// Resolution classification.
    pub resolution: String,
    /// Full Docker container ID only when target resolution is unique.
    pub container_id: Option<String>,
    /// Docker container name only when target resolution is unique.
    pub container_name: Option<String>,
    /// Docker network used for target resolution.
    pub network_name: Option<String>,
    /// Current backend identity and the evidence used to match it.
    pub backend: Option<ProxyRouteBackend>,
    /// Whether this route has a literal provider-supplied IP upstream.
    #[serde(skip)]
    pub published_lookup_allowed: bool,
    #[serde(skip)]
    matched_network_id: Option<String>,
    /// Fixed, sanitized explanation when a route cannot be interpreted.
    pub diagnostic: Option<String>,
    /// Explicit visibility intent supplied by the operator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
/// Backend evidence for an ingress route.
pub struct ProxyRouteBackend {
    /// Stable Engine containing the backend.
    pub engine_id: String,
    /// Full topology container identifier.
    pub container_id: String,
    /// Container display name.
    pub container_name: String,
    /// Full topology network identifier for an attachment match.
    pub network_id: Option<String>,
    /// Kind of evidence used to find the backend.
    pub match_kind: String,
    /// Published host binding evidence, absent for attachment matches.
    pub binding: Option<PublishedBindingEvidence>,
}

#[derive(Debug, Clone, Serialize)]
/// Published port binding that matched an external upstream.
pub struct PublishedBindingEvidence {
    pub host_ip: String,
    pub published_port: u16,
    pub private_port: u16,
    pub bind_kind: String,
}

#[derive(Debug, Clone, Serialize)]
/// Sanitized upstream protocol, host, and port.
pub struct ProxyUpstream {
    /// Upstream protocol or scheme.
    pub scheme: String,
    /// Upstream host or address.
    pub host: String,
    /// Upstream port, or zero when no safe port is available.
    pub port: u16,
}

#[derive(Debug, Clone, Serialize)]
/// Health and freshness status for one configured proxy source.
pub struct ProxyRouteSourceStatus {
    /// Stable Docker Engine from which the source was interpreted.
    pub engine_id: String,
    /// Supported provider key.
    pub provider: String,
    /// Configured proxy identity, absent for generic loader failures.
    pub proxy_id: Option<String>,
    /// Sanitized source description.
    pub source: String,
    /// Freshness or failure classification.
    pub state: String,
    /// Source generation timestamp when supplied.
    pub observed_at: Option<String>,
    /// Fixed, sanitized source diagnostic.
    pub diagnostic: Option<String>,
    /// Candidate rendered files observed by a directory scan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_seen: Option<usize>,
    /// Candidate rendered files skipped as unsupported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_skipped: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NpmExport {
    schema_version: u32,
    generated_at: String,
    proxy_hosts: Vec<NpmProxyHost>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NpmProxyHost {
    id: serde_json::Value,
    enabled: bool,
    domain_names: Vec<String>,
    forward_scheme: String,
    forward_host: String,
    forward_port: u16,
    #[serde(default)]
    path: Option<String>,
}

struct ResolveResult {
    resolution: String,
    container: Option<(String, String)>,
    network_name: Option<String>,
    network_id: Option<String>,
}

/// Collect configured provider sources and conservatively resolve targets against one snapshot.
pub fn collect(
    sources: &[ProxyRouteSource],
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
    visibility: &[ProxyRouteVisibility],
    engine_id: &str,
    inventory_available: bool,
) -> (Vec<ProxyRoute>, Vec<ProxyRouteSourceStatus>) {
    let mut routes = Vec::new();
    let mut statuses = Vec::new();
    let mut overflowed = false;
    for source in sources {
        match source.provider.as_str() {
            "traefik" => {
                let proxy_id = source.proxy_id.as_deref().unwrap_or("traefik");
                if !inventory_available {
                    statuses.push(ProxyRouteSourceStatus {
                        engine_id: engine_id.into(),
                        provider: source.provider.clone(),
                        proxy_id: Some(proxy_id.into()),
                        source: format!(
                            "Docker labels ({})",
                            source.proxy_id.as_deref().unwrap_or("traefik")
                        ),
                        state: "unavailable".into(),
                        observed_at: None,
                        diagnostic: Some("Default Docker engine inventory is unavailable.".into()),
                        files_seen: None,
                        files_skipped: None,
                    });
                    continue;
                }
                let found = collect_traefik(
                    engine_id,
                    source,
                    containers,
                    networks,
                    visibility,
                    &mut routes,
                    &mut overflowed,
                );
                statuses.push(ProxyRouteSourceStatus {
                    provider: source.provider.clone(),
                    proxy_id: Some(proxy_id.into()),
                    engine_id: engine_id.into(),
                    source: format!("Docker labels ({proxy_id})"),
                    state: if found { "fresh" } else { "empty" }.into(),
                    observed_at: None,
                    diagnostic: None,
                    files_seen: None,
                    files_skipped: None,
                });
            }
            "nginx_proxy_manager" => {
                let path = source.path.as_deref().unwrap_or_default();
                let (found_routes, status) = if let Some(directory) = source.config_dir.as_deref() {
                    collect_npm_directory(
                        directory, source, containers, networks, visibility, engine_id,
                    )
                } else {
                    collect_npm(
                        path,
                        containers,
                        networks,
                        source.proxy_id.as_deref().unwrap_or("nginx-proxy-manager"),
                        source.network.as_deref(),
                        visibility,
                        engine_id,
                    )
                };
                routes.extend(found_routes);
                statuses.push(status);
            }
            _ => {}
        }
        if routes.len() > MAX_ROUTES {
            overflowed = true;
        }
        if overflowed {
            break;
        }
    }
    if overflowed {
        routes.clear();
        for status in &mut statuses {
            status.engine_id = engine_id.into();
            status.state = "invalid".into();
            status.diagnostic = Some("Configured route count exceeds the processing limit.".into());
        }
        return (routes, statuses);
    }
    let counts: HashMap<(String, String, String), usize> =
        routes.iter().fold(HashMap::new(), |mut counts, route| {
            *counts
                .entry((
                    route.provider.clone(),
                    route.proxy_id.clone(),
                    route.id.clone(),
                ))
                .or_default() += 1;
            counts
        });
    for route in &mut routes {
        if counts
            .get(&(
                route.provider.clone(),
                route.proxy_id.clone(),
                route.id.clone(),
            ))
            .is_some_and(|count| *count > 1)
        {
            route.resolution = "ambiguous".into();
            route.container_id = None;
            route.container_name = None;
            route.backend = None;
            route.visibility = None;
            route.diagnostic = Some("Duplicate route identifier across configured sources.".into());
        }
        if route.enabled
            && route.freshness == "fresh"
            && route.resolution == "resolved"
            && let (Some(container_id), Some(container_name)) =
                (route.container_id.as_ref(), route.container_name.as_ref())
        {
            route.backend = Some(ProxyRouteBackend {
                engine_id: route.engine_id.clone(),
                container_id: container_id.clone(),
                container_name: container_name.clone(),
                network_id: route.matched_network_id.clone(),
                match_kind: "docker_network_address".into(),
                binding: None,
            });
        }
    }
    routes.sort_by(|left, right| {
        (&left.provider, &left.proxy_id, &left.id, &left.source).cmp(&(
            &right.provider,
            &right.proxy_id,
            &right.id,
            &right.source,
        ))
    });
    (routes, statuses)
}

fn collect_npm(
    path: &str,
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
    proxy_id: &str,
    network: Option<&str>,
    visibility: &[ProxyRouteVisibility],
    engine_id: &str,
) -> (Vec<ProxyRoute>, ProxyRouteSourceStatus) {
    let source_label = format!("Nginx Proxy Manager export ({proxy_id})");
    let invalid = |state: &str, diagnostic: &str| ProxyRouteSourceStatus {
        engine_id: engine_id.into(),
        provider: "nginx_proxy_manager".into(),
        proxy_id: Some(proxy_id.into()),
        source: source_label.clone(),
        state: state.into(),
        observed_at: None,
        diagnostic: Some(diagnostic.into()),
        files_seen: None,
        files_skipped: None,
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(_) => {
            return (
                Vec::new(),
                invalid("unavailable", "Configured export could not be read."),
            );
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_EXPORT_BYTES => metadata,
        Ok(_) => {
            return (
                Vec::new(),
                invalid(
                    "invalid",
                    "Export must be a regular file no larger than 1 MiB.",
                ),
            );
        }
        Err(_) => {
            return (
                Vec::new(),
                invalid("unavailable", "Configured export could not be read."),
            );
        }
    };
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    if file
        .by_ref()
        .take(MAX_EXPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_EXPORT_BYTES
    {
        return (
            Vec::new(),
            invalid("invalid", "Export exceeds the 1 MiB size limit."),
        );
    }
    let export: NpmExport = match serde_json::from_slice::<NpmExport>(&bytes) {
        Ok(export) if export.schema_version == 1 && export.proxy_hosts.len() <= MAX_ROUTES => {
            export
        }
        _ => {
            return (
                Vec::new(),
                invalid("invalid", "Export schema is invalid or unsupported."),
            );
        }
    };
    let observed = time::OffsetDateTime::parse(
        &export.generated_at,
        &time::format_description::well_known::Rfc3339,
    );
    let Ok(observed) = observed else {
        return (
            Vec::new(),
            invalid("invalid", "Export timestamp is invalid."),
        );
    };
    let now = time::OffsetDateTime::now_utc();
    if observed > now + time::Duration::minutes(5) {
        return (
            Vec::new(),
            invalid("invalid", "Export timestamp is in the future."),
        );
    }
    let stale = now - observed > time::Duration::minutes(15);
    project_npm_hosts(
        export.proxy_hosts,
        NpmProjection {
            containers,
            networks,
            proxy_id,
            network,
            visibility,
            engine_id,
            source_label,
            stale,
            observed_at: export.generated_at,
            file_counts: None,
        },
    )
}

fn collect_traefik(
    engine_id: &str,
    source: &ProxyRouteSource,
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
    visibility: &[ProxyRouteVisibility],
    routes: &mut Vec<ProxyRoute>,
    overflowed: &mut bool,
) -> bool {
    let proxy_id = source.proxy_id.as_deref().unwrap_or("traefik");
    let exposed_by_default = source.exposed_by_default;
    let mut any = false;
    let mut service_owner_counts = HashMap::<String, usize>::new();
    for container in containers {
        if !matches!(container.state.as_deref(), Some("running" | "paused")) {
            continue;
        }
        let labels = &container.proxy_labels;
        if !traefik_container_enabled(labels, exposed_by_default) {
            continue;
        }
        let mut declared_services = HashSet::new();
        for key in labels.keys() {
            for protocol in ["http", "tcp"] {
                if let Some(service) = key
                    .strip_prefix(&format!("traefik.{protocol}.services."))
                    .and_then(|tail| tail.split_once(".loadbalancer.server."))
                    .map(|(service, _)| format!("{protocol}.{service}"))
                {
                    declared_services.insert(service);
                }
            }
        }
        for service in declared_services {
            *service_owner_counts.entry(service).or_default() += 1;
        }
    }
    for container in containers {
        let owner_current = matches!(container.state.as_deref(), Some("running" | "paused"));
        let labels = &container.proxy_labels;
        let routers: HashSet<(String, String)> = ["http", "tcp"]
            .into_iter()
            .flat_map(|protocol| {
                let prefix = format!("traefik.{protocol}.routers.");
                labels.keys().filter_map(move |key| {
                    key.strip_prefix(&prefix).and_then(|tail| {
                        tail.split_once('.')
                            .map(|(name, _)| (protocol.to_owned(), name.to_owned()))
                    })
                })
            })
            .collect();
        for (protocol, router) in routers {
            if !valid_route_id(&router) {
                continue;
            }
            let prefix = format!("traefik.{protocol}.routers.{router}.");
            let rule = labels
                .get(&(prefix.clone() + "rule"))
                .cloned()
                .unwrap_or_default();
            let expected_matcher = if protocol == "http" {
                "Host"
            } else {
                "HostSNI"
            };
            let hosts = parse_host_rule(&rule, expected_matcher);
            let services: HashSet<String> = labels
                .keys()
                .filter_map(|key| {
                    key.strip_prefix(&format!("traefik.{protocol}.services."))
                        .and_then(|tail| {
                            tail.split_once(".loadbalancer.server.")
                                .map(|(name, _)| name.to_owned())
                        })
                })
                .collect();
            let sole_service = (services.len() == 1)
                .then(|| services.iter().next().cloned())
                .flatten();
            let service = labels
                .get(&(prefix + "service"))
                .cloned()
                .or_else(|| sole_service.clone());
            let service_name = service.unwrap_or_default().to_ascii_lowercase();
            let service_prefix =
                format!("traefik.{protocol}.services.{service_name}.loadbalancer.server.");
            let service_owner_count = service_owner_counts
                .get(&format!("{protocol}.{service_name}"))
                .copied()
                .unwrap_or_default();
            let raw_url = labels.get(&(service_prefix.clone() + "url"));
            let raw_port = labels.get(&(service_prefix.clone() + "port"));
            let raw_scheme = labels.get(&(service_prefix.clone() + "scheme"));
            let host = raw_url.and_then(|url| parse_safe_target(url));
            let port = raw_port.and_then(|port| port.parse::<u16>().ok());
            let network = labels.get("traefik.docker.network").cloned();
            let (
                mut up_host,
                scheme,
                mut up_port,
                mut resolution,
                mut matched,
                matched_network,
                mut matched_network_id,
            ) = if raw_url.is_some()
                && (host.is_none() || raw_port.is_some() || raw_scheme.is_some())
            {
                (
                    String::new(),
                    "http".into(),
                    0,
                    "unresolved".into(),
                    None,
                    network.clone(),
                    None,
                )
            } else {
                match (host, port) {
                    (Some((scheme, host, Some(port))), None) => {
                        let resolved =
                            resolve(&host, port, network.as_deref(), containers, networks);
                        (
                            host,
                            scheme,
                            port,
                            resolved.resolution,
                            resolved.container,
                            resolved.network_name,
                            resolved.network_id,
                        )
                    }
                    (Some((scheme, host, _)), _) => (
                        host,
                        scheme,
                        0,
                        "unresolved".into(),
                        None,
                        network.clone(),
                        None,
                    ),
                    (None, Some(port)) if port > 0 => {
                        let attached: Vec<_> = container
                            .networks
                            .iter()
                            .filter(|(name, _)| {
                                network
                                    .as_deref()
                                    .is_none_or(|wanted| wanted == name.as_str())
                            })
                            .collect();
                        if attached.len() == 1 {
                            let (network_name, attachment) = attached[0];
                            let address = attachment
                                .ipv4_address
                                .as_deref()
                                .or(attachment.ip_address.as_deref())
                                .or(attachment.ipv6_address.as_deref())
                                .unwrap_or_default();
                            let resolved = if address.is_empty() {
                                ResolveResult {
                                    resolution: "unresolved".into(),
                                    container: None,
                                    network_name: Some(network_name.clone()),
                                    network_id: None,
                                }
                            } else {
                                resolve(address, port, Some(network_name), containers, networks)
                            };
                            (
                                address.to_owned(),
                                if protocol == "tcp" {
                                    "tcp".into()
                                } else {
                                    labels.get(&(format!("traefik.{protocol}.services.{service_name}.loadbalancer.server.scheme"))).cloned().filter(|value| matches!(value.as_str(),"http"|"https")).unwrap_or_else(||"http".into())
                                },
                                port,
                                resolved.resolution,
                                resolved.container,
                                resolved.network_name,
                                resolved.network_id,
                            )
                        } else {
                            (
                                String::new(),
                                "http".into(),
                                port,
                                if attached.is_empty() {
                                    "unresolved"
                                } else {
                                    "ambiguous"
                                }
                                .into(),
                                None,
                                network.clone(),
                                None,
                            )
                        }
                    }
                    _ => (
                        String::new(),
                        "http".into(),
                        0,
                        "unresolved".into(),
                        None,
                        network.clone(),
                        None,
                    ),
                }
            };
            any |= owner_current;
            let id = router.clone();
            let visibility_conflict =
                visibility_conflicts(visibility, engine_id, "traefik", proxy_id, &id);
            let enabled = traefik_container_enabled(labels, exposed_by_default)
                && (protocol != "tcp"
                    || labels
                        .get(&format!("traefik.tcp.routers.{router}.tls"))
                        .is_some_and(|value| value.eq_ignore_ascii_case("true")));
            if !enabled || hosts.is_empty() {
                resolution = "unresolved".into();
                matched = None;
                matched_network_id = None;
            }
            if !owner_current {
                resolution = "unresolved".into();
                matched = None;
                matched_network_id = None;
                up_host.clear();
                up_port = 0;
            }
            if service_owner_count > 1 {
                resolution = "ambiguous".into();
                matched = None;
                matched_network_id = None;
                up_host.clear();
                up_port = 0;
            }
            if routes.len() >= MAX_ROUTES {
                *overflowed = true;
                return any;
            }
            let (container_id, container_name) =
                matched.map_or((None, None), |(id, name)| (Some(id), Some(name)));
            let published_lookup_allowed = raw_url.is_some()
                && matches!(scheme.as_str(), "http" | "https")
                && up_host.parse::<IpAddr>().is_ok();
            routes.push(ProxyRoute {
                engine_id: engine_id.into(),
                id: id.clone(),
                provider: "traefik".into(),
                proxy_id: proxy_id.into(),
                hostnames: hosts.clone(),
                upstream: ProxyUpstream {
                    scheme,
                    host: up_host,
                    port: up_port,
                },
                source: format!("Docker labels ({})", container.name),
                freshness: if owner_current { "fresh" } else { "stale" }.into(),
                enabled,
                resolution,
                container_id,
                container_name,
                network_name: matched_network,
                backend: None,
                published_lookup_allowed,
                matched_network_id,
                diagnostic: if visibility_conflict {
                    Some("Conflicting configured visibility intent; route classification remains unknown.".into())
                } else if !owner_current {
                    Some("Traefik labels belong to an inactive container; route is retained as metadata.".into())
                } else if service_owner_count > 1 {
                    Some("Multiple eligible containers declare this Traefik service.".into())
                } else if protocol == "tcp"
                    && !labels
                        .get(&format!("traefik.tcp.routers.{router}.tls"))
                        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
                {
                    Some("TCP HostSNI route is not enabled for TLS.".into())
                } else if hosts.is_empty() {
                    Some(
                        "Router rule is not a supported literal Host() or HostSNI() expression."
                            .into(),
                    )
                } else {
                    None
                },
                visibility: if visibility_conflict { None } else { visibility_value(visibility, engine_id, "traefik", proxy_id, &id) },
            });
        }
    }
    any
}

fn traefik_container_enabled(labels: &HashMap<String, String>, exposed_by_default: bool) -> bool {
    let eligible = match labels.get("traefik.enable").map(String::as_str) {
        None => exposed_by_default,
        Some(value) if value.eq_ignore_ascii_case("true") => true,
        Some(value) if value.eq_ignore_ascii_case("false") => false,
        Some(_) => false,
    };
    eligible
        && labels
            .get("traefik.enable")
            .is_none_or(|value| value != "__ambiguous_case_alias__")
}

fn resolve(
    host: &str,
    port: u16,
    network: Option<&str>,
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
) -> ResolveResult {
    let matching_networks: Vec<_> = networks
        .iter()
        .filter(|candidate| Some(candidate.name.as_str()) == network)
        .collect();
    if network.is_none() || matching_networks.len() != 1 {
        return ResolveResult {
            resolution: if matching_networks.len() > 1 {
                "ambiguous"
            } else {
                "unresolved"
            }
            .into(),
            container: None,
            network_name: network.map(str::to_owned),
            network_id: None,
        };
    }
    let selected_network = matching_networks[0];
    if selected_network
        .ipam_configs
        .as_ref()
        .is_none_or(|configs| configs.is_empty())
        && selected_network.subnet.is_none()
    {
        return ResolveResult {
            resolution: "unresolved".into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: None,
        };
    }
    let Ok(target_ip) = host.parse::<IpAddr>() else {
        return ResolveResult {
            resolution: "unresolved".into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: None,
        };
    };
    let configured_subnets: Vec<_> = selected_network
        .ipam_configs
        .as_ref()
        .into_iter()
        .flatten()
        .filter_map(|config| config.subnet.as_deref())
        .chain(selected_network.subnet.as_deref())
        .filter(|cidr| usable_cidr(cidr, target_ip))
        .collect();
    if configured_subnets.is_empty() {
        return ResolveResult {
            resolution: "unresolved".into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: None,
        };
    }
    // First establish unique ownership of the address; a port match cannot
    // disambiguate an address that multiple running containers claim.
    let owners: Vec<_> = containers
        .iter()
        .filter_map(|container| {
            let matching_attachments: Vec<_> = container
                .networks
                .iter()
                .filter(|(name, attachment)| {
                    name.as_str() == selected_network.name
                        && attachment
                            .network_id
                            .as_deref()
                            .is_none_or(|id| id == selected_network.id)
                        && [
                            attachment.ip_address.as_deref(),
                            attachment.ipv4_address.as_deref(),
                            attachment.ipv6_address.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(|address| address.parse::<IpAddr>().ok() == Some(target_ip))
                })
                .map(|(name, _)| name.clone())
                .collect();
            (container.state.as_deref() == Some("running") && !matching_attachments.is_empty())
                .then_some((container, matching_attachments))
        })
        .collect();
    if owners.len() > 1 {
        return ResolveResult {
            resolution: "ambiguous".into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: Some(selected_network.id.clone()),
        };
    }
    if owners.is_empty() {
        let known_local = configured_subnets
            .iter()
            .any(|cidr| cidr_contains(cidr, target_ip));
        return ResolveResult {
            resolution: if known_local {
                "unresolved"
            } else {
                "external"
            }
            .into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: Some(selected_network.id.clone()),
        };
    }
    let (container, matched_networks) = &owners[0];
    if matched_networks.len() != 1 {
        return ResolveResult {
            resolution: "ambiguous".into(),
            container: None,
            network_name: None,
            network_id: None,
        };
    }
    if !container
        .ports
        .iter()
        .any(|binding| binding.private == port && binding.protocol.eq_ignore_ascii_case("tcp"))
    {
        return ResolveResult {
            resolution: "unresolved".into(),
            container: None,
            network_name: Some(selected_network.name.clone()),
            network_id: Some(selected_network.id.clone()),
        };
    }
    ResolveResult {
        resolution: "resolved".into(),
        container: Some((container.id.clone(), container.name.clone())),
        network_name: Some(matched_networks[0].clone()),
        network_id: Some(selected_network.id.clone()),
    }
}

fn cidr_contains(cidr: &str, target: IpAddr) -> bool {
    crate::ip_network::contains(cidr, target)
}

fn usable_cidr(cidr: &str, target: IpAddr) -> bool {
    crate::ip_network::same_family(cidr, target)
}

fn visibility_value(
    config: &[ProxyRouteVisibility],
    engine_id: &str,
    provider: &str,
    proxy_id: &str,
    route_id: &str,
) -> Option<String> {
    let mut matches = config.iter().filter(|entry| {
        (entry.engine_id == "default" || entry.engine_id == engine_id)
            && entry.provider == provider
            && entry.proxy_id == proxy_id
            && entry.route_id == route_id
    });
    let first = matches.next()?.visibility.clone();
    matches
        .all(|entry| entry.visibility == first)
        .then_some(first)
}

fn visibility_conflicts(
    config: &[ProxyRouteVisibility],
    engine_id: &str,
    provider: &str,
    proxy_id: &str,
    route_id: &str,
) -> bool {
    let values: HashSet<&str> = config
        .iter()
        .filter(|entry| {
            (entry.engine_id == "default" || entry.engine_id == engine_id)
                && entry.provider == provider
                && entry.proxy_id == proxy_id
                && entry.route_id == route_id
        })
        .map(|entry| entry.visibility.as_str())
        .collect();
    values.len() > 1
}

fn safe_id(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s)
            if !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)) =>
        {
            Some(s.clone())
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
fn valid_domains(domains: &[String]) -> bool {
    !domains.is_empty()
        && domains.len() <= 64
        && domains.iter().all(|domain| {
            domain.len() <= 253
                && !domain.is_empty()
                && domain
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_*".contains(&b))
        })
}
fn valid_dns_or_ip(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    host.len() <= 253
        && !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

fn valid_route_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn parse_host_rule(rule: &str, expected_matcher: &str) -> Vec<String> {
    let Some(open) = rule.find('(') else {
        return Vec::new();
    };
    let Some(close) = rule.rfind(')') else {
        return Vec::new();
    };
    if close <= open || !rule[close + 1..].trim().is_empty() {
        return Vec::new();
    }
    let matcher = rule[..open].trim();
    if matcher != expected_matcher {
        return Vec::new();
    }
    let value = rule[open + 1..close].trim();
    if value.contains(',') || value.len() < 3 || !value.starts_with('`') || !value.ends_with('`') {
        return Vec::new();
    }
    let domain = &value[1..value.len() - 1];
    if domain.is_empty()
        || domain.len() > 253
        || !domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_*".contains(&b))
        || domain.contains('*') && !domain.starts_with("*.")
        || !(valid_dns_or_ip(domain) || domain.starts_with("*.") && valid_dns_or_ip(&domain[2..]))
    {
        return Vec::new();
    }
    vec![domain.to_ascii_lowercase()]
}

fn parse_safe_target(url: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
    {
        return None;
    }
    let host = match parsed.host()? {
        url::Host::Domain(host) => host.to_owned(),
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Ipv6(address) => address.to_string(),
    };
    Some((
        parsed.scheme().into(),
        host,
        parsed.port().or_else(|| parsed.port_or_known_default()),
    ))
}

fn collect_npm_directory(
    directory: &str,
    source: &ProxyRouteSource,
    containers: &[ContainerInfo],
    networks: &[NetworkInfo],
    visibility: &[ProxyRouteVisibility],
    engine_id: &str,
) -> (Vec<ProxyRoute>, ProxyRouteSourceStatus) {
    let proxy_id = source.proxy_id.as_deref().unwrap_or("nginx-proxy-manager");
    let source_label = format!("Nginx Proxy Manager config directory ({proxy_id})");
    let failed = |state: &str, diagnostic: &str| {
        (
            Vec::new(),
            ProxyRouteSourceStatus {
                engine_id: engine_id.into(),
                provider: "nginx_proxy_manager".into(),
                proxy_id: Some(proxy_id.into()),
                source: source_label.clone(),
                state: state.into(),
                observed_at: None,
                diagnostic: Some(diagnostic.into()),
                files_seen: None,
                files_skipped: None,
            },
        )
    };
    let scan = match npm_config::scan(directory) {
        Ok(scan) => scan,
        Err(npm_config::Failure::Unavailable) => {
            return failed(
                "unavailable",
                "Configured proxy directory could not be read consistently.",
            );
        }
        Err(npm_config::Failure::Invalid) => {
            return failed(
                "invalid",
                "Configured proxy directory exceeds its processing limits.",
            );
        }
    };
    let generated_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let hosts = scan
        .records
        .into_iter()
        .map(|record| NpmProxyHost {
            id: serde_json::Value::String(record.id),
            enabled: true,
            domain_names: record.domains,
            forward_scheme: record.scheme,
            forward_host: record
                .host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            forward_port: record.port,
            path: None,
        })
        .collect();
    project_npm_hosts(
        hosts,
        NpmProjection {
            containers,
            networks,
            proxy_id,
            network: source.network.as_deref(),
            visibility,
            engine_id,
            source_label,
            stale: false,
            observed_at: generated_at,
            file_counts: Some((scan.seen, scan.skipped)),
        },
    )
}

struct NpmProjection<'a> {
    containers: &'a [ContainerInfo],
    networks: &'a [NetworkInfo],
    proxy_id: &'a str,
    network: Option<&'a str>,
    visibility: &'a [ProxyRouteVisibility],
    engine_id: &'a str,
    source_label: String,
    stale: bool,
    observed_at: String,
    file_counts: Option<(usize, usize)>,
}

fn project_npm_hosts(
    hosts: Vec<NpmProxyHost>,
    projection: NpmProjection<'_>,
) -> (Vec<ProxyRoute>, ProxyRouteSourceStatus) {
    let NpmProjection {
        containers,
        networks,
        proxy_id,
        network,
        visibility,
        engine_id,
        source_label,
        stale,
        observed_at,
        file_counts,
    } = projection;
    let source_has_rows = !hosts.is_empty();
    let id_counts = hosts.iter().filter_map(|row| safe_id(&row.id)).fold(
        HashMap::<String, usize>::new(),
        |mut counts, id| {
            *counts.entry(id).or_default() += 1;
            counts
        },
    );
    let mut routes = Vec::new();
    let mut valid_rows = 0;
    let mut skipped_rows = 0;
    for host in hosts {
        let Some(id) = safe_id(&host.id) else {
            skipped_rows += 1;
            continue;
        };
        if !valid_domains(&host.domain_names)
            || !valid_dns_or_ip(&host.forward_host)
            || !matches!(host.forward_scheme.as_str(), "http" | "https")
            || host.forward_port == 0
            || host.path.as_deref().is_some_and(|path| {
                path.len() > 256 || !path.starts_with('/') || path.contains(['?', '#'])
            })
        {
            skipped_rows += 1;
            continue;
        }
        valid_rows += 1;
        let mut seen_hostnames = HashSet::new();
        let mut hostnames = host
            .domain_names
            .into_iter()
            .map(|hostname| hostname.to_ascii_lowercase())
            .filter(|hostname| seen_hostnames.insert(hostname.clone()))
            .collect::<Vec<_>>();
        hostnames.sort_unstable();
        let mut resolved = if host.enabled {
            resolve(
                &host.forward_host,
                host.forward_port,
                network,
                containers,
                networks,
            )
        } else {
            ResolveResult {
                resolution: "unresolved".into(),
                container: None,
                network_name: network.map(str::to_owned),
                network_id: None,
            }
        };
        let duplicate_id = id_counts.get(&id).is_some_and(|count| *count > 1);
        let published_lookup_allowed = host.forward_host.parse::<IpAddr>().is_ok();
        let visibility_conflict =
            visibility_conflicts(visibility, engine_id, "nginx_proxy_manager", proxy_id, &id);
        if duplicate_id {
            resolved.resolution = "ambiguous".into();
            resolved.container = None;
            resolved.network_id = None;
        }
        let resolution = resolved.resolution;
        let (container_id, container_name) = resolved
            .container
            .map_or((None, None), |(id, name)| (Some(id), Some(name)));
        let network_name = resolved.network_name;
        routes.push(ProxyRoute {
            engine_id: engine_id.into(), id: id.clone(), provider: "nginx_proxy_manager".into(), proxy_id: proxy_id.into(), hostnames,
            upstream: ProxyUpstream { scheme: host.forward_scheme, host: host.forward_host, port: host.forward_port },
            source: source_label.clone(), freshness: if stale { "stale" } else { "fresh" }.into(), enabled: host.enabled,
            resolution, container_id, container_name, network_name, backend: None, published_lookup_allowed,
            matched_network_id: resolved.network_id,
            diagnostic: if visibility_conflict { Some("Conflicting configured visibility intent; route classification remains unknown.".into()) }
                else if duplicate_id { Some("Duplicate route identifier in source export.".into()) }
                else if host.path.is_some() { Some("Path-based route; path is omitted from the topology view.".into()) }
                else { network.is_none().then(|| "No Docker network is configured for conservative NPM target matching.".into()) },
            visibility: (!duplicate_id && !visibility_conflict).then(|| visibility_value(visibility, engine_id, "nginx_proxy_manager", proxy_id, &id)).flatten(),
        });
    }
    let effective_skipped = file_counts.map_or(0, |(_, skipped)| skipped) + skipped_rows;
    let (state, diagnostic) = if file_counts.is_some() {
        let candidates = file_counts.map_or(0, |(seen, _)| seen);
        let state = if candidates == 0 {
            "empty"
        } else if valid_rows == 0 {
            "invalid"
        } else {
            "fresh"
        };
        (
            state,
            (effective_skipped > 0 && valid_rows > 0)
                .then(|| {
                    "Some rendered proxy files were skipped because their routing is unsupported."
                        .into()
                })
                .or_else(|| {
                    (state == "invalid")
                        .then(|| "No supported default-root proxy hosts were found.".into())
                }),
        )
    } else if valid_rows == 0 && source_has_rows {
        (
            "invalid",
            Some("Export contains no valid proxy host rows.".into()),
        )
    } else if stale {
        ("stale", None)
    } else if valid_rows == 0 {
        ("empty", None)
    } else {
        ("fresh", None)
    };
    let counts = file_counts.map(|(seen, _)| (seen, effective_skipped));
    let status = ProxyRouteSourceStatus {
        engine_id: engine_id.into(),
        provider: "nginx_proxy_manager".into(),
        proxy_id: Some(proxy_id.into()),
        source: source_label,
        state: state.into(),
        observed_at: Some(observed_at),
        diagnostic,
        files_seen: counts.map(|value| value.0),
        files_skipped: counts.map(|value| value.1),
    };
    (routes, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_host_rule_accepts_only_literal_host_matchers() {
        // GIVEN a rule expression supplied by Docker labels.
        // WHEN parsing supported and unsupported expressions.
        // THEN only exact literal Host/HostSNI arguments are returned.
        assert_eq!(
            parse_host_rule("Host(`app.example.test`)", "Host"),
            vec!["app.example.test"]
        );
        assert!(parse_host_rule("Host(`app.example.test`, `www.example.test`)", "Host").is_empty());
        assert_eq!(
            parse_host_rule("HostSNI(`secure.example.test`)", "HostSNI"),
            vec!["secure.example.test"]
        );
        assert!(
            parse_host_rule("HostRegexp(`{subdomain:[a-z]+}.example.test`)", "Host").is_empty()
        );
        assert!(parse_host_rule("Host(`x.test`) || Path(`/admin`)", "Host").is_empty());
    }

    #[test]
    fn parse_safe_target_rejects_credentials_paths_and_queries() {
        // GIVEN backend URLs from proxy labels.
        // WHEN they contain credentials, paths, or query data.
        // THEN the route target is rejected without exposing those values.
        assert!(parse_safe_target("http://user:secret@10.1.2.3:8080/").is_none());
        assert!(parse_safe_target("http://10.1.2.3/admin").is_none());
        assert!(parse_safe_target("http://10.1.2.3/?token=x").is_none());
    }

    #[test]
    fn parse_safe_target_default_scheme_port_is_preserved() {
        // GIVEN a Traefik URL without an explicit port.
        // WHEN its safe authority is projected.
        // THEN the scheme's standard port remains available for matching.
        assert_eq!(
            parse_safe_target("https://10.1.2.3/"),
            Some(("https".into(), "10.1.2.3".into(), Some(443)))
        );
        assert_eq!(
            parse_safe_target("http://[2001:db8::1]:8080/"),
            Some(("http".into(), "2001:db8::1".into(), Some(8080)))
        );
    }

    #[test]
    fn npm_source_wholly_invalid_rows_report_invalid_state() {
        // GIVEN a versioned NPM export whose only row cannot be safely projected.
        let directory = tempfile::tempdir().expect("create temporary export directory");
        let path = directory.path().join("npm.json");
        let generated_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .expect("format current time");
        fs::write(
            &path,
            serde_json::json!({
                "schema_version": 1,
                "generated_at": generated_at,
                "proxy_hosts": [{
                    "id": 1,
                    "enabled": true,
                    "domain_names": ["bad host"],
                    "forward_scheme": "http",
                    "forward_host": "backend",
                    "forward_port": 80
                }]
            })
            .to_string(),
        )
        .expect("write invalid NPM export");

        // WHEN the bounded source collector processes the export.
        let (routes, status) = collect_npm(
            path.to_str().expect("UTF-8 temporary path"),
            &[],
            &[],
            "npm",
            Some("proxy"),
            &[],
            "local",
        );

        // THEN the invalid source is not confused with a valid empty configuration.
        assert!(routes.is_empty());
        assert_eq!(status.state, "invalid");
        assert!(status.diagnostic.is_some());
    }

    #[test]
    fn npm_source_empty_export_reports_empty_state() {
        // GIVEN a valid versioned NPM export with no proxy hosts.
        let directory = tempfile::tempdir().expect("create temporary export directory");
        let path = directory.path().join("npm.json");
        let generated_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .expect("format current time");
        fs::write(
            &path,
            serde_json::json!({
                "schema_version": 1,
                "generated_at": generated_at,
                "proxy_hosts": []
            })
            .to_string(),
        )
        .expect("write empty NPM export");

        // WHEN the bounded source collector processes the export.
        let (routes, status) = collect_npm(
            path.to_str().expect("UTF-8 temporary path"),
            &[],
            &[],
            "npm",
            Some("proxy"),
            &[],
            "local",
        );

        // THEN valid emptiness is distinguished from source failure.
        assert!(routes.is_empty());
        assert_eq!(status.state, "empty");
        assert!(status.diagnostic.is_none());
    }
}
