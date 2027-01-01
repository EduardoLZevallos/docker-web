use actix_web::http::{Uri, uri::Authority};
use log::{debug, error, info};
use serde::{Deserialize, Serialize};
use std::env::VarError;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;
use validator::{Validate, ValidationError};

/// Maximum serialized JSON body size accepted by the login endpoint.
pub const LOGIN_REQUEST_MAX_BYTES: usize = 1024;

// TODO(v0.2): Add reverse_proxy_url field as an alternative to docker_socket_path
// for connecting to Docker via an HTTP reverse proxy instead of a Unix socket.

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Failed to read configuration file: {0}")]
    FileError(#[from] std::io::Error),
    #[error("Failed to parse YAML: {0}")]
    YamlError(#[from] serde_yaml::Error),
    #[error("Invalid configuration: {0}")]
    ValidationError(String),
}

#[derive(Serialize, Deserialize, Validate, Clone)]
pub struct Auth {
    #[serde(default = "default_session_ttl")]
    #[validate(range(min = 60, max = 2_592_000))]
    pub session_ttl_seconds: u64,
    #[serde(default = "default_login_throttle")]
    #[validate(range(min = 1, max = 300))]
    pub login_throttle_seconds: u64,
    #[serde(default)]
    pub password_file: Option<String>,
    pub password_hash: Option<String>,
    #[serde(skip)]
    pub password_secret: Option<String>,
    #[serde(default = "default_secure_cookie")]
    pub secure_cookie: bool,
    #[serde(default = "default_same_site")]
    pub cookie_same_site: String,
    #[serde(default)]
    pub public_origin: Option<String>,
}
impl std::fmt::Debug for Auth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Auth")
            .field("session_ttl_seconds", &self.session_ttl_seconds)
            .field("login_throttle_seconds", &self.login_throttle_seconds)
            .field("password_file", &self.password_file)
            .field("password_hash", &"[REDACTED]")
            .field("password_secret", &"[REDACTED]")
            .field("secure_cookie", &self.secure_cookie)
            .field("cookie_same_site", &self.cookie_same_site)
            .field("public_origin", &self.public_origin)
            .finish()
    }
}

fn default_session_ttl() -> u64 {
    28_800
}
fn default_login_throttle() -> u64 {
    2
}
fn default_same_site() -> String {
    "strict".into()
}
fn default_secure_cookie() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct Config {
    #[validate(range(
        min = 5,
        max = 3600,
        message = "Discovery interval must be between 5 and 3600 seconds"
    ))]
    pub discovery_interval: u32,

    #[validate(custom(function = "validate_socket_path"))]
    pub docker_socket_path: String,

    /// Explicit Docker engines to include in the topology. When omitted, the
    /// legacy `docker_socket_path` is used as a single local engine.
    #[serde(default)]
    pub docker_hosts: Vec<DockerHostConfig>,

    #[validate(range(
        min = 1,
        max = 300,
        message = "Docker timeout must be between 1 and 300 seconds"
    ))]
    pub docker_timeout_seconds: u64,

    #[validate(custom(function = "validate_bind_address"))]
    pub bind_address: String,

    #[validate(custom(function = "validate_theme"))]
    pub frontend_theme: String,

    #[serde(default)]
    pub demo_mode: bool,

    /// Explicit read-only Compose model sources, keyed to a Docker Engine and project.
    #[serde(default)]
    pub compose_sources: Vec<ComposeSource>,

    /// Opt-in bounded providers for application references.
    #[serde(default)]
    pub application_reference_sources: Vec<ApplicationReferenceSource>,

    /// Opt-in Traefik labels or read-only NPM route exports from the default engine.
    #[serde(default)]
    pub proxy_route_sources: Vec<ProxyRouteSource>,

    /// Operator supplied LAN/public intent for route summaries.
    #[serde(default)]
    pub proxy_route_visibility: Vec<ProxyRouteVisibility>,

    /// Additional LAN CIDRs scoped to an Engine; Engine LAN subnets are used as well.
    #[serde(default)]
    pub exposure_lan_networks: Vec<ExposureLanNetwork>,

    /// Opt-in bounded snapshots of host listeners, keyed to an Engine.
    #[serde(default)]
    pub host_listener_sources: Vec<HostListenerSource>,

    /// Operator supplied host-network listener hints, keyed to an Engine.
    #[serde(default)]
    pub host_listener_hints: Vec<HostListenerHint>,

    /// Add non-authoritative estimates from Docker exposed-port metadata.
    #[serde(default)]
    pub host_listener_estimates_enabled: bool,

    #[serde(default)]
    #[validate(nested)]
    pub auth: Option<Auth>,
}

