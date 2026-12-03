use docker_web::config::{Config, ConfigError};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use tempfile::tempdir;
use validator::Validate;

// Helper function to create temporary config files for testing
fn create_test_config(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("config.yaml");
    let mut file = File::create(&file_path).unwrap();
    write!(file, "{}", content).unwrap();
    (dir, file_path)
}

#[test_log::test]
fn load_with_valid_config_file_returns_config_object() {
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "info"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    let config = Config::load(config_path).unwrap();

    assert_eq!(config.discovery_interval, 30);
    assert_eq!(config.docker_socket_path, "/var/run/docker.sock");
    assert_eq!(config.logging_level, "info");
    assert_eq!(config.frontend_theme, "light");
    assert!(config.auth.is_none());
    assert!(!config.demo_mode);
}

#[test_log::test]
fn load_with_unsupported_auth_returns_clear_secret_free_error() {
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "info"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "light"
        auth:
          username: "admin"
          password_hash: "must-not-be-logged"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    let result = Config::load(config_path);

    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected unsupported authentication to be rejected");
    };
    assert!(message.contains("Authentication configuration is not supported"));
    assert!(!message.contains("must-not-be-logged"));
}

#[test_log::test]
fn load_with_invalid_discovery_interval_returns_validation_error() {
    // GIVEN a config with an out-of-range discovery interval
    let config_content = r#"
        discovery_interval: 1
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "info"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN validation reports the discovery interval field
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected discovery interval validation to fail");
    };
    assert!(message.contains("discovery_interval"), "{message}");
    assert!(
        message.contains("Discovery interval must be between 5 and 3600 seconds"),
        "{message}"
    );
}

#[test_log::test]
fn load_with_invalid_log_level_returns_validation_error() {
    // GIVEN a config with an unsupported logging level
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "invalid"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN validation reports the logging level field
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected logging level validation to fail");
    };
    assert!(message.contains("logging_level"), "{message}");
    assert!(message.contains("Invalid log level"), "{message}");
}

#[test_log::test]
fn load_with_invalid_theme_returns_validation_error() {
    // GIVEN a config with an unsupported frontend theme
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "info"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "blue"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN validation reports the frontend theme field
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected frontend theme validation to fail");
    };
    assert!(message.contains("frontend_theme"), "{message}");
    assert!(
        message.contains("Theme must be either 'light' or 'dark'"),
        "{message}"
    );
}

#[test_log::test]
fn with_defaults_when_called_returns_default_config() {
    let config = Config::with_defaults();
    assert_eq!(config.discovery_interval, 30);
    assert_eq!(config.docker_socket_path, "/var/run/docker.sock");
    assert_eq!(config.logging_level, "info");
    assert_eq!(config.frontend_theme, "light");
    assert!(config.auth.is_none());
    assert!(!config.demo_mode);

    // Validate that default config passes validation
    assert!(config.validate().is_ok());
}

#[test_log::test]
fn load_with_invalid_bind_address_returns_validation_error() {
    // GIVEN a config with an invalid bind address
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "invalid_address"
        logging_level: "info"
        log_file_path: "/var/log/app.log"
        metrics_log_file_path: "/var/log/metrics.log"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN validation reports the bind address field
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected bind address validation to fail");
    };
    assert!(message.contains("bind_address"), "{message}");
    assert!(
        message.contains("Invalid socket address format"),
        "{message}"
    );
}

#[test_log::test]
fn load_with_non_existent_file_returns_file_error() {
    let result = Config::load("/nonexistent/config.yaml");
    assert!(matches!(result, Err(ConfigError::FileError(_))));
}

#[test_log::test]
fn load_with_invalid_yaml_returns_yaml_error() {
    let config_content = "invalid: yaml: content: [";
    let (_dir, config_path) = create_test_config(config_content);
    let result = Config::load(config_path);
    assert!(matches!(result, Err(ConfigError::YamlError(_))));
}
