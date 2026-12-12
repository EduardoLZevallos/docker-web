use log::{debug, error, info};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use thiserror::Error;
use validator::{Validate, ValidationError};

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

    /// Explicit read-only Compose model sources, keyed to a Compose project.
    #[serde(default)]
    pub compose_sources: Vec<ComposeSource>,

    /// Explicit reverse-proxy configuration exports. Paths must be mounted read-only.
    #[serde(default)]
    pub proxy_route_sources: Vec<ProxyRouteSource>,

    /// Operator supplied LAN/public intent consumed by the exposure view.
    #[serde(default)]
    pub proxy_route_visibility: Vec<ProxyRouteVisibility>,

    /// Explicit LAN CIDRs for published bindings on the named engine.
    #[serde(default)]
    pub exposure_lan_networks: Vec<ExposureLanNetwork>,

    /// Read-only external host listener snapshot files, keyed by engine.
    #[serde(default)]
    pub host_listener_sources: Vec<HostListenerSource>,
    /// Explicit operator supplied host listener hints.
    #[serde(default)]
    pub host_listener_hints: Vec<HostListenerHint>,
    /// Opt in to estimates from exposed-port metadata.
    #[serde(default)]
    pub host_listener_estimates_enabled: bool,

    #[serde(default)]
    #[validate(nested)]
    pub auth: Option<Auth>,
}

/// One explicitly configured, pre-resolved Compose YAML file.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ComposeSource {
    #[validate(length(min = 1))]
    pub project: String,
    #[validate(length(min = 1))]
    pub path: String,
    /// Profiles explicitly activated for this project. Omitted profiles remain inactive.
    #[serde(default)]
    pub active_profiles: Vec<String>,
}

/// One opt-in reverse-proxy source on the default Docker engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ProxyRouteSource {
    #[validate(length(min = 1, max = 32))]
    pub provider: String,
    #[serde(default)]
    pub path: Option<String>,
    /// Explicit Docker network used to resolve NPM upstream addresses.
    #[serde(default)]
    pub network: Option<String>,
    /// Stable proxy identity, required for Traefik label attribution and optional for NPM.
    #[serde(default)]
    pub proxy_id: Option<String>,
    /// Traefik Docker-provider `exposedByDefault` setting used for label eligibility.
    #[serde(default = "default_proxy_exposed_by_default")]
    pub exposed_by_default: bool,
}

fn default_proxy_exposed_by_default() -> bool {
    true
}

/// Explicit visibility handoff for issue #68; no hostname based inference is performed.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ProxyRouteVisibility {
    pub engine_id: String,
    pub provider: String,
    pub proxy_id: String,
    pub route_id: String,
    pub visibility: String,
}

/// An explicitly configured subnet considered LAN reachable on one engine.
#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct ExposureLanNetwork {
    pub engine_id: String,
    pub cidr: String,
}

/// One external observer snapshot file for a Docker engine.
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

fn validate_socket_path(path: &str) -> Result<(), ValidationError> {
    if path.is_empty() {
        return Err(ValidationError::new("Socket path cannot be empty"));
    }
    Ok(())
}

fn valid_cidr(value: &str) -> bool {
    let Some((address, prefix)) = value.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => prefix <= 32,
        Ok(std::net::IpAddr::V6(_)) => prefix <= 128,
        Err(_) => false,
    }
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

        if let Ok(sources) = std::env::var("DOCKER_WEB_COMPOSE_SOURCES") {
            config.compose_sources = serde_json::from_str(&sources).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_COMPOSE_SOURCES must be a JSON array of project/path objects: {error}"
                ))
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
        if config.host_listener_sources.iter().any(|source| {
            source.engine_id != "default"
                || source.path.len() > 512
                || !std::path::Path::new(&source.path).is_absolute()
        }) {
            return Err(ConfigError::ValidationError("Host listener sources require the default engine and an absolute path up to 512 bytes".into()));
        }
        if config
            .host_listener_sources
            .iter()
            .filter(|source| source.engine_id == "default")
            .count()
            > 1
        {
            return Err(ConfigError::ValidationError(
                "At most one host listener source may be configured per engine".into(),
            ));
        }
        if config.host_listener_hints.iter().any(|hint| {
            hint.engine_id != "default"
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
            return Err(ConfigError::ValidationError("Host listener hints require a valid selector, protocol, address, port and default engine".into()));
        }
        if config
            .exposure_lan_networks
            .iter()
            .any(|network| network.engine_id != "default" || !valid_cidr(&network.cidr))
        {
            return Err(ConfigError::ValidationError(
                "Exposure LAN networks require a valid CIDR and the configured default engine"
                    .into(),
            ));
        }
        if config.proxy_route_sources.iter().any(|source| {
            !matches!(source.provider.as_str(), "traefik" | "nginx_proxy_manager")
                || source.path.as_deref().is_some_and(|path| {
                    path.len() > 512 || !std::path::Path::new(path).is_absolute()
                })
                || (source.provider == "nginx_proxy_manager" && source.path.is_none())
                || (source.provider == "traefik" && source.path.is_some())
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
                "Proxy route sources require a supported provider and an absolute path up to 512 bytes".into(),
            ));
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
                || item.engine_id != "default"
                || !valid_compose_identifier(&item.proxy_id)
                || !valid_compose_identifier(&item.route_id)
        }) {
            return Err(ConfigError::ValidationError(
                "Proxy route visibility requires default-engine keys and lan_only/public intent"
                    .into(),
            ));
        }
        if config.compose_sources.iter().any(|source| {
            !valid_compose_identifier(&source.project)
                || source.path.len() > 512
                || !std::path::Path::new(&source.path).is_absolute()
                || source.active_profiles.len() > 64
                || source.active_profiles.iter().any(|profile| {
                    profile.len() > 128 || (profile != "*" && !valid_compose_profile(profile))
                })
        }) {
            return Err(ConfigError::ValidationError(
                "Compose sources require a valid project identifier, an absolute path up to 512 bytes, and at most 64 active profiles".into(),
            ));
        }

        let env_hash = std::env::var("DOCKER_WEB_PASSWORD_HASH")
            .ok()
            .filter(|v| !v.is_empty());
        let env_file = std::env::var("DOCKER_WEB_PASSWORD_FILE")
            .ok()
            .filter(|v| !v.is_empty());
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
                if password.trim().is_empty() {
                    return Err(ConfigError::ValidationError(
                        "Password file cannot be empty".into(),
                    ));
                }
                if let Some(auth) = config.auth.as_mut() {
                    auth.password_secret = Some(password.trim_end_matches(['\r', '\n']).to_owned());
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

fn valid_compose_profile(value: &str) -> bool {
    !value.is_empty()
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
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
            .is_none_or(|salt| salt.to_string().len() < 11)
        || parsed
            .hash
            .as_ref()
            .is_none_or(|hash| hash.to_string().len() < 22)
    {
        return false;
    }
    let mut memory = None;
    let mut iterations = None;
    let mut parallelism = None;
    let mut seen = HashSet::new();
    for parameter in parsed.params.to_string().split(',') {
        let Some((key, value)) = parameter.split_once('=') else {
            continue;
        };
        if !seen.insert(key) || !matches!(key, "m" | "t" | "p") {
            return false;
        }
        match key {
            "m" => memory = value.parse::<u32>().ok(),
            "t" => iterations = value.parse::<u32>().ok(),
            "p" => parallelism = value.parse::<u32>().ok(),
            _ => {}
        }
    }
    let (Some(memory), Some(iterations), Some(parallelism)) = (memory, iterations, parallelism)
    else {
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
