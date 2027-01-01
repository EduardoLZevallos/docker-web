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

fn config_with_host(endpoint: &str, include_tls: bool) -> String {
    let tls = if include_tls {
        "    tls:\n      ca_cert: /certs/ca.pem\n      client_cert: /certs/client.pem\n      client_key: /certs/client-key.pem\n"
    } else {
        ""
    };
    format!(
        "discovery_interval: 30\ndocker_socket_path: /var/run/docker.sock\ndocker_timeout_seconds: 120\nbind_address: 127.0.0.1:8080\nfrontend_theme: light\ndocker_hosts:\n  - id: remote\n    name: Remote\n    endpoint: '{endpoint}'\n{tls}"
    )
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
fn load_with_supported_unix_https_and_tcp_endpoints_accepts_explicit_transports() {
    // GIVEN named hosts using an absolute Unix socket and mutual TLS HTTPS/TCP authorities
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: "/var/run/docker.sock"
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
        docker_hosts:
          - id: local
            name: Local
            endpoint: unix:///var/run/docker.sock
          - id: https
            name: HTTPS
            endpoint: https://docker.example.net:2376
            tls:
              ca_cert: /certs/ca.pem
              client_cert: /certs/client.pem
              client_key: /certs/client-key.pem
          - id: tcp
            name: TCP with TLS
            endpoint: tcp://docker.example.net:2376
            tls:
              ca_cert: /certs/ca.pem
              client_cert: /certs/client.pem
              client_key: /certs/client-key.pem
    "#;
    let (_dir, config_path) = create_test_config(config_content);

    // WHEN the configuration is loaded
    let config = Config::load(config_path).expect("supported transports validate");

    // THEN all three explicit transport variants are retained
    assert_eq!(config.docker_hosts.len(), 3);
}

#[test_log::test]
fn load_with_unsupported_or_malformed_host_endpoint_rejects_transport() {
    // GIVEN endpoint combinations that are relative, unauthenticated, or malformed
    let cases = [
        ("unix://docker.sock", false, "absolute"),
        ("unix:///var/run/docker.sock", true, "do not use TLS"),
        ("http://docker.example.net:2375", true, "only HTTPS/TCP"),
        ("tcp://docker.example.net:2376", false, "require mutual TLS"),
        (
            "https://user@docker.example.net:2376",
            true,
            "host authority",
        ),
        ("ssh://docker.example.net", true, "only HTTPS/TCP"),
        (
            "https://docker.example.net:2376/v1.44",
            true,
            "only a host authority",
        ),
    ];

    for (endpoint, include_tls, expected_reason) in cases {
        let content = config_with_host(endpoint, include_tls);
        let (_dir, config_path) = create_test_config(&content);

        // WHEN the invalid configuration is loaded
        let result = Config::load(config_path);

        // THEN the reason identifies the unsupported transport rule
        let Err(ConfigError::ValidationError(message)) = result else {
            panic!("expected endpoint {endpoint:?} to be rejected");
        };
        assert!(message.contains(expected_reason), "{endpoint}: {message}");
    }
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
fn load_with_oversized_password_file_rejects_login_incompatible_configuration() {
    // GIVEN a configured password whose encoded login JSON exceeds the endpoint limit
    let dir = tempdir().unwrap();
    let password_path = dir.path().join("password");
    std::fs::write(&password_path, "a".repeat(1010)).unwrap();
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "discovery_interval: 30\ndocker_socket_path: /var/run/docker.sock\ndocker_timeout_seconds: 120\nbind_address: 127.0.0.1:8080\nfrontend_theme: light\nauth:\n  password_file: {}\n  secure_cookie: false\n  public_origin: http://localhost\n",
            password_path.display()
        ),
    )
    .unwrap();

    // WHEN the configuration is loaded
    let result = Config::load(config_path);

    // THEN it fails with a secret-free size error
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected oversized password file to be rejected");
    };
    assert!(message.contains("maximum login request size"), "{message}");
    assert!(!message.contains(&"a".repeat(1010)));
}