/// One explicitly configured, pre-resolved Compose YAML file.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ComposeSource {
    /// Docker Engine ID for this Compose project when multiple engines are configured.
    #[serde(default)]
    pub host_id: Option<String>,
    #[validate(length(min = 1))]
    pub project: String,
    #[validate(length(min = 1))]
    pub path: String,
    /// Profiles explicitly activated for this project. Omitted profiles remain inactive.
    #[serde(default)]
    pub active_profiles: Vec<String>,
}

/// One explicitly selected environment key or mounted JSON pointer.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ApplicationReferenceSource {
    pub engine_id: String,
    pub project: String,
    pub service: String,
    pub reference_id: String,
    pub kind: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub pointer: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub expected_host: Option<String>,
    #[serde(default)]
    pub target_container: Option<String>,
}

/// One explicitly configured reverse-proxy source on the default Docker engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ProxyRouteSource {
    #[validate(length(min = 1, max = 32))]
    pub provider: String,
    #[serde(default)]
    pub path: Option<String>,
    /// Read-only directory containing rendered NPM proxy-host files.
    #[serde(default)]
    pub config_dir: Option<String>,
    /// Docker network used for conservative NPM target matching.
    #[serde(default)]
    pub network: Option<String>,
    /// Stable proxy identity used to scope route IDs.
    #[serde(default)]
    pub proxy_id: Option<String>,
    /// Traefik Docker provider exposedByDefault setting.
    #[serde(default = "default_proxy_exposed_by_default")]
    pub exposed_by_default: bool,
}

fn default_proxy_exposed_by_default() -> bool {
    true
}

/// Explicit visibility intent for one default-engine route.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ProxyRouteVisibility {
    pub engine_id: String,
    pub provider: String,
    pub proxy_id: String,
    pub route_id: String,
    pub visibility: String,
}

/// An additional subnet considered LAN reachable on one engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ExposureLanNetwork {
    pub engine_id: String,
    pub cidr: String,
}

/// One external observer snapshot file for a Docker Engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct HostListenerSource {
    pub engine_id: String,
    pub path: String,
}

/// An operator supplied host-network listener hint.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct HostListenerHint {
    pub engine_id: String,
    #[serde(default)]
    pub container_id: Option<String>,
    #[serde(default)]
    pub container_name: Option<String>,
    pub protocol: String,
    pub address: Option<String>,
    pub port: u16,
    #[serde(default)]
    pub description: Option<String>,
}

/// Connection and LAN metadata for one named Docker Engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct DockerHostConfig {
    #[validate(length(min = 1))]
    pub id: String,
    #[validate(length(min = 1))]
    pub name: String,
    /// Docker API URL. Use `unix:///...` locally and `https://...` for TLS.
    pub endpoint: String,
    /// Address assigned to this Docker host on the configured LAN.
    #[serde(default)]
    pub lan_address: Option<String>,
    /// LAN CIDRs visible in this installation's topology.
    #[serde(default)]
    pub lan_subnets: Vec<String>,
    /// CA, client certificate, and key paths for authenticated TLS endpoints.
    #[serde(default)]
    pub tls: Option<DockerTlsConfig>,
}

/// Mutual TLS credentials for a remote Docker Engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct DockerTlsConfig {
    pub ca_cert: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
}

