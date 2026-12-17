use log::{debug, error, info};
use serde::{Deserialize, Serialize};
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

    /// Explicit read-only Compose model sources, keyed to a Docker Engine and Compose project.
    #[serde(default)]
    pub compose_sources: Vec<ComposeSource>,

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

        if let Ok(sources) = std::env::var("DOCKER_WEB_COMPOSE_SOURCES") {
            config.compose_sources = serde_json::from_str(&sources).map_err(|error| {
                ConfigError::ValidationError(format!(
                    "DOCKER_WEB_COMPOSE_SOURCES must be a JSON array of project/path objects with an optional host_id: {error}"
                ))
            })?;
        }
        if config.compose_sources.iter().any(|source| {
            source
                .host_id
                .as_ref()
                .is_some_and(|host_id| host_id.trim().is_empty() || host_id.len() > 128)
                || !valid_compose_identifier(&source.project)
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

        // Authentication is not implemented, so reject configurations that
        // would otherwise imply that credentials protect the API.
        if config.auth.is_some() {
            let message = "Authentication configuration is not supported";
            error!("Configuration validation failed: {}", message);
            return Err(ConfigError::ValidationError(message.to_string()));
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
