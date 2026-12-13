use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bollard::models::{ContainerSummary, PortTypeEnum};
use bollard::query_parameters::{ListContainersOptionsBuilder, ListNetworksOptions};
use bollard::{ClientVersion, Docker};
use futures_util::future::join_all;
use thiserror::Error;
use tokio::sync::OnceCell;

use crate::config::{Config, DockerHostConfig};

const ENGINE_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Errors that can occur when interacting with the Docker daemon.
#[derive(Debug, Error)]
pub enum DockerError {
    /// The Docker daemon is unreachable or the connection was lost.
    #[error("Failed to connect to Docker daemon: {0}")]
    ConnectionError(#[from] bollard::errors::Error),
    /// Every configured Docker Engine timed out during the operation.
    #[error("No configured Docker Engine is reachable")]
    NoEnginesReachable,
}

/// Client for querying the local Docker daemon via its Unix socket.
#[derive(Clone)]
pub struct DockerClient {
    engines: Vec<EngineClient>,
    last_successful_refresh: Arc<Mutex<HashMap<String, String>>>,
    engine_online: Arc<Mutex<HashMap<String, bool>>>,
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
struct EngineClient {
    id: String,
    name: String,
    lan_address: Option<String>,
    lan_subnets: Vec<String>,
    connection: EngineConnection,
}

impl EngineClient {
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
            }]
        } else {
            config
                .docker_hosts
                .iter()
                .map(|host| {
                    let connection =
                        match Self::connect_host(host, config.docker_timeout_seconds, &version) {
                            Ok(client) => EngineConnection::Ready(client),
                            Err(bollard::errors::Error::SocketNotFoundError(_))
                                if host.endpoint.starts_with("unix://") =>
                            {
                                EngineConnection::DeferredUnix {
                                    path: host.endpoint.trim_start_matches("unix://").to_owned(),
                                    timeout: config.docker_timeout_seconds,
                                    client: Arc::new(OnceCell::new()),
                                }
                            }
                            Err(error) => return Err(error),
                        };
                    Ok(EngineClient {
                        id: host.id.clone(),
                        name: host.name.clone(),
                        lan_address: host.lan_address.clone(),
                        lan_subnets: host.lan_subnets.clone(),
                        connection,
                    })
                })
                .collect::<Result<Vec<_>, bollard::errors::Error>>()?
        };
        Ok(DockerClient {
            engines,
            last_successful_refresh: Arc::default(),
            engine_online: Arc::default(),
        })
    }

    fn connect_host(
        host: &DockerHostConfig,
        timeout: u64,
        version: &ClientVersion,
    ) -> Result<Docker, bollard::errors::Error> {
        if let Some(tls) = &host.tls {
            Docker::connect_with_ssl(
                &host.endpoint,
                &tls.client_key,
                &tls.client_cert,
                &tls.ca_cert,
                timeout,
                version,
            )
        } else if host.endpoint.starts_with("unix://") {
            Docker::connect_with_socket(
                host.endpoint.trim_start_matches("unix://"),
                timeout,
                version,
            )
        } else {
            Docker::connect_with_http(&host.endpoint, timeout, version)
        }
    }

    /// Ping the Docker daemon to verify connectivity.
    pub async fn ping(&self) -> Result<(), DockerError> {
        let statuses = join_all(self.engines.iter().map(|engine| async move {
            match engine.client().await {
                Ok(client) => tokio::time::timeout(ENGINE_REFRESH_TIMEOUT, client.ping()).await,
                Err(error) => return Ok(Err(error)),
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

    /// List all containers, including inactive ones, with their ports and network attachments.
    pub async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DockerError> {
        let options = Some(ListContainersOptionsBuilder::new().all(true).build());
        let scope_ids = self.engines.len() > 1;

        let results = join_all(self.engines.iter().map(|engine| {
            let options = options.clone();
            async move {
                (
                    engine,
                    match engine.client().await {
                        Ok(client) => {
                            tokio::time::timeout(
                                ENGINE_REFRESH_TIMEOUT,
                                client.list_containers(options),
                            )
                            .await
                        }
                        Err(error) => Ok(Err(error)),
                    },
                )
            }
        }))
        .await;
        let mut all = Vec::new();
        let mut available = false;
        let mut failure = DockerError::NoEnginesReachable;
        for (engine, result) in results {
            let succeeded = matches!(&result, Ok(Ok(_)));
            match result {
                Ok(Ok(items)) => {
                    available = true;
                    self.mark_successful_refresh(&engine.id);
                    all.extend(
                        items
                            .into_iter()
                            .map(Self::container_info_from_summary)
                            .map(|mut item| {
                                item.host_id = Some(engine.id.clone());
                                if scope_ids {
                                    item.id = format!("{}:{}", engine.id, item.id);
                                }
                                if scope_ids {
                                    item.network_mode = item.network_mode.take().map(|mode| {
                                        match mode.strip_prefix("container:") {
                                            Some(parent) => {
                                                format!("container:{}:{parent}", engine.id)
                                            }
                                            None => mode,
                                        }
                                    });
                                }
                                for endpoint in item.networks.values_mut() {
                                    endpoint.network_id = endpoint.network_id.take().map(|id| {
                                        if scope_ids {
                                            format!("{}:{}", engine.id, id)
                                        } else {
                                            id
                                        }
                                    });
                                }
                                item
                            }),
                    );
                }
                Ok(Err(error)) => {
                    log::warn!(
                        "Docker Engine {} unavailable during container refresh: {error}",
                        engine.id
                    );
                    failure = error.into();
                }
                Err(_) => log::warn!("Docker Engine {} container refresh timed out", engine.id),
            }
            if !succeeded {
                self.mark_unavailable(&engine.id);
            }
        }
        if available { Ok(all) } else { Err(failure) }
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
        }
    }

    /// List all Docker networks with subnet information and attached containers.
    pub async fn list_networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
        let options = Some(ListNetworksOptions::default());
        let scope_ids = self.engines.len() > 1;

        let results = join_all(self.engines.iter().map(|engine| {
            let options = options.clone();
            async move {
                (
                    engine,
                    match engine.client().await {
                        Ok(client) => {
                            tokio::time::timeout(
                                ENGINE_REFRESH_TIMEOUT,
                                client.list_networks(options),
                            )
                            .await
                        }
                        Err(error) => Ok(Err(error)),
                    },
                )
            }
        }))
        .await;
        let mut all = Vec::new();
        let mut available = false;
        let mut failure = DockerError::NoEnginesReachable;
        for (engine, result) in results {
            let succeeded = matches!(&result, Ok(Ok(_)));
            match result {
                Ok(Ok(items)) => {
                    available = true;
                    self.mark_successful_refresh(&engine.id);
                    all.extend(items.into_iter().map(Self::network_info_from_response).map(
                        |mut item| {
                            item.host_id = Some(engine.id.clone());
                            if scope_ids {
                                item.id = format!("{}:{}", engine.id, item.id);
                                item.containers = item
                                    .containers
                                    .into_iter()
                                    .map(|id| format!("{}:{}", engine.id, id))
                                    .collect();
                            }
                            item
                        },
                    ));
                }
                Ok(Err(error)) => {
                    log::warn!(
                        "Docker Engine {} unavailable during network refresh: {error}",
                        engine.id
                    );
                    failure = error.into();
                }
                Err(_) => log::warn!("Docker Engine {} network refresh timed out", engine.id),
            }
            if !succeeded {
                self.mark_unavailable(&engine.id);
            }
        }
        if available { Ok(all) } else { Err(failure) }
    }

    fn mark_successful_refresh(&self, id: &str) {
        if let Ok(mut online) = self.engine_online.lock() {
            online.insert(id.to_owned(), true);
        }
        if let Ok(mut timestamps) = self.last_successful_refresh.lock() {
            timestamps.insert(id.to_owned(), timestamp_now());
        }
    }

    fn mark_unavailable(&self, id: &str) {
        if let Ok(mut online) = self.engine_online.lock() {
            online.insert(id.to_owned(), false);
        }
    }

    /// Configured host identity and LAN metadata, with per-engine reachability.
    pub async fn engine_statuses(&self) -> Vec<EngineStatus> {
        self.engines
            .iter()
            .map(|engine| {
                let online = self
                    .engine_online
                    .lock()
                    .ok()
                    .and_then(|statuses| statuses.get(&engine.id).copied())
                    .unwrap_or(false);
                EngineStatus {
                    id: engine.id.clone(),
                    name: engine.name.clone(),
                    online,
                    lan_address: engine.lan_address.clone(),
                    lan_subnets: engine.lan_subnets.clone(),
                    last_successful_refresh: self
                        .last_successful_refresh
                        .lock()
                        .ok()
                        .and_then(|timestamps| timestamps.get(&engine.id).cloned()),
                }
            })
            .collect()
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

fn timestamp_now() -> String {
    time::OffsetDateTime::now_utc()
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

/// A Docker container with its metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ContainerInfo {
    /// Stable configured Docker Engine ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub id: String,
    pub name: String,
    pub image: String,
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