/// A parsed Docker Engine transport accepted by configuration and client setup.
pub(crate) enum DockerEndpoint<'a> {
    Unix {
        path: &'a str,
    },
    MutualTls {
        authority: Authority,
        credentials: &'a DockerTlsConfig,
    },
}

/// Parse and validate a Docker endpoint once for both configuration and connection setup.
pub(crate) fn parse_docker_endpoint(
    host: &DockerHostConfig,
) -> Result<DockerEndpoint<'_>, ConfigError> {
    let invalid = |reason: &str| {
        ConfigError::ValidationError(format!(
            "Docker host {} has an invalid endpoint: {reason}",
            host.id
        ))
    };
    if let Some(path) = host.endpoint.strip_prefix("unix://") {
        if host.tls.is_some() {
            return Err(invalid("Unix sockets do not use TLS credentials"));
        }
        if !Path::new(path).is_absolute() {
            return Err(invalid("Unix socket path must be absolute"));
        }
        return Ok(DockerEndpoint::Unix { path });
    }

    let endpoint = host
        .endpoint
        .parse::<Uri>()
        .map_err(|_| invalid("expected unix://, https://, or tcp://"))?;
    if !matches!(endpoint.scheme_str(), Some("https" | "tcp")) {
        return Err(invalid("only HTTPS/TCP with mutual TLS is supported"));
    }
    let authority = endpoint
        .authority()
        .filter(|authority| !authority.host().is_empty() && !authority.as_str().contains('@'))
        .cloned()
        .ok_or_else(|| invalid("remote endpoint must include a host authority"))?;
    if (!endpoint.path().is_empty() && endpoint.path() != "/") || endpoint.query().is_some() {
        return Err(invalid(
            "remote endpoint must contain only a host authority",
        ));
    }

    let credentials = host
        .tls
        .as_ref()
        .ok_or_else(|| invalid("remote endpoints require mutual TLS credentials"))?;
    if credentials.ca_cert.as_os_str().is_empty()
        || credentials.client_cert.as_os_str().is_empty()
        || credentials.client_key.as_os_str().is_empty()
    {
        return Err(invalid("TLS certificate paths cannot be empty"));
    }
    Ok(DockerEndpoint::MutualTls {
        authority,
        credentials,
    })
}

fn validate_socket_path(path: &str) -> Result<(), ValidationError> {
    if path.is_empty() {
        return Err(ValidationError::new("Socket path cannot be empty"));
    }
    Ok(())
}

fn validate_bind_address(address: &str) -> Result<(), ValidationError> {
    if address.is_empty() {
        return Err(ValidationError::new("Bind address cannot be empty"));
    }

    // Use std::net::SocketAddr for proper validation
    if std::net::SocketAddr::from_str(address).is_err() {
        return Err(ValidationError::new(
            "Invalid socket address format (expected IP:PORT)",
        ));
    }

    Ok(())
}

fn validate_theme(theme: &str) -> Result<(), ValidationError> {
    if theme.is_empty() {
        return Err(ValidationError::new("Theme cannot be empty"));
    }
    match theme.to_lowercase().as_str() {
        "light" | "dark" => Ok(()),
        _ => Err(ValidationError::new(
            "Theme must be either 'light' or 'dark'",
        )),
    }
}

impl Config {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        debug!("Attempting to load configuration from: {:?}", path);

        // Read the file contents
        let contents = match fs::read_to_string(&path) {
            Ok(content) => {
                info!("Successfully read configuration file");
                content
            }
            Err(e) => {
                error!("Failed to read configuration file: {}", e);
                return Err(ConfigError::FileError(e));
            }
        };

        // Parse YAML content
        let mut config: Config = match serde_yaml::from_str(&contents) {
            Ok(cfg) => {
                info!("Successfully parsed YAML configuration");
                cfg
            }
            Err(e) => {
                error!("Failed to parse YAML: {}", e);
                return Err(ConfigError::YamlError(e));
            }
        };

