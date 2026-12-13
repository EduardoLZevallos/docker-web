use actix_web::http::{Uri, uri::Authority};
use log::{debug, error, info};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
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

#[derive(Debug, Serialize, Deserialize, Validate, Clone)]
pub struct Auth {
    #[validate(length(min = 1, message = "Username cannot be empty"))]
    pub username: String,
    pub password_hash: Option<String>,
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

    #[serde(default)]
    #[validate(nested)]
    pub auth: Option<Auth>,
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
        let config: Config = match serde_yaml::from_str(&contents) {
            Ok(cfg) => {
                info!("Successfully parsed YAML configuration");
                cfg
            }
            Err(e) => {
                error!("Failed to parse YAML: {}", e);
                return Err(ConfigError::YamlError(e));
            }
        };

        // Authentication is not implemented, so reject configurations that
        // would otherwise imply that credentials protect the API.
        if config.auth.is_some() {
            let message = "Authentication configuration is not supported";
            error!("Configuration validation failed: {}", message);
            return Err(ConfigError::ValidationError(message.to_string()));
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
                let valid = subnet.rsplit_once('/').is_some_and(|(address, prefix)| {
                    address
                        .parse::<std::net::IpAddr>()
                        .ok()
                        .zip(prefix.parse::<u8>().ok())
                        .is_some_and(|(address, prefix)| {
                            prefix <= if address.is_ipv4() { 32 } else { 128 }
                        })
                });
                if !valid {
                    return Err(ConfigError::ValidationError(format!(
                        "Docker host {} has an invalid LAN subnet: {subnet}",
                        host.id
                    )));
                }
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