#[test_log::test]
fn load_with_escaped_password_file_accounts_for_json_encoding() {
    // GIVEN a password whose quote needs escaping in the JSON login body
    let dir = tempdir().unwrap();
    let password_path = dir.path().join("password");
    let password = format!("{}\"", "a".repeat(1008));
    std::fs::write(&password_path, password).unwrap();
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "discovery_interval: 30\ndocker_socket_path: /var/run/docker.sock\ndocker_timeout_seconds: 120\nbind_address: 127.0.0.1:8080\nfrontend_theme: light\nauth:\n  password_file: {}\n  secure_cookie: false\n  public_origin: http://localhost\n",
            password_path.display()
        ),
    )
    .unwrap();

    // WHEN the config checks the exact serialized login body size
    let result = Config::load(config_path);

    // THEN the extra JSON escape byte is included in the configured bound
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected escaped password to exceed the login body limit");
    };
    assert!(message.contains("maximum login request size"), "{message}");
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
fn load_with_empty_socket_path_returns_validation_error() {
    // GIVEN a config with an empty Docker socket path
    let config_content = r#"
        discovery_interval: 30
        docker_socket_path: ""
        docker_timeout_seconds: 120
        bind_address: "127.0.0.1:8080"
        frontend_theme: "light"
    "#;

    let (_dir, config_path) = create_test_config(config_content);
    // WHEN the config is loaded
    let result = Config::load(config_path);

    // THEN validation reports the socket path field
    let Err(ConfigError::ValidationError(message)) = result else {
        panic!("expected empty socket path validation to fail");
    };
    assert!(message.contains("docker_socket_path"), "{message}");
    assert!(message.contains("Socket path cannot be empty"), "{message}");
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
        docker_hosts:
          - id: alpha
            name: Alpha
            endpoint: "unix:///var/run/docker-alpha.sock"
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
        docker_hosts:
          - id: alpha
            name: Alpha
            endpoint: "unix:///var/run/docker-alpha.sock"
        exposure_lan_networks:
          - engine_id: alpha
            cidr: "192.168.1.0/24"
        proxy_route_visibility:
          - engine_id: alpha
            provider: traefik
            proxy_id: edge
            route_id: app
            visibility: public
          - engine_id: alpha
            provider: traefik
            proxy_id: edge
            route_id: app
            visibility: lan_only
    "#;
    let (_dir, config_path) = create_test_config(content);

    // WHEN the config loader validates the host-scoped settings
    let config = Config::load(config_path).expect("actual Engine IDs should be accepted");

    // THEN both exposure settings retain their explicit Engine key
    assert_eq!(config.exposure_lan_networks[0].engine_id, "alpha");
    assert_eq!(config.proxy_route_visibility[0].engine_id, "alpha");
    assert_eq!(config.proxy_route_visibility.len(), 2);
}

#[test_log::test]
fn load_with_npm_directory_source_enforces_xor_provider_and_identity_rules() {
    // GIVEN otherwise valid configs with directory source shape variations
    let base = "discovery_interval: 30\ndocker_socket_path: /var/run/docker.sock\ndocker_timeout_seconds: 120\nbind_address: 127.0.0.1:8080\nfrontend_theme: light\n";
    let cases = [
        (
            "  - provider: nginx_proxy_manager\n    proxy_id: npm-main\n    network: frontend\n",
            false,
        ),
        (
            "  - provider: nginx_proxy_manager\n    proxy_id: npm-main\n    network: frontend\n    path: /export.json\n    config_dir: /conf\n",
            false,
        ),
        (
            "  - provider: traefik\n    proxy_id: traefik-main\n    config_dir: /conf\n",
            false,
        ),
        (
            "  - provider: nginx_proxy_manager\n    config_dir: /conf\n",
            false,
        ),
        (
            "  - provider: nginx_proxy_manager\n    proxy_id: npm-main\n    network: frontend\n    config_dir: /conf\n",
            true,
        ),
    ];
    for (sources, valid) in cases {
        let content = format!("{base}proxy_route_sources:\n{sources}");
        let (_dir, config_path) = create_test_config(&content);
        // WHEN configuration validation runs
        let result = Config::load(config_path);
        // THEN only exactly one NPM source form with explicit directory identity validates
        assert_eq!(
            result.is_ok(),
            valid,
            "unexpected config result for {sources}"
        );
    }
}

#[test_log::test]
fn load_with_directory_and_json_sources_sharing_effective_npm_identity_rejects_config() {
    // GIVEN a directory source and a legacy JSON source that uses the same effective identity
    let content = r#"
        discovery_interval: 30
        docker_socket_path: /var/run/docker.sock
        docker_timeout_seconds: 120
        bind_address: 127.0.0.1:8080
        frontend_theme: light
        proxy_route_sources:
          - provider: nginx_proxy_manager
            path: /export.json
          - provider: nginx_proxy_manager
            proxy_id: nginx-proxy-manager
            network: frontend
            config_dir: /conf
    "#;
    let (_dir, config_path) = create_test_config(content);
    // WHEN configuration validation runs
    let result = Config::load(config_path);
    // THEN the source switch cannot create ambiguous NPM route identity
    assert!(matches!(result, Err(ConfigError::ValidationError(_))));
}