        let env_hash = auth_environment_value(
            std::env::var("DOCKER_WEB_PASSWORD_HASH"),
            "DOCKER_WEB_PASSWORD_HASH",
        )?;
        let env_file = auth_environment_value(
            std::env::var("DOCKER_WEB_PASSWORD_FILE"),
            "DOCKER_WEB_PASSWORD_FILE",
        )?;
        if env_hash.is_some() || env_file.is_some() {
            let session_ttl_seconds = match std::env::var("DOCKER_WEB_SESSION_TTL_SECONDS") {
                Ok(value) if !value.is_empty() => value.parse().map_err(|_| {
                    ConfigError::ValidationError(
                        "DOCKER_WEB_SESSION_TTL_SECONDS must be an integer".into(),
                    )
                })?,
                _ => default_session_ttl(),
            };
            let secure_cookie = match std::env::var("DOCKER_WEB_SECURE_COOKIE") {
                Ok(value) if value.eq_ignore_ascii_case("true") => true,
                Ok(value) if value.eq_ignore_ascii_case("false") => false,
                Ok(_) => {
                    return Err(ConfigError::ValidationError(
                        "DOCKER_WEB_SECURE_COOKIE must be true or false".into(),
                    ));
                }
                Err(_) => default_secure_cookie(),
            };
            let login_throttle_seconds = match std::env::var("DOCKER_WEB_LOGIN_THROTTLE_SECONDS") {
                Ok(value) if !value.is_empty() => value.parse().map_err(|_| {
                    ConfigError::ValidationError(
                        "DOCKER_WEB_LOGIN_THROTTLE_SECONDS must be an integer".into(),
                    )
                })?,
                _ => default_login_throttle(),
            };
            config.auth = Some(Auth {
                session_ttl_seconds,
                login_throttle_seconds,
                password_file: env_file,
                password_hash: env_hash,
                password_secret: None,
                secure_cookie,
                cookie_same_site: std::env::var("DOCKER_WEB_COOKIE_SAME_SITE")
                    .unwrap_or_else(|_| default_same_site()),
                public_origin: std::env::var("DOCKER_WEB_PUBLIC_ORIGIN")
                    .ok()
                    .filter(|value| !value.is_empty()),
            });
        }

        if let Some(auth) = config.auth.clone() {
            if auth.public_origin.is_none() {
                return Err(ConfigError::ValidationError(
                    "public_origin is required when authentication is enabled".into(),
                ));
            }
            if !matches!(
                auth.cookie_same_site.to_ascii_lowercase().as_str(),
                "strict" | "lax" | "none"
            ) || (auth.cookie_same_site.eq_ignore_ascii_case("none") && !auth.secure_cookie)
            {
                return Err(ConfigError::ValidationError(
                    "cookie_same_site must be strict or lax, or none with secure_cookie enabled"
                        .into(),
                ));
            }
            if let Some(origin) = &auth.public_origin
                && !is_valid_public_origin(origin)
            {
                return Err(ConfigError::ValidationError(
                    "public_origin must be an exact HTTP or HTTPS origin".into(),
                ));
            }
            if !auth.secure_cookie
                && !auth
                    .public_origin
                    .as_deref()
                    .is_some_and(is_loopback_http_origin)
            {
                return Err(ConfigError::ValidationError(
                    "secure_cookie can be disabled only with a loopback HTTP public_origin".into(),
                ));
            }
            let hash = auth
                .password_hash
                .as_deref()
                .filter(|value| !value.is_empty());
            let file = auth
                .password_file
                .as_deref()
                .filter(|value| !value.is_empty());
            if hash.is_some() == file.is_some() {
                return Err(ConfigError::ValidationError(
                    "Authentication requires exactly one of password_hash or password_file".into(),
                ));
            }
            if let Some(path) = file {
                let password = fs::read_to_string(path)?;
                let password = password.trim_end_matches(['\r', '\n']);
                if password.trim().is_empty() {
                    return Err(ConfigError::ValidationError(
                        "Password file cannot be empty".into(),
                    ));
                }
                let request_size = serde_json::json!({ "password": password })
                    .to_string()
                    .len();
                if request_size > LOGIN_REQUEST_MAX_BYTES {
                    return Err(ConfigError::ValidationError(
                        "Password file exceeds the maximum login request size".into(),
                    ));
                }
                if let Some(auth) = config.auth.as_mut() {
                    auth.password_secret = Some(password.to_owned());
                }
            }
            if let Some(hash) = hash
                && !validate_password_hash(hash)
            {
                return Err(ConfigError::ValidationError(
                    "password_hash must be an Argon2id PHC hash with bounded work factors".into(),
                ));
            }
        }

