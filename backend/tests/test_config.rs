use docker_web::config::{Config, ConfigError};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use tempfile::tempdir;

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
    // GIVEN a valid YAML config with active application settings
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config file is loaded
    let config = Config::load(config_path).unwrap();

    // THEN active settings are returned and optional settings have safe defaults
    assert_eq!(config.discovery_interval, 30);
    assert_eq!(config.docker_socket_path, "/var/run/docker.sock");
    assert_eq!(config.frontend_theme, "light");
    assert!(config.auth.is_none());
    assert!(!config.demo_mode);
}

#[test_log::test]
fn load_with_malformed_password_hash_returns_secret_free_error() {
    // GIVEN a config with an invalid stored password hash
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        auth:
          password_hash: "must-not-be-logged"
          secure_cookie: false
          public_origin: "http://localhost"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config file is loaded
    let result = Config::load(config_path);

    // THEN the invalid hash is rejected without exposing its secret
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected unsupported authentication to be rejected");
    };
    assert!(
        message.contains("password_hash must be an Argon2id PHC hash with bounded work factors")
    );
    assert!(!message.contains("must-not-be-logged"));
}

#[test_log::test]
fn load_with_non_loopback_http_auth_origin_fails_closed() {
    // GIVEN authentication configured for a public HTTP origin
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        auth:
          password_file: "/not-read-before-origin-validation"
          public_origin: "http://inventory.example.com"
    "#;
    let (_dir, config_path) = create_test_config(config_content);

    // WHEN configuration is loaded
    let result = Config::load(config_path);

    // THEN insecure public HTTP authentication is rejected before reading secrets
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected public HTTP auth origin to be rejected");
    };
    assert!(message.contains("public_origin must be an exact HTTP or HTTPS origin"));
}

#[test_log::test]
fn load_with_invalid_discovery_interval_returns_validation_error() {
    // GIVEN a config with an out-of-range discovery interval
    let config_content = r#"
        discovery_interval: 1
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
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
fn load_with_invalid_theme_returns_validation_error() {
    // GIVEN a config with an unsupported frontend theme
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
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
fn load_with_invalid_bind_address_returns_validation_error() {
    // GIVEN a config with an invalid bind address
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "invalid_address"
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
fn load_with_legacy_logging_keys_ignores_unused_values() {
    // GIVEN a deployed config containing obsolete logging keys with unusable values
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        logging_level: "not-a-supported-level"
        log_file_path: ""
        metrics_log_file_path: ""
        frontend_theme: "light"
    "#;
    let (_dir, config_path) = create_test_config(config_content);

    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN unused legacy keys are tolerated and active settings are loaded
    let config = result.expect("legacy logging keys are ignored");
    assert_eq!(config.discovery_interval, 30);
    assert_eq!(config.frontend_theme, "light");
}

#[test_log::test]
fn load_with_non_existent_file_returns_file_error() {
    // GIVEN a path that does not exist
    // WHEN the config loader reads it
    let result = Config::load("/nonexistent/config.yaml");

    // THEN a file error is returned
    assert!(matches!(result, Err(ConfigError::FileError(_))));
}

#[test_log::test]
fn load_with_invalid_yaml_returns_yaml_error() {
    // GIVEN malformed YAML
    let config_content = "invalid: yaml: content: [";
    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config loader parses it
    let result = Config::load(config_path);

    // THEN a YAML error is returned
    assert!(matches!(result, Err(ConfigError::YamlError(_))));
}

#[test_log::test]
fn load_with_traefik_source_missing_proxy_id_returns_validation_error() {
    // GIVEN an opt-in Traefik source without its required stable proxy identity
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 30
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        proxy_route_sources:
          - provider: traefik
    "#;
    let (_dir, config_path) = create_test_config(config_content);

    // WHEN the config loader validates the source
    let result = Config::load(config_path);

    // THEN route identity is rejected before any source is collected
    assert!(matches!(result, Err(ConfigError::ValidationError(_))));
}

#[test_log::test]
fn load_with_traefik_source_defaults_exposed_by_default_to_true() {
    // GIVEN a valid Traefik source with a stable identity and no override
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 30
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        proxy_route_sources:
          - provider: traefik
            proxy_id: traefik-main
    "#;
    let (_dir, config_path) = create_test_config(config_content);

    // WHEN the config loader reads the source
    let config = Config::load(config_path).expect("valid Traefik source");

    // THEN Traefik's documented exposedByDefault behavior has a compatible default
    assert!(config.proxy_route_sources[0].exposed_by_default);
}

#[test_log::test]
fn load_with_invalid_exposure_lan_scope_returns_validation_error() {
    // GIVEN an exposure CIDR with an invalid engine key or address family prefix
    for (engine, cidr) in [
        ("invalid engine", "198.18.48.0/24"),
        ("default", "198.18.48.0/33"),
        ("default", "fd00::/129"),
    ] {
        let content = format!(
            r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 30
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        exposure_lan_networks:
          - engine_id: {engine}
            cidr: "{cidr}"
        "#
        );
        let (_dir, config_path) = create_test_config(&content);

        // WHEN the config loader validates the scope
        let result = Config::load(config_path);

        // THEN the entry cannot classify a binding on this engine
        assert!(matches!(result, Err(ConfigError::ValidationError(_))));
    }
}

#[test_log::test]
fn load_with_actual_engine_exposure_keys_returns_config() {
    // GIVEN exposure settings keyed to an explicit configured Engine ID
    let content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 30
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        exposure_lan_networks:
          - engine_id: alpha
            cidr: "192.168.1.0/24"
        proxy_route_visibility:
          - engine_id: alpha
            provider: traefik
            proxy_id: edge
            route_id: app
            visibility: public
    "#;
    let (_dir, config_path) = create_test_config(content);

    // WHEN the config loader validates the host-scoped settings
    let config = Config::load(config_path).expect("actual Engine IDs should be accepted");

    // THEN both exposure settings retain their explicit Engine key
    assert_eq!(config.exposure_lan_networks[0].engine_id, "alpha");
    assert_eq!(config.proxy_route_visibility[0].engine_id, "alpha");
}
