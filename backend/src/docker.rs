use std::collections::{HashMap, HashSet};

use bollard::models::{ContainerSummary, PortTypeEnum};
use bollard::query_parameters::{
    ListContainersOptionsBuilder, ListNetworksOptions, ListVolumesOptions,
};
use bollard::{ClientVersion, Docker};
use serde::Serialize;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::broadcast;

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
        Ok(DockerClient {
            client,
            events: Arc::new(events),
            events_http,
        })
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
                    tokio::select! { _ = shutdown.changed() => { if *shutdown.borrow() { return; } }, _ = tokio::time::sleep(backoff) => {} }
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                    continue;
                };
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

    /// List all containers, including inactive ones, with their ports and network attachments.
    pub async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        let options = Some(ListContainersOptionsBuilder::new().all(true).build());

        let containers = self.client.list_containers(options).await?;

        Ok(containers
            .into_iter()
            .map(Self::container_info_from_summary)
            .collect())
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
            status: c.status.unwrap_or_default(),
            state: normalize_optional_string(c.state.map(|state| state.to_string())),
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
        let options = Some(ListNetworksOptions::default());

        let networks = self.client.list_networks(options).await?;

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
    /// Human-readable Docker status string.
    pub status: String,
    /// Docker container state (for example `running`, `paused`, `exited`).
    ///
    /// `null` when Docker omits the state or reports an empty string.
    pub state: Option<String>,
    /// Docker HostConfig.NetworkMode from the container list response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<String>,
    pub created: i64,
    pub ports: Vec<PortInfo>,
    /// Map of network name to attachment details.
    pub networks: HashMap<String, ContainerNetworkInfo>,
    /// Mounts from Docker's list endpoint; host source paths are omitted.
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