        let mut host_ids = std::collections::HashSet::new();
        for host in &config.docker_hosts {
            host.validate().map_err(|errors| {
                ConfigError::ValidationError(format!("Invalid Docker host: {errors}"))
            })?;
            if !host_ids.insert(&host.id) {
                return Err(ConfigError::ValidationError(format!(
                    "Duplicate Docker host ID: {}",
                    host.id
                )));
            }
            parse_docker_endpoint(host)?;
            if host
                .lan_address
                .as_deref()
                .is_some_and(|address| address.parse::<std::net::IpAddr>().is_err())
            {
                return Err(ConfigError::ValidationError(format!(
                    "Docker host {} has an invalid LAN address",
                    host.id
                )));
            }
            for subnet in &host.lan_subnets {
                let valid = crate::ip_network::parse_cidr(subnet).is_some();
                if !valid {
                    return Err(ConfigError::ValidationError(format!(
                        "Docker host {} has an invalid LAN subnet: {subnet}",
                        host.id
                    )));
                }
            }
        }

        if let Ok(sources) = std::env::var("DOCKER_WEB_COMPOSE_SOURCES") {
            config.compose_sources = serde_json::from_str(&sources).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_COMPOSE_SOURCES must be a JSON array of Compose source objects: {error}"
                ))
            })?;
        }
        if let Ok(sources) = std::env::var("DOCKER_WEB_APPLICATION_REFERENCE_SOURCES") {
            config.application_reference_sources = serde_json::from_str(&sources).map_err(|error| {
                let _ = error;
                ConfigError::ValidationError("DOCKER_WEB_APPLICATION_REFERENCE_SOURCES must be a valid JSON array of application reference sources".into())
            })?;
        }
        if let Ok(sources) = std::env::var("DOCKER_WEB_PROXY_ROUTE_SOURCES") {
            config.proxy_route_sources = serde_json::from_str(&sources).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_PROXY_ROUTE_SOURCES must be a JSON array of provider/path objects: {error}"
                ))
            })?;
        }
        if let Ok(visibility) = std::env::var("DOCKER_WEB_PROXY_ROUTE_VISIBILITY") {
            config.proxy_route_visibility = serde_json::from_str(&visibility).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_PROXY_ROUTE_VISIBILITY must be a JSON array: {error}"
                ))
            })?;
        }
        if let Ok(networks) = std::env::var("DOCKER_WEB_EXPOSURE_LAN_NETWORKS") {
            config.exposure_lan_networks = serde_json::from_str(&networks).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_EXPOSURE_LAN_NETWORKS must be a JSON array of engine_id/cidr objects: {error}"
                ))
            })?;
        }
        if let Ok(sources) = std::env::var("DOCKER_WEB_HOST_LISTENER_SOURCES") {
            config.host_listener_sources = serde_json::from_str(&sources).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_HOST_LISTENER_SOURCES must be a JSON array: {error}"
                ))
            })?;
        }
        if let Ok(hints) = std::env::var("DOCKER_WEB_HOST_LISTENER_HINTS") {
            config.host_listener_hints = serde_json::from_str(&hints).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_HOST_LISTENER_HINTS must be a JSON array: {error}"
                ))
            })?;
        }
        if let Ok(enabled) = std::env::var("DOCKER_WEB_HOST_LISTENER_ESTIMATES_ENABLED") {
            config.host_listener_estimates_enabled = enabled.parse().map_err(|_| {
                ConfigError::ValidationError(
                    "DOCKER_WEB_HOST_LISTENER_ESTIMATES_ENABLED must be true or false".into(),
                )
            })?;
        }
        let engine_ids: Vec<&str> = if config.docker_hosts.is_empty() {
            vec!["local"]
        } else {
            config
                .docker_hosts
                .iter()
                .map(|host| host.id.as_str())
                .collect()
        };
        let mut reference_source_ids = std::collections::HashSet::new();
        if config.application_reference_sources.len() > 32
            || config.application_reference_sources.iter().any(|source| {
                let base_valid = engine_ids.contains(&source.engine_id.as_str())
                    && valid_compose_identifier(&source.project)
                    && valid_compose_identifier(&source.service)
                    && valid_reference_id(&source.reference_id)
                    && source.network.as_deref().is_none_or(|name| {
                        !name.is_empty() && name.len() <= 255 && name.is_ascii()
                    })
                    && (source.expected_host.is_some() == source.target_container.is_some())
                    && source
                        .expected_host
                        .as_deref()
                        .is_none_or(valid_reference_host)
                    && source.target_container.as_deref().is_none_or(|name| {
                        !name.is_empty() && name.len() <= 255 && !name.starts_with('/')
                    });
                let kind_valid =
                    match source.kind.as_str() {
                        "mounted_json" => {
                            source.path.as_deref().is_some_and(|path| {
                                path.len() <= 512 && Path::new(path).is_absolute()
                            }) && source.pointer.as_deref().is_some_and(valid_json_pointer)
                                && source.key.is_none()
                        }
                        "environment" => {
                            source.key.as_deref().is_some_and(valid_environment_key)
                                && source.path.is_none()
                                && source.pointer.is_none()
                        }
                        _ => false,
                    };
                let identity = (
                    source.engine_id.clone(),
                    source.project.clone(),
                    source.service.clone(),
                    source.kind.clone(),
                    source.reference_id.clone(),
                );
                !base_valid || !kind_valid || !reference_source_ids.insert(identity)
            })
        {
            return Err(ConfigError::ValidationError("Application reference sources must be valid, unique, configured Engine selectors and no more than 32 sources".into()));
        }
        let mut listener_source_engines = std::collections::HashSet::new();
        if config.host_listener_sources.iter().any(|source| {
            let engine_id = if source.engine_id == "default" {
                engine_ids.first().copied().unwrap_or("local")
            } else {
                source.engine_id.as_str()
            };
            !engine_ids.contains(&engine_id)
                || source.path.len() > 512
                || !Path::new(&source.path).is_absolute()
                || !listener_source_engines.insert(engine_id.to_owned())
        }) {
            return Err(ConfigError::ValidationError(
                "Host listener sources require a unique configured engine and an absolute path up to 512 bytes".into(),
            ));
        }
        if config.host_listener_hints.iter().any(|hint| {
            (hint.engine_id != "default" && !engine_ids.contains(&hint.engine_id.as_str()))
                || hint.container_id.is_some() == hint.container_name.is_some()
                || hint.container_id.as_deref().is_some_and(|id| {
                    id.len() != 64
                        || !id
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
                || hint.container_name.as_deref().is_some_and(|name| {
                    name.is_empty() || name.len() > 255 || name.starts_with('/')
                })
                || !matches!(hint.protocol.as_str(), "tcp" | "udp")
                || hint
                    .address
                    .as_deref()
                    .is_some_and(|address| address.parse::<std::net::IpAddr>().is_err())
                || hint.port == 0
        }) {
            return Err(ConfigError::ValidationError(
                "Host listener hints require a configured engine, valid selector, protocol, address, and port".into(),
            ));
        }
        if config.exposure_lan_networks.iter().any(|network| {
            crate::ip_network::parse_cidr(&network.cidr).is_none()
                || (network.engine_id != "default"
                    && !engine_ids.contains(&network.engine_id.as_str()))
        }) {
            return Err(ConfigError::ValidationError(
                "Exposure LAN networks require a configured engine ID and valid CIDR".into(),
            ));
        }
        for source in &mut config.compose_sources {
            if source.host_id.is_none() {
                if engine_ids.len() != 1 {
                    return Err(ConfigError::ValidationError(format!(
                        "Compose source {} must set host_id when multiple Docker hosts are configured",
                        source.project
                    )));
                }
                source.host_id = engine_ids.first().map(|id| (*id).to_owned());
            }
            let host_id = source.host_id.as_deref().unwrap_or_default();
            if !engine_ids.contains(&host_id) {
                return Err(ConfigError::ValidationError(format!(
                    "Compose source {} references unknown Docker host {host_id}",
                    source.project
                )));
            }
            if !valid_compose_identifier(&source.project)
                || source.path.len() > 512
                || !Path::new(&source.path).is_absolute()
                || source.active_profiles.len() > 64
                || source.active_profiles.iter().any(|profile| {
                    profile.len() > 128 || (profile != "*" && !valid_compose_profile(profile))
                })
            {
                return Err(ConfigError::ValidationError(
                    "Compose sources require a valid project identifier, an absolute path up to 512 bytes, and at most 64 valid active profiles".into(),
                ));
            }
        }
        if config.proxy_route_sources.iter().any(|source| {
            !matches!(source.provider.as_str(), "traefik" | "nginx_proxy_manager")
                || source
                    .path
                    .as_deref()
                    .is_some_and(|path| path.len() > 512 || !Path::new(path).is_absolute())
                || (source.provider == "nginx_proxy_manager"
                    && (source.path.is_some() == source.config_dir.is_some()))
                || (source.provider == "nginx_proxy_manager"
                    && source.config_dir.is_some()
                    && (source.proxy_id.is_none() || source.network.is_none()))
                || source
                    .config_dir
                    .as_deref()
                    .is_some_and(|path| path.len() > 512 || !Path::new(path).is_absolute())
                || (source.provider == "traefik"
                    && (source.path.is_some() || source.config_dir.is_some()))
                || (source.provider == "traefik" && source.network.is_some())
                || (source.provider == "traefik" && source.proxy_id.is_none())
                || source
                    .network
                    .as_deref()
                    .is_some_and(|network| !valid_compose_identifier(network))
                || source
                    .proxy_id
                    .as_deref()
                    .is_some_and(|id| !valid_compose_identifier(id))
        }) {
            return Err(ConfigError::ValidationError(
                "Proxy route sources require a supported provider and a safe source path".into(),
            ));
        }
        let npm_sources = config
            .proxy_route_sources
            .iter()
            .filter(|source| source.provider == "nginx_proxy_manager")
            .collect::<Vec<_>>();
        let mut identity_sources = std::collections::HashMap::<&str, (usize, bool)>::new();
        for source in &npm_sources {
            let entry = identity_sources
                .entry(source.proxy_id.as_deref().unwrap_or("nginx-proxy-manager"))
                .or_default();
            entry.0 += 1;
            entry.1 |= source.config_dir.is_some();
        }
        if identity_sources
            .values()
            .any(|(count, has_directory)| *count > 1 && *has_directory)
        {
            return Err(ConfigError::ValidationError("Nginx Proxy Manager proxy identities must be unique when a directory source is configured".into()));
        }
        if config
            .proxy_route_sources
            .iter()
            .filter(|source| source.provider == "traefik")
            .count()
            > 1
        {
            return Err(ConfigError::ValidationError(
                "At most one Traefik Docker-label source may be configured per engine".into(),
            ));
        }
        if config.proxy_route_visibility.iter().any(|item| {
            !matches!(item.provider.as_str(), "traefik" | "nginx_proxy_manager")
                || !matches!(item.visibility.as_str(), "lan_only" | "public")
                || (item.engine_id != "default" && !engine_ids.contains(&item.engine_id.as_str()))
                || !valid_compose_identifier(&item.proxy_id)
                || !valid_compose_identifier(&item.route_id)
        }) {
            return Err(ConfigError::ValidationError(
                "Proxy route visibility requires a configured Engine ID and lan_only/public intent"
                    .into(),
            ));
        }

        // Validate configuration
        debug!("Validating configuration...");
        if let Err(errors) = config.validate() {
            let err_msg = errors.to_string();
            error!("Configuration validation failed: {}", err_msg);
            return Err(ConfigError::ValidationError(err_msg));
        }

        info!("Configuration loaded and validated successfully");
        Ok(config)
    }
}

fn valid_compose_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_reference_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn valid_environment_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.is_ascii()
        && (value.as_bytes()[0].is_ascii_alphabetic() || value.as_bytes()[0] == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_json_pointer(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    if !value.starts_with('/') {
        return false;
    }
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'~' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'0' | b'1') {
                return false;
            }
            i += 1;
        }
        i += 1;
    }
    true
}

fn valid_reference_host(value: &str) -> bool {
    if value.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    value.len() <= 253
        && value.is_ascii()
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_compose_profile(value: &str) -> bool {
    !value.is_empty()
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn auth_environment_value(
    value: Result<String, VarError>,
    name: &str,
) -> Result<Option<String>, ConfigError> {
    match value {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(ConfigError::ValidationError(format!(
            "{name} must contain valid Unicode"
        ))),
    }
}

fn validate_password_hash(value: &str) -> bool {
    let Ok(parsed) = argon2::password_hash::phc::PasswordHash::new(value) else {
        return false;
    };
    if parsed.algorithm.as_str() != "argon2id"
        || parsed.version != Some(19)
        || parsed
            .salt
            .as_ref()
            .is_none_or(|salt| salt.as_ref().len() < 8)
        || parsed
            .hash
            .as_ref()
            .is_none_or(|hash| hash.as_ref().len() < 16)
        || parsed.params.iter().count() != 3
    {
        return false;
    }
    let (Some(memory), Some(iterations), Some(parallelism)) = (
        parsed.params.get_decimal("m"),
        parsed.params.get_decimal("t"),
        parsed.params.get_decimal("p"),
    ) else {
        return false;
    };
    (8192..=65536).contains(&memory)
        && (1..=5).contains(&iterations)
        && (1..=4).contains(&parallelism)
        && argon2::Params::new(memory, iterations, parallelism, None).is_ok()
}

fn is_valid_public_origin(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && (url.scheme() == "https" || is_loopback_http_origin(value))
            && matches!(url.path(), "/" | "")
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

fn is_loopback_http_origin(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "http"
            && url.host().is_some_and(|host| match host {
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
                url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
            })
    })
}

#[cfg(test)]
mod auth_environment_tests {
    use super::*;

    #[test]
    fn auth_environment_value_missing_or_empty_is_disabled() {
        // GIVEN an absent or empty authentication environment variable
        // WHEN its value is normalized
        // THEN it is treated as unset
        assert_eq!(
            auth_environment_value(Err(VarError::NotPresent), "SECRET").unwrap(),
            None
        );
        assert_eq!(
            auth_environment_value(Ok(String::new()), "SECRET").unwrap(),
            None
        );
    }

    #[test]
    fn auth_environment_value_non_unicode_fails_without_disclosing_value() {
        // GIVEN an authentication environment variable that is not valid Unicode
        // WHEN its value is normalized
        // THEN configuration fails with a name-only error
        let error = auth_environment_value(
            Err(VarError::NotUnicode(std::ffi::OsString::from("private"))),
            "DOCKER_WEB_PASSWORD_HASH",
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("DOCKER_WEB_PASSWORD_HASH"));
        assert!(!message.contains("private"));
    }
}
