use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    pin::Pin,
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bollard::{
    ClientVersion, Docker,
    container::{ListContainersOptions, LogsOptions, RemoveContainerOptions, StopContainerOptions},
    models::ContainerStateStatusEnum,
    network::ListNetworksOptions,
    query_parameters::{InspectContainerOptions, StartContainerOptions},
    volume::{CreateVolumeOptions, ListVolumesOptions, RemoveVolumeOptions},
};
use futures_util::{FutureExt, TryStreamExt};
use reqwest::StatusCode;
use serde_json::Value;
use tempfile::TempDir;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{ContainerPort, Mount},
    runners::AsyncRunner,
};
use tokio::{process::Command as TokioCommand, time::Instant};

pub mod application_references;
pub mod browser;
pub mod exposure;
pub mod fixtures;
pub mod lifecycle;
pub mod listeners;
pub mod logs;
pub mod metrics;
pub mod multi_host;
pub mod project_log_history;
pub mod proxy_routes;
pub mod resilience;
pub mod shutdown;
pub mod tls;
pub mod topology;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(60);
const RUN_LABEL: &str = "com.docker-web.e2e.run";
const SUITE_LABEL: &str = "com.docker-web.e2e.suite";
const SUITE_ID_ENV: &str = "DOCKER_WEB_E2E_SUITE_ID";
const SOCKET_OWNER_ENV: &str = "E2E_SOCKET_OWNER";
const SOCKET_PATH: &str = "/e2e/docker.sock";
pub const HOST_LISTENER_SNAPSHOT_PATH: &str = "/app/host-listeners-fixture/listeners.json";
const HOST_LISTENER_SNAPSHOT_DIR: &str = "/app/host-listeners-fixture";
const HOST_LISTENER_SNAPSHOT_FILE: &str = "listeners.json";
pub const PROXY_ROUTE_EXPORT_PATH: &str = "/app/proxy-routes-fixture/routes.json";
pub const PROXY_ROUTE_CONFIG_DIR: &str = "/app/npm-proxy-host-fixture";
const PROXY_ROUTE_EXPORT_DIR: &str = "/app/proxy-routes-fixture";
const PROXY_ROUTE_EXPORT_FILE: &str = "routes.json";
const APPLICATION_REFERENCE_FIXTURE_DIR: &str = "/app/application-reference-fixture";
const INNER_READINESS_TIMEOUT_SECONDS: u64 = 2;
// Streaming image pulls can pause between progress chunks; a short per-connection
// timeout makes the fixture pull flaky even though the daemon is healthy.
const INNER_DOCKER_TIMEOUT_SECONDS: u64 = 120;
// Bollard's default API is newer than the Docker 26 DinD fixture supports.
const INNER_DOCKER_API_VERSION: ClientVersion = ClientVersion {
    major_version: 1,
    minor_version: 44,
};
pub const BACKEND_STARTUP_FAILURE_CATEGORY: &str = "backend failed before HTTP readiness";

/// Test-only fault injection point for proving partial-startup cleanup.
///
/// Normal tests always use [`StartupFault::None`]. These variants exist only so
/// cleanup tests can fail startup deterministically without environment variables
/// or global process state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupFault {
    None,
    /// Fail after the inner DinD daemon is reachable but before the backend image build.
    AfterDindReady,
    /// Fail after the sibling backend container starts but before HTTP readiness succeeds.
    AfterBackendStarted,
    /// Make the real backend image build fail by using a missing Dockerfile.
    ImageBuildFailure,
    /// Start the backend with an invalid config so the binary exits during startup.
    InvalidBackendConfig,
    /// Start the backend with a syntactically valid config and an invalid password hash.
    InvalidPasswordHashConfig,
    /// Start the backend with a valid auth config that names a missing password file.
    MissingPasswordFileConfig,
    /// Start the backend with a missing image so Testcontainers panics during creation.
    MissingBackendImage,
}

impl StartupFault {
    fn injected_error(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::AfterDindReady => Some("injected startup fault after inner DinD readiness"),
            Self::AfterBackendStarted => {
                Some("injected startup fault after backend start before HTTP readiness")
            }
            Self::ImageBuildFailure => None,
            Self::InvalidBackendConfig => None,
            Self::InvalidPasswordHashConfig => None,
            Self::MissingPasswordFileConfig => None,
            Self::MissingBackendImage => None,
        }
    }
}

/// Per-instance YAML config overrides applied before the backend container starts.
///
/// Overrides keep scenario-specific settings (for example a browser-friendly
/// discovery interval) out of the shared fixture used by the rest of the suite.
#[derive(Clone, Debug, Default)]
pub struct HarnessOverrides {
    config: Vec<(String, String)>,
    engine_count: usize,
    missing_second_socket_at_startup: bool,
    password_file: Option<String>,
    compose_sources: Vec<(Option<String>, String, String, Vec<String>)>,
    host_listener_snapshot: Option<String>,
    proxy_route_export: Option<String>,
    proxy_route_config_dir: bool,
    application_reference_fixture: Option<Option<String>>,
}

impl HarnessOverrides {
    pub fn new() -> Self {
        Self {
            engine_count: 1,
            ..Self::default()
        }
    }

    pub fn config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.push((key.into(), value.into()));
        self
    }

    pub fn password_file_from_environment(mut self, contents: impl Into<String>) -> Self {
        self.password_file = Some(contents.into());
        self
    }

    pub fn host_listener_snapshot(mut self, contents: impl Into<String>) -> Self {
        self.host_listener_snapshot = Some(contents.into());
        self
    }

    pub fn application_reference_fixture(mut self, contents: Option<&str>) -> Self {
        self.application_reference_fixture = Some(contents.map(str::to_owned));
        self
    }

    pub fn proxy_route_export(mut self, contents: impl Into<String>) -> Self {
        self.proxy_route_export = Some(contents.into());
        self
    }

    pub fn proxy_route_config_directory(mut self) -> Self {
        self.proxy_route_config_dir = true;
        self
    }

    pub fn compose_source(self, project: &str, contents: &str, active_profiles: &[&str]) -> Self {
        self.add_compose_source(None, project, contents, active_profiles)
    }

    pub fn additional_compose_source(
        self,
        project: &str,
        contents: &str,
        active_profiles: &[&str],
    ) -> Self {
        self.compose_source(project, contents, active_profiles)
    }

    pub fn compose_source_on_engine(
        self,
        host_id: &str,
        project: &str,
        contents: &str,
        active_profiles: &[&str],
    ) -> Self {
        self.add_compose_source(Some(host_id), project, contents, active_profiles)
    }

    fn add_compose_source(
        mut self,
        host_id: Option<&str>,
        project: &str,
        contents: &str,
        active_profiles: &[&str],
    ) -> Self {
        self.compose_sources.push((
            host_id.map(str::to_owned),
            project.to_owned(),
            contents.to_owned(),
            active_profiles
                .iter()
                .map(|profile| (*profile).to_owned())
                .collect(),
        ));
        self
    }

    /// Starts the requested number of isolated Testcontainers Docker engines.
    pub fn with_engine_count(mut self, count: usize) -> Self {
        self.engine_count = count.clamp(1, 3);
        self
    }

    /// Configures the second named engine to use a socket alias created after backend startup.
    pub fn with_missing_second_socket_at_startup(mut self) -> Self {
        self.engine_count = 2;
        self.missing_second_socket_at_startup = true;
        self
    }
}

#[derive(Clone, Debug)]
pub struct CleanupProof {
    pub containers: Vec<String>,
    pub image_tag: String,
    pub volume_name: String,
}

pub struct E2eHarness {
    pub docker: Docker,
    pub second_docker: Option<Docker>,
    pub third_docker: Option<Docker>,
    pub http: reqwest::Client,
    pub base_url: String,
    pub run_id: String,
    dind_volume_name: String,
    socket_dir: TempDir,
    _config_dir: TempDir,
    host_listener_snapshot_dir: Option<TempDir>,
    proxy_export_dir: Option<TempDir>,
    proxy_config_dir: Option<TempDir>,
    application_reference_dir: Option<TempDir>,
    dind: Option<ContainerAsync<GenericImage>>,
    second_dind: Option<ContainerAsync<GenericImage>>,
    third_dind: Option<ContainerAsync<GenericImage>>,
    backend: Option<ContainerAsync<GenericImage>>,
    outer_docker: Docker,
    backend_image_tag: String,
    last_http: std::sync::Mutex<Option<(String, StatusCode, String)>>,
}

impl E2eHarness {
    /// Runs a test body with panic-safe fixture cleanup and container log reporting.
    pub async fn run<F>(body: F)
    where
        F: for<'a> FnOnce(&'a E2eHarness) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
    {
        Self::run_with_overrides(HarnessOverrides::new(), body).await;
    }

    /// Runs a test body with per-instance config overrides.
    pub async fn run_with_overrides<F>(overrides: HarnessOverrides, body: F)
    where
        F: for<'a> FnOnce(&'a E2eHarness) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
    {
        Self::run_with_startup_fault_and_overrides(StartupFault::None, overrides, body)
            .await
            .unwrap_or_else(|error| panic!("E2E harness startup failed: {error}"));
    }

    /// Test-only variant of [`Self::run`] used by cleanup tests to fail startup at a
    /// deterministic partial-startup point. Returns the startup error instead of
    /// panicking; body panics are still re-raised after cleanup.
    pub async fn run_with_startup_fault<F>(fault: StartupFault, body: F) -> Result<(), String>
    where
        F: for<'a> FnOnce(&'a E2eHarness) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
    {
        Self::run_with_startup_fault_and_overrides(fault, HarnessOverrides::new(), body).await
    }

    async fn run_with_startup_fault_and_overrides<F>(
        fault: StartupFault,
        overrides: HarnessOverrides,
        body: F,
    ) -> Result<(), String>
    where
        F: for<'a> FnOnce(&'a E2eHarness) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
    {
        let mut harness = Self::start(fault, &overrides).await?;
        let result = {
            let invocation = catch_unwind(AssertUnwindSafe(|| body(&harness)));
            match invocation {
                Ok(future) => AssertUnwindSafe(future).catch_unwind().await,
                Err(payload) => Err(payload),
            }
        };
        if result.is_err()
            && let Err(payload) = AssertUnwindSafe(harness.print_diagnostics())
                .catch_unwind()
                .await
        {
            eprintln!(
                "E2E diagnostics panicked while reporting a test failure: {}",
                panic_message(payload.as_ref())
            );
        }
        let cleanup = harness.cleanup_inner().await;
        drop(harness);
        if let Err(payload) = result {
            if let Err(error) = cleanup {
                eprintln!("E2E cleanup failed after the test body panicked: {error}");
            }
            resume_unwind(payload);
        }
        if let Err(error) = cleanup {
            panic!("E2E fixture cleanup failed: {error}");
        }
        Ok(())
    }

    async fn start(fault: StartupFault, overrides: &HarnessOverrides) -> Result<Self, String> {
        match AssertUnwindSafe(Self::start_inner(fault, overrides))
            .catch_unwind()
            .await
        {
            Ok(result) => result,
            Err(payload) => Err(format!(
                "E2E startup panicked: {}",
                panic_message(payload.as_ref())
            )),
        }
    }

    async fn start_inner(
        fault: StartupFault,
        overrides: &HarnessOverrides,
    ) -> Result<Self, String> {
        let run_id = unique_run_id();
        let backend_root = backend_root();
        let dind_volume_name = format!("docker-web-e2e-dind-data-{run_id}");
        let backend_image_tag = suite_image_tag();
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| format!("create HTTP client: {error}"))?;
        let socket_dir = create_private_socket_dir()?;
        let (uid, gid) = socket_dir_owner(socket_dir.path())?;
        let container_user = format!("{uid}:{gid}");
        let config_dir =
            tempfile::tempdir().map_err(|e| format!("create config directory: {e}"))?;
        let application_reference_dir =
            if let Some(contents) = &overrides.application_reference_fixture {
                let directory = tempfile::tempdir().map_err(|error| {
                    format!("create application reference fixture directory: {error}")
                })?;
                if let Some(contents) = contents {
                    std::fs::write(directory.path().join("app.json"), contents)
                        .map_err(|error| format!("write application reference fixture: {error}"))?;
                }
                Some(directory)
            } else {
                None
            };
        let config_path = config_dir.path().join("config.yaml");
        std::fs::copy(
            backend_root.join("tests/e2e_assets/config.yaml"),
            &config_path,
        )
        .map_err(|e| format!("copy backend config: {e}"))?;
        let proxy_export_dir = if let Some(contents) = &overrides.proxy_route_export {
            let directory = tempfile::tempdir()
                .map_err(|error| format!("create proxy route fixture directory: {error}"))?;
            std::fs::write(directory.path().join(PROXY_ROUTE_EXPORT_FILE), contents)
                .map_err(|error| format!("write proxy route fixture: {error}"))?;
            Some(directory)
        } else {
            None
        };
        if let Some(contents) = &overrides.password_file {
            std::fs::write(config_dir.path().join("password.txt"), contents)
                .map_err(|error| format!("write password file fixture: {error}"))?;
        }
        let proxy_config_dir = if overrides.proxy_route_config_dir {
            Some(
                tempfile::tempdir()
                    .map_err(|error| format!("create NPM config directory fixture: {error}"))?,
            )
        } else {
            None
        };
        let host_listener_snapshot_dir = if let Some(contents) = &overrides.host_listener_snapshot {
            let dir = tempfile::tempdir()
                .map_err(|error| format!("create host listener fixture directory: {error}"))?;
            std::fs::write(dir.path().join(HOST_LISTENER_SNAPSHOT_FILE), contents)
                .map_err(|error| format!("write private host listener fixture: {error}"))?;
            Some(dir)
        } else {
            None
        };

        let outer_docker = Docker::connect_with_socket_defaults()
            .map_err(|e| format!("connect to outer Docker: {e}"))?;
        outer_docker
            .ping()
            .await
            .map_err(|e| format!("outer Docker unavailable: {e}"))?;
        let fixture_labels = suite_labels();
        let mut volume_labels = HashMap::from([(RUN_LABEL.to_owned(), run_id.clone())]);
        volume_labels.extend(fixture_labels.clone());
        outer_docker
            .create_volume(CreateVolumeOptions {
                name: dind_volume_name.clone(),
                labels: volume_labels,
                ..Default::default()
            })
            .await
            .map_err(|e| format!("create DinD data volume {dind_volume_name}: {e}"))?;
        let mut startup_guard = StartupGuard::new(run_id.clone(), dind_volume_name.clone());

        let dind_script = backend_root.join("tests/e2e_assets/dind_entrypoint.sh");
        let dind_image = GenericImage::new("docker", "26.1.4-dind")
            .with_entrypoint("/bin/sh")
            .with_mount(Mount::bind_mount(
                dind_script.to_string_lossy().into_owned(),
                "/e2e-entrypoint.sh",
            ))
            .with_mount(Mount::volume_mount(
                dind_volume_name.clone(),
                "/var/lib/docker",
            ));
        let dind = dind_image
            .with_container_name(format!("docker-web-e2e-dind-{run_id}"))
            .with_privileged(true)
            .with_labels(fixture_labels.clone())
            .with_env_var(SOCKET_OWNER_ENV, container_user.clone())
            .with_mount(Mount::bind_mount(
                socket_dir.path().to_string_lossy().into_owned(),
                "/e2e",
            ))
            .with_cmd(["/e2e-entrypoint.sh"])
            .start()
            .await
            .map_err(|error| format!("start DinD fixture: {error}"))?;

        let socket_path = socket_dir.path().join("docker.sock");
        let docker = match wait_for_inner_docker(
            &socket_path,
            (uid, gid),
            STARTUP_TIMEOUT,
            &outer_docker,
            dind.id(),
        )
        .await
        {
            Ok(docker) => docker,
            Err(error) => {
                eprintln!("E2E startup failed before backend launch: {error}");
                print_logs(&outer_docker, dind.id(), "DinD startup failure").await;
                if let Err(payload) = AssertUnwindSafe(dind.rm()).catch_unwind().await {
                    eprintln!(
                        "E2E startup cleanup: DinD removal panicked: {}",
                        panic_message(payload.as_ref())
                    );
                }
                return Err(error);
            }
        };

        let start_additional_dind = |role: &'static str, socket_name: &'static str| {
            let dind_script = &dind_script;
            let socket_dir = socket_dir.path();
            let socket_owner = container_user.as_str();
            let fixture_labels = &fixture_labels;
            let owner = (uid, gid);
            let outer_docker = &outer_docker;
            let run_id = run_id.as_str();
            async move {
                let container = GenericImage::new("docker", "26.1.4-dind")
                    .with_entrypoint("/bin/sh")
                    .with_mount(Mount::bind_mount(
                        dind_script.to_string_lossy().into_owned(),
                        "/e2e-entrypoint.sh",
                    ))
                    .with_container_name(format!("docker-web-e2e-dind-{role}-{run_id}"))
                    .with_privileged(true)
                    .with_labels(fixture_labels.clone())
                    .with_env_var(SOCKET_OWNER_ENV, socket_owner)
                    .with_env_var("E2E_SOCKET_NAME", socket_name)
                    .with_mount(Mount::bind_mount(
                        socket_dir.to_string_lossy().into_owned(),
                        "/e2e",
                    ))
                    .with_cmd(["/e2e-entrypoint.sh"])
                    .start()
                    .await
                    .map_err(|error| format!("start {role} DinD fixture: {error}"))?;
                let socket_path = socket_dir.join(socket_name);
                let client = wait_for_inner_docker(
                    &socket_path,
                    owner,
                    STARTUP_TIMEOUT,
                    outer_docker,
                    container.id(),
                )
                .await?;
                Ok::<_, String>((container, client))
            }
        };

        let (second_dind, second_docker) = if overrides.engine_count >= 2 {
            let (container, client) = start_additional_dind("second", "docker-second.sock").await?;
            (Some(container), Some(client))
        } else {
            apply_config_overrides(&config_path, overrides)?;
            (None, None)
        };

        let (third_dind, third_docker) = if overrides.engine_count >= 3 {
            let (container, client) = start_additional_dind("third", "docker-third.sock").await?;
            (Some(container), Some(client))
        } else {
            (None, None)
        };

        if overrides.engine_count >= 2 {
            let mut hosts = vec![
                "- id: alpha\n  name: Alpha\n  endpoint: unix:///e2e/docker.sock".to_owned(),
                format!(
                    "- id: beta\n  name: Beta\n  endpoint: unix:///e2e/{}\n  lan_address: 192.0.2.11\n  lan_subnets: [192.0.2.0/24]",
                    if overrides.missing_second_socket_at_startup {
                        "docker-late.sock"
                    } else {
                        "docker-second.sock"
                    }
                ),
            ];
            if overrides.engine_count >= 3 {
                hosts.push("- id: gamma\n  name: Gamma\n  endpoint: unix:///e2e/docker-third.sock\n  lan_address: 192.0.2.12\n  lan_subnets: [192.0.2.0/24]".to_owned());
            }
            let mut config = overrides.clone();
            config
                .config
                .push(("docker_hosts".into(), hosts.join("\n")));
            apply_config_overrides(&config_path, &config)?;
        }

        if !overrides.compose_sources.is_empty() {
            let mut sources = Vec::new();
            for (index, (host_id, project, contents, active_profiles)) in
                overrides.compose_sources.iter().enumerate()
            {
                let path = format!("/app/config/compose-input-{index}.yaml");
                std::fs::write(
                    config_dir
                        .path()
                        .join(format!("compose-input-{index}.yaml")),
                    contents,
                )
                .map_err(|error| format!("write private Compose fixture: {error}"))?;
                let mut source = serde_json::json!({
                    "project": project,
                    "path": path,
                    "active_profiles": active_profiles,
                });
                if let Some(host_id) = host_id {
                    source["host_id"] = serde_json::Value::String(host_id.clone());
                }
                sources.push(source);
            }
            let compose_sources = serde_yaml::to_string(&sources)
                .map_err(|error| format!("serialize Compose source fixture: {error}"))?;
            apply_config_overrides(
                &config_path,
                &HarnessOverrides::new().config("compose_sources", compose_sources),
            )?;
        }

        let mut harness = Self {
            docker,
            second_docker,
            third_docker,
            http,
            base_url: String::new(),
            run_id,
            dind_volume_name,
            socket_dir,
            _config_dir: config_dir,
            host_listener_snapshot_dir,
            proxy_export_dir,
            proxy_config_dir,
            application_reference_dir,
            dind: Some(dind),
            second_dind,
            third_dind,
            backend: None,
            outer_docker,
            backend_image_tag,
            last_http: std::sync::Mutex::new(None),
        };

        if fault == StartupFault::AfterDindReady {
            return Self::fail_startup(
                harness,
                StartupFault::AfterDindReady
                    .injected_error()
                    .expect("fault has a message")
                    .to_owned(),
            )
            .await;
        }
        if fault == StartupFault::ImageBuildFailure {
            let missing = backend_root.join("tests/e2e_assets/missing-Dockerfile");
            let error = build_backend_image(&backend_root, &harness.backend_image_tag, &missing)
                .await
                .expect_err("missing Dockerfile must fail the image build");
            return Self::fail_startup(harness, error).await;
        }
        if let Err(error) = ensure_suite_image().await {
            return Self::fail_startup(harness, error).await;
        }
        match fault {
            StartupFault::InvalidBackendConfig => {
                std::fs::write(
                    harness._config_dir.path().join("config.yaml"),
                    "discovery_interval: [invalid\n",
                )
                .map_err(|error| format!("write invalid test config: {error}"))?;
            }
            StartupFault::InvalidPasswordHashConfig => {
                apply_config_overrides(
                    &harness._config_dir.path().join("config.yaml"),
                    &HarnessOverrides::new().config(
                        "auth",
                        "password_hash: malformed\nsecure_cookie: false\npublic_origin: http://localhost",
                    ),
                )?;
            }
            StartupFault::MissingPasswordFileConfig => {
                apply_config_overrides(
                    &harness._config_dir.path().join("config.yaml"),
                    &HarnessOverrides::new().config(
                        "auth",
                        "password_file: /app/config/missing-password\nsecure_cookie: false\npublic_origin: http://localhost",
                    ),
                )?;
            }
            _ => {}
        }

        let (repo, tag) = harness
            .backend_image_tag
            .rsplit_once(':')
            .expect("suite image tag contains a colon");
        let (backend_repo, backend_tag) = if fault == StartupFault::MissingBackendImage {
            ("docker-web-e2e", format!("missing-{}", harness.run_id))
        } else {
            (repo, tag.to_owned())
        };
        let backend_image = GenericImage::new(backend_repo, &backend_tag)
            .with_exposed_port(ContainerPort::Tcp(3000))
            .with_user(container_user)
            .with_labels(fixture_labels.clone())
            .with_env_var("DOCKER_SOCKET_PATH", SOCKET_PATH)
            .with_env_var("BIND_ADDRESS", "0.0.0.0:3000")
            .with_env_var("RUST_LOG", "info");
        let backend_image = if overrides.password_file.is_some() {
            backend_image
                .with_env_var("DOCKER_WEB_PASSWORD_FILE", "/app/config/password.txt")
                .with_env_var("DOCKER_WEB_SECURE_COOKIE", "false")
                .with_env_var("DOCKER_WEB_PUBLIC_ORIGIN", "http://localhost")
        } else {
            backend_image
        };
        let mut backend = backend_image
            .with_mount(Mount::bind_mount(
                harness.socket_dir.path().to_string_lossy().into_owned(),
                "/e2e",
            ))
            .with_mount(Mount::bind_mount(
                harness._config_dir.path().to_string_lossy().into_owned(),
                "/app/config",
            ))
            .with_container_name(format!("docker-web-e2e-backend-{}", harness.run_id));
        if let Some(dir) = &harness.host_listener_snapshot_dir {
            backend = backend.with_mount(
                Mount::bind_mount(
                    dir.path().to_string_lossy().into_owned(),
                    HOST_LISTENER_SNAPSHOT_DIR,
                )
                .with_access_mode(testcontainers::core::AccessMode::ReadOnly),
            );
        }
        if let Some(directory) = &harness.proxy_export_dir {
            backend = backend.with_mount(
                Mount::bind_mount(
                    directory.path().to_string_lossy().into_owned(),
                    PROXY_ROUTE_EXPORT_DIR,
                )
                .with_access_mode(testcontainers::core::AccessMode::ReadOnly),
            );
        }
        if let Some(directory) = &harness.proxy_config_dir {
            backend = backend.with_mount(
                Mount::bind_mount(
                    directory.path().to_string_lossy().into_owned(),
                    PROXY_ROUTE_CONFIG_DIR,
                )
                .with_access_mode(testcontainers::core::AccessMode::ReadOnly),
            );
        }
        if let Some(directory) = &harness.application_reference_dir {
            backend = backend.with_mount(
                Mount::bind_mount(
                    directory.path().to_string_lossy().into_owned(),
                    APPLICATION_REFERENCE_FIXTURE_DIR,
                )
                .with_access_mode(testcontainers::core::AccessMode::ReadOnly),
            );
        }
        if let Some(coverage_dir) = std::env::var_os("DOCKER_WEB_E2E_COVERAGE_DIR") {
            let coverage_dir = std::path::PathBuf::from(coverage_dir);
            backend = backend.with_env_var(
                "LLVM_PROFILE_FILE",
                format!("/coverage/{}-%p-%m.profraw", harness.run_id),
            );
            backend = backend.with_mount(Mount::bind_mount(
                coverage_dir.to_string_lossy().into_owned(),
                "/coverage",
            ));
        }
        let backend = match backend.start().await {
            Ok(backend) => backend,
            Err(error) => {
                return Self::fail_startup(harness, format!("start backend fixture: {error}"))
                    .await;
            }
        };

        let port = match AssertUnwindSafe(backend.get_host_port_ipv4(3000))
            .catch_unwind()
            .await
        {
            Ok(Ok(port)) => port,
            Ok(Err(error)) => {
                harness.backend = Some(backend);
                return Self::fail_startup(
                    harness,
                    format!(
                        "{BACKEND_STARTUP_FAILURE_CATEGORY}: backend port lookup failed: {error}"
                    ),
                )
                .await;
            }
            Err(payload) => {
                harness.backend = Some(backend);
                return Self::fail_startup(
                    harness,
                    format!(
                        "{BACKEND_STARTUP_FAILURE_CATEGORY}: backend did not expose port 3000 during startup: {}",
                        panic_message(payload.as_ref())
                    ),
                )
                .await;
            }
        };
        let host = match backend.get_host().await {
            Ok(host) => host,
            Err(error) => {
                harness.backend = Some(backend);
                return Self::fail_startup(
                    harness,
                    format!(
                        "{BACKEND_STARTUP_FAILURE_CATEGORY}: backend host lookup failed: {error}"
                    ),
                )
                .await;
            }
        };
        harness.base_url = format!("http://{host}:{port}");
        harness.backend = Some(backend);

        if fault == StartupFault::AfterBackendStarted {
            return Self::fail_startup(
                harness,
                StartupFault::AfterBackendStarted
                    .injected_error()
                    .expect("fault has a message")
                    .to_owned(),
            )
            .await;
        }
        if let Err(error) = harness.wait_for_http_health(CONVERGENCE_TIMEOUT).await {
            return Self::fail_startup(harness, error).await;
        }
        startup_guard.disarm();
        Ok(harness)
    }

    /// Reuses the normal diagnostics and cleanup paths when startup fails.
    async fn fail_startup(mut harness: Self, error: String) -> Result<Self, String> {
        if let Err(payload) = AssertUnwindSafe(harness.print_diagnostics())
            .catch_unwind()
            .await
        {
            eprintln!(
                "E2E diagnostics panicked during startup failure: {}",
                panic_message(payload.as_ref())
            );
        }
        let cleanup = harness.cleanup_inner().await;
        drop(harness);
        Err(match cleanup {
            Ok(()) => error,
            Err(cleanup_error) => format!("{error}; startup cleanup failed: {cleanup_error}"),
        })
    }

    /// Performs a real HTTP GET and decodes the JSON body on every status code.
    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        let (status, _, body) = self.get_with_headers(path).await;
        (status, body)
    }

    /// Performs a real HTTP GET and returns response headers with the decoded JSON body.
    pub async fn get_with_headers(
        &self,
        path: &str,
    ) -> (StatusCode, reqwest::header::HeaderMap, Value) {
        let response = self
            .http
            .get(format!("{}{}", self.base_url, path))
            .send()
            .await
            .expect("backend HTTP GET failed");
        let status = response.status();
        let headers = response.headers().clone();
        let text = response
            .text()
            .await
            .expect("backend response body read failed");
        *self.last_http.lock().expect("last HTTP response lock") =
            Some((path.to_owned(), status, text.clone()));
        let body = serde_json::from_str(&text).unwrap_or_else(|error| {
            panic!("backend response was not JSON for {path} ({status}): {error}; body={text}")
        });
        (status, headers, body)
    }

    /// Labels to apply to all inner fixture networks and containers.
    pub fn labels(&self) -> HashMap<String, String> {
        HashMap::from([(RUN_LABEL.to_owned(), self.run_id.clone())])
    }

    pub fn unique_name(&self, stem: &str) -> String {
        format!("e2e-{}-{stem}", self.run_id)
    }

    pub(super) fn host_listener_snapshot_path(&self) -> Option<PathBuf> {
        self.host_listener_snapshot_dir
            .as_ref()
            .map(|dir| dir.path().join(HOST_LISTENER_SNAPSHOT_FILE))
    }

    pub fn inner_socket_path(&self) -> PathBuf {
        self.socket_dir.path().join("docker.sock")
    }

    pub fn proxy_export_path(&self) -> Option<PathBuf> {
        self.proxy_export_dir
            .as_ref()
            .map(|directory| directory.path().join(PROXY_ROUTE_EXPORT_FILE))
    }

    pub fn proxy_config_dir(&self) -> Option<PathBuf> {
        self.proxy_config_dir
            .as_ref()
            .map(|directory| directory.path().to_path_buf())
    }

    pub fn application_reference_fixture_path(&self) -> Option<PathBuf> {
        self.application_reference_dir
            .as_ref()
            .map(|directory| directory.path().join("app.json"))
    }

    pub fn write_application_reference_fixture(
        &self,
        contents: &str,
    ) -> Result<(), std::io::Error> {
        let path = self.application_reference_fixture_path().ok_or_else(|| {
            std::io::Error::other("application reference fixture directory is not configured")
        })?;
        std::fs::write(path, contents)
    }

    /// Path to the second private DinD socket when the harness has a second engine.
    pub fn second_inner_socket_path(&self) -> Option<PathBuf> {
        self.second_docker
            .as_ref()
            .map(|_| self.socket_dir.path().join("docker-second.sock"))
    }

    /// Creates the delayed alias for the second isolated Docker Engine socket.
    pub fn make_second_socket_available(&self) {
        use std::os::unix::fs::symlink;

        symlink(
            "docker-second.sock",
            self.socket_dir.path().join("docker-late.sock"),
        )
        .expect("create delayed alias for isolated second Docker socket");
    }

    /// Exact outer Docker container ID owned by this harness's private DinD fixture.
    pub fn dind_container_id(&self) -> &str {
        self.dind.as_ref().expect("DinD fixture exists").id()
    }

    /// Exact outer Docker container ID of this harness's sibling backend fixture.
    pub fn backend_container_id(&self) -> &str {
        self.backend.as_ref().expect("backend fixture exists").id()
    }

    /// Outer Docker endpoint when the caller configured one explicitly.
    pub fn outer_docker_host(&self) -> Option<String> {
        std::env::var("DOCKER_HOST")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    pub async fn pause_dind(&self) {
        let dind = self.dind.as_ref().expect("DinD fixture exists");
        self.outer_docker
            .pause_container(dind.id())
            .await
            .expect("pause the isolated DinD container");
        let state = self
            .outer_docker
            .inspect_container(dind.id(), None::<InspectContainerOptions>)
            .await
            .expect("inspect paused DinD container")
            .state
            .unwrap_or_default();
        assert_eq!(state.paused, Some(true), "DinD must be paused");
    }

    pub async fn unpause_dind(&self) {
        let dind = self.dind.as_ref().expect("DinD fixture exists");
        self.outer_docker
            .unpause_container(dind.id())
            .await
            .expect("unpause the isolated DinD container");
        let state = self
            .outer_docker
            .inspect_container(dind.id(), None::<InspectContainerOptions>)
            .await
            .expect("inspect unpaused DinD container")
            .state
            .unwrap_or_default();
        assert_ne!(state.paused, Some(true), "DinD must be unpaused");
    }

    /// Sends a Unix shutdown signal to this harness's backend container only.
    pub async fn signal_backend(&self, signal: &str) {
        let backend = self.backend.as_ref().expect("backend fixture exists");
        self.outer_docker
            .kill_container(
                backend.id(),
                Some(bollard::container::KillContainerOptions { signal }),
            )
            .await
            .unwrap_or_else(|error| panic!("send {signal} to isolated backend: {error}"));
    }

    /// Waits for this harness's backend container to exit and returns its code.
    pub async fn wait_backend_exit(&self, timeout: Duration) -> i64 {
        tokio::time::timeout(timeout, async {
            loop {
                let backend = self.backend.as_ref().expect("backend fixture exists");
                let inspect = self
                    .outer_docker
                    .inspect_container(backend.id(), None::<InspectContainerOptions>)
                    .await
                    .expect("inspect isolated backend state");
                let state = inspect.state.unwrap_or_default();
                if state.running == Some(false) {
                    return state.exit_code.unwrap_or(-1);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("isolated backend must exit within the shutdown timeout")
    }

    pub async fn stop_dind(&self) {
        let dind = self.dind.as_ref().expect("DinD fixture exists");
        if let Err(error) = self
            .outer_docker
            .stop_container(dind.id(), Some(StopContainerOptions { t: 30 }))
            .await
        {
            self.print_dind_failure("stop failed", dind.id()).await;
            panic!("stop the same DinD container for the outage: {error}");
        }
        match self
            .outer_docker
            .inspect_container(dind.id(), None::<InspectContainerOptions>)
            .await
        {
            Ok(info) => {
                let state = info.state.unwrap_or_default();
                assert!(
                    state.running != Some(true)
                        && state.status != Some(ContainerStateStatusEnum::RUNNING),
                    "DinD container must be stopped for the outage: status={:?} running={:?}",
                    state.status,
                    state.running
                );
            }
            Err(error) => {
                self.print_dind_failure("inspect after stop failed", dind.id())
                    .await;
                panic!("inspect stopped DinD container: {error}");
            }
        }
    }

    pub async fn start_dind(&self) {
        let dind = self.dind.as_ref().expect("DinD fixture exists");
        if let Err(error) = self
            .outer_docker
            .start_container(dind.id(), None::<StartContainerOptions>)
            .await
        {
            self.print_dind_failure("start request failed", dind.id())
                .await;
            panic!("start the same DinD container after the outage: {error}");
        }
        let deadline = Instant::now() + RECOVERY_TIMEOUT;
        loop {
            let inspection = tokio::time::timeout_at(
                deadline,
                self.outer_docker
                    .inspect_container(dind.id(), None::<InspectContainerOptions>),
            )
            .await;
            match inspection {
                Ok(Ok(info)) => {
                    let state = info.state.unwrap_or_default();
                    if matches!(
                        state.status,
                        Some(ContainerStateStatusEnum::EXITED | ContainerStateStatusEnum::DEAD)
                    ) {
                        self.print_dind_failure("exited after restart", dind.id())
                            .await;
                        panic!(
                            "DinD container exited after restart: status={:?} exit_code={:?} error={:?}",
                            state.status, state.exit_code, state.error
                        );
                    }
                    if state.running == Some(true) {
                        match tokio::time::timeout_at(deadline, self.docker.ping()).await {
                            Ok(Ok(_)) => return,
                            Ok(Err(_)) => {}
                            Err(_) => {
                                self.print_dind_failure("did not recover inner Docker", dind.id())
                                    .await;
                                panic!(
                                    "inner Docker daemon did not answer within {RECOVERY_TIMEOUT:?} after DinD restart"
                                );
                            }
                        }
                    }
                }
                Ok(Err(error)) => {
                    self.print_dind_failure("inspect after restart failed", dind.id())
                        .await;
                    panic!("inspect restarted DinD container: {error}");
                }
                Err(_) => {
                    self.print_dind_failure("recovery deadline exceeded", dind.id())
                        .await;
                    panic!("DinD recovery exceeded {RECOVERY_TIMEOUT:?} after restart");
                }
            }
            if Instant::now() >= deadline {
                self.print_dind_failure("did not recover inner Docker", dind.id())
                    .await;
                panic!(
                    "inner Docker daemon did not recover within {RECOVERY_TIMEOUT:?} after DinD restart"
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn print_dind_failure(&self, context: &str, id: &str) {
        eprintln!("E2E DinD {context} (container {id}):");
        match self
            .outer_docker
            .inspect_container(id, None::<InspectContainerOptions>)
            .await
        {
            Ok(info) => {
                let state = info.state.unwrap_or_default();
                eprintln!(
                    "  state: status={:?} running={:?} restarting={:?} exit_code={:?} error={:?} oom_killed={:?} started_at={:?} finished_at={:?}",
                    state.status,
                    state.running,
                    state.restarting,
                    state.exit_code,
                    state.error,
                    state.oom_killed,
                    state.started_at,
                    state.finished_at
                );
            }
            Err(error) => eprintln!("  inspect failed: {error}"),
        }
        print_logs(&self.outer_docker, id, "DinD").await;
    }

    /// Outer Docker identity used to prove daemon recovery did not restart the backend.
    pub async fn backend_identity(&self) -> (String, String) {
        let backend = self.backend.as_ref().expect("backend fixture exists");
        let inspect = self
            .outer_docker
            .inspect_container(backend.id(), None::<InspectContainerOptions>)
            .await
            .expect("inspect backend fixture identity");
        let started = inspect
            .state
            .and_then(|state| state.started_at)
            .expect("backend container has a start time");
        (backend.id().to_owned(), started)
    }

    pub fn cleanup_proof(&self) -> CleanupProof {
        CleanupProof {
            containers: self
                .backend
                .iter()
                .chain(self.dind.iter())
                .chain(self.second_dind.iter())
                .chain(self.third_dind.iter())
                .map(|container| container.id().to_owned())
                .collect(),
            image_tag: self.backend_image_tag.clone(),
            volume_name: self.dind_volume_name.clone(),
        }
    }

    pub async fn pause_second_dind(&self) {
        let dind = self
            .second_dind
            .as_ref()
            .expect("second DinD fixture exists");
        self.outer_docker
            .pause_container(dind.id())
            .await
            .expect("pause second DinD");
    }

    pub async fn unpause_second_dind(&self) {
        let dind = self
            .second_dind
            .as_ref()
            .expect("second DinD fixture exists");
        self.outer_docker
            .unpause_container(dind.id())
            .await
            .expect("unpause second DinD");
        let deadline = Instant::now() + RECOVERY_TIMEOUT;
        loop {
            if let Some(docker) = &self.second_docker
                && docker.ping().await.is_ok()
            {
                return;
            }
            if Instant::now() >= deadline {
                self.print_dind_failure("second DinD did not recover after unpause", dind.id())
                    .await;
                panic!("second Docker engine did not recover within {RECOVERY_TIMEOUT:?}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn wait_for_http_health(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(backend) = &self.backend
                && let Ok(info) = self
                    .outer_docker
                    .inspect_container(backend.id(), None::<InspectContainerOptions>)
                    .await
            {
                let state = info.state.unwrap_or_default();
                if matches!(
                    state.status,
                    Some(ContainerStateStatusEnum::EXITED | ContainerStateStatusEnum::DEAD)
                ) {
                    return Err(format!(
                        "{BACKEND_STARTUP_FAILURE_CATEGORY}: backend exited during startup: status={:?} exit_code={:?} error={:?}",
                        state.status, state.exit_code, state.error
                    ));
                }
            }
            if let Ok(response) = self
                .http
                .get(format!("{}/api/health", self.base_url))
                .send()
                .await
                && response.status().is_success()
                && let Ok(body) = response.json::<Value>().await
                && body["status"] == "healthy"
                && (body["docker"] == true || body.get("docker").is_none())
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{BACKEND_STARTUP_FAILURE_CATEGORY}: backend did not become HTTP-ready within {timeout:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn cleanup_inner(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(dind) = &self.dind
            && let Ok(info) = self
                .outer_docker
                .inspect_container(dind.id(), None::<InspectContainerOptions>)
                .await
            && info.state.and_then(|state| state.paused) == Some(true)
            && let Err(error) = self.outer_docker.unpause_container(dind.id()).await
        {
            errors.push(format!("unpause DinD before cleanup: {error}"));
        }
        if self.docker.ping().await.is_err() {
            eprintln!(
                "E2E cleanup: inner Docker is unavailable; removing the containing DinD fixture also removes its private engine state"
            );
        } else {
            let filters = HashMap::from([(
                String::from("label"),
                vec![format!("{RUN_LABEL}={}", self.run_id)],
            )]);
            match self
                .docker
                .list_containers(Some(ListContainersOptions {
                    all: true,
                    filters: filters.clone(),
                    ..Default::default()
                }))
                .await
            {
                Ok(containers) => {
                    for container in containers {
                        if let Some(id) = container.id
                            && let Err(error) = self
                                .docker
                                .remove_container(
                                    &id,
                                    Some(RemoveContainerOptions {
                                        force: true,
                                        ..Default::default()
                                    }),
                                )
                                .await
                        {
                            errors.push(format!("remove fixture container {id}: {error}"));
                        }
                    }
                }
                Err(error) => errors.push(format!("list fixture containers: {error}")),
            }
            match self
                .docker
                .list_networks(Some(ListNetworksOptions { filters }))
                .await
            {
                Ok(networks) => {
                    for network in networks {
                        if let Some(id) = network.id
                            && let Err(error) = self.docker.remove_network(&id).await
                        {
                            errors.push(format!("remove fixture network {id}: {error}"));
                        }
                    }
                }
                Err(error) => errors.push(format!("list fixture networks: {error}")),
            }
            match self
                .docker
                .list_containers(Some(ListContainersOptions {
                    all: true,
                    filters: HashMap::from([(
                        String::from("label"),
                        vec![format!("{RUN_LABEL}={}", self.run_id)],
                    )]),
                    ..Default::default()
                }))
                .await
            {
                Ok(remaining) if !remaining.is_empty() => errors.push(format!(
                    "{} labeled inner fixture container(s) remain",
                    remaining.len()
                )),
                Err(error) => {
                    errors.push(format!("verify inner fixture container cleanup: {error}"))
                }
                _ => {}
            }
            match self
                .docker
                .list_networks(Some(ListNetworksOptions {
                    filters: HashMap::from([(
                        String::from("label"),
                        vec![format!("{RUN_LABEL}={}", self.run_id)],
                    )]),
                }))
                .await
            {
                Ok(remaining) if !remaining.is_empty() => errors.push(format!(
                    "{} labeled inner fixture network(s) remain",
                    remaining.len()
                )),
                Err(error) => errors.push(format!("verify inner fixture network cleanup: {error}")),
                _ => {}
            }
        }
        let backend_id = self
            .backend
            .as_ref()
            .map(|container| container.id().to_owned());
        let dind_id = self
            .dind
            .as_ref()
            .map(|container| container.id().to_owned());
        let second_dind_id = self
            .second_dind
            .as_ref()
            .map(|container| container.id().to_owned());
        let third_dind_id = self
            .third_dind
            .as_ref()
            .map(|container| container.id().to_owned());
        if std::env::var_os("DOCKER_WEB_E2E_COVERAGE_DIR").is_some()
            && let Some(backend) = &self.backend
            && let Ok(info) = self
                .outer_docker
                .inspect_container(backend.id(), None::<InspectContainerOptions>)
                .await
            && info.state.and_then(|state| state.running) == Some(true)
            && let Err(error) = self
                .outer_docker
                .stop_container(backend.id(), Some(StopContainerOptions { t: 30 }))
                .await
        {
            errors.push(format!("gracefully stop instrumented backend: {error}"));
        }
        if let Some(backend) = self.backend.take()
            && let Err(payload) = AssertUnwindSafe(backend.rm()).catch_unwind().await
        {
            errors.push(format!(
                "remove backend fixture container: panicked: {}",
                panic_message(payload.as_ref())
            ));
        }
        if let Some(dind) = self.dind.take()
            && let Err(payload) = AssertUnwindSafe(dind.rm()).catch_unwind().await
        {
            errors.push(format!(
                "remove DinD fixture container: panicked: {}",
                panic_message(payload.as_ref())
            ));
        }
        if let Some(dind) = self.second_dind.take()
            && let Err(payload) = AssertUnwindSafe(dind.rm()).catch_unwind().await
        {
            errors.push(format!(
                "remove second DinD fixture container: panicked: {}",
                panic_message(payload.as_ref())
            ));
        }
        if let Some(dind) = self.third_dind.take()
            && let Err(payload) = AssertUnwindSafe(dind.rm()).catch_unwind().await
        {
            errors.push(format!(
                "remove third DinD fixture container: panicked: {}",
                panic_message(payload.as_ref())
            ));
        }
        for (label, id) in [
            ("backend", backend_id),
            ("DinD", dind_id),
            ("second DinD", second_dind_id),
            ("third DinD", third_dind_id),
        ] {
            if let Some(id) = id
                && self
                    .outer_docker
                    .inspect_container(&id, None::<InspectContainerOptions>)
                    .await
                    .is_ok()
            {
                errors.push(format!("{label} container {id} remains after rm"));
            }
        }
        if let Err(error) = self
            .outer_docker
            .remove_volume(
                &self.dind_volume_name,
                Some(RemoveVolumeOptions { force: true }),
            )
            .await
            && !is_not_found(&error)
        {
            errors.push(format!(
                "remove DinD data volume {}: {error}",
                self.dind_volume_name
            ));
        }
        match self
            .outer_docker
            .list_volumes(Some(ListVolumesOptions::<String> {
                filters: HashMap::from([(
                    String::from("label"),
                    vec![format!("{RUN_LABEL}={}", self.run_id)],
                )]),
            }))
            .await
        {
            Ok(volumes) => {
                let remaining = volumes.volumes.unwrap_or_default();
                if !remaining.is_empty() {
                    errors.push(format!(
                        "{} labeled DinD data volume(s) remain",
                        remaining.len()
                    ));
                }
            }
            Err(error) => errors.push(format!("verify DinD data volume cleanup: {error}")),
        }
        if let Err(error) = std::fs::remove_file(self.inner_socket_path())
            && error.kind() != std::io::ErrorKind::NotFound
        {
            errors.push(format!("remove shared socket: {error}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn print_diagnostics(&self) {
        eprintln!("E2E fixture {} diagnostics:", self.run_id);
        eprintln!("  API: {}", self.base_url);
        eprintln!("  inner socket: {}", self.inner_socket_path().display());
        if let Some((path, status, body)) = self
            .last_http
            .lock()
            .expect("last HTTP response lock")
            .as_ref()
        {
            eprintln!("  last HTTP response: GET {path} -> {status}: {body}");
        }
        if let Ok(version) = self.outer_docker.version().await {
            eprintln!(
                "  outer Docker: version={:?} api={:?}",
                version.version, version.api_version
            );
        }
        if let Ok(version) = self.docker.version().await {
            eprintln!(
                "  inner Docker: version={:?} api={:?}",
                version.version, version.api_version
            );
        }
        if let Ok(image) = self
            .outer_docker
            .inspect_image(&self.backend_image_tag)
            .await
        {
            eprintln!(
                "  backend image: id={:?} digests={:?}",
                image.id, image.repo_digests
            );
        }
        for (label, container) in [
            ("DinD", self.dind.as_ref()),
            ("backend", self.backend.as_ref()),
        ] {
            if let Some(container) = container {
                match self
                    .outer_docker
                    .inspect_container(container.id(), None::<InspectContainerOptions>)
                    .await
                {
                    Ok(info) => eprintln!(
                        "  {label} state: id={} status={:?} started_at={:?} image={:?}",
                        container.id(),
                        info.state.as_ref().and_then(|s| s.status),
                        info.state.as_ref().and_then(|s| s.started_at.clone()),
                        info.image
                    ),
                    Err(error) => eprintln!("  {label} inspect failed: {error}"),
                }
            }
        }
        if let Some(dind) = &self.dind {
            print_logs(&self.outer_docker, dind.id(), "DinD").await;
        }
        if let Some(backend) = &self.backend {
            print_logs(&self.outer_docker, backend.id(), "backend").await;
        }
        let filter = HashMap::from([(
            String::from("label"),
            vec![format!("{RUN_LABEL}={}", self.run_id)],
        )]);
        if let Ok(containers) = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: filter,
                ..Default::default()
            }))
            .await
        {
            for container in containers {
                if let Some(id) = container.id {
                    match self
                        .docker
                        .inspect_container(&id, None::<InspectContainerOptions>)
                        .await
                    {
                        Ok(info) => eprintln!(
                            "  inner fixture inspect: id={id} name={:?} status={:?} image={:?}",
                            info.name,
                            info.state.as_ref().and_then(|state| state.status),
                            info.config.as_ref().and_then(|config| config.image.clone())
                        ),
                        Err(error) => eprintln!("  inner fixture inspect failed for {id}: {error}"),
                    }
                    print_logs(&self.docker, &id, "inner fixture").await;
                }
            }
        }
    }
}

/// Removes partly-created suite resources if startup panics before an
/// `E2eHarness` exists to run the normal cleanup path.
struct StartupGuard {
    run_id: String,
    volume_name: String,
    armed: bool,
}

impl StartupGuard {
    fn new(run_id: String, volume_name: String) -> Self {
        Self {
            run_id,
            volume_name,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for name in [
            format!("docker-web-e2e-backend-{}", self.run_id),
            format!("docker-web-e2e-dind-{}", self.run_id),
        ] {
            let _ = Command::new("docker")
                .args(["unpause", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = Command::new("docker")
            .args(["volume", "rm", "-f", &self.volume_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

static SUITE_IMAGE_TAG: OnceLock<String> = OnceLock::new();
const SUITE_IMAGE_ENV: &str = "DOCKER_WEB_E2E_SUITE_IMAGE";

fn suite_image_tag() -> String {
    std::env::var(SUITE_IMAGE_ENV)
        .unwrap_or_else(|_| format!("docker-web-e2e:suite-{}", std::process::id()))
}

async fn ensure_suite_image() -> Result<String, String> {
    if let Some(tag) = SUITE_IMAGE_TAG.get() {
        return Ok(tag.clone());
    }
    if std::env::var_os(SUITE_IMAGE_ENV).is_none() {
        return Err(format!(
            "backend E2E requires a runner-managed image; run backend/tests/run_backend_e2e.sh (or set {SUITE_IMAGE_ENV} to a prebuilt image and remove it after the tests)"
        ));
    }
    let tag = suite_image_tag();
    let output = Command::new("docker")
        .args(["image", "inspect", &tag])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("verify runner-provided backend image {tag}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "runner-provided backend image {tag} is missing: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let _ = SUITE_IMAGE_TAG.set(tag.clone());
    Ok(tag)
}

fn create_private_socket_dir() -> Result<TempDir, String> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("docker-web-e2e-socket.");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir()
        .map_err(|error| format!("create socket directory: {error}"))
}

#[cfg(unix)]
fn socket_dir_owner(socket_dir: &Path) -> Result<(u32, u32), String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(socket_dir)
        .map_err(|error| format!("inspect socket directory owner: {error}"))?;
    Ok((metadata.uid(), metadata.gid()))
}

#[cfg(not(unix))]
fn socket_dir_owner(_socket_dir: &Path) -> Result<(u32, u32), String> {
    Ok((0, 0))
}

fn suite_labels() -> HashMap<String, String> {
    std::env::var(SUITE_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|suite_id| HashMap::from([(SUITE_LABEL.to_owned(), suite_id)]))
        .unwrap_or_default()
}

#[cfg(unix)]
fn assert_private_socket(socket_path: &Path, (uid, gid): (u32, u32)) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    let directory = socket_path.parent().ok_or_else(|| {
        format!(
            "E2E Docker socket path has no parent directory: {}",
            socket_path.display()
        )
    })?;
    for (path, kind, expected_mode) in [
        (directory, "directory", 0o700),
        (socket_path, "socket", 0o600),
    ] {
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("inspect E2E Docker {kind} {}: {error}", path.display()))?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode != expected_mode {
            return Err(format!(
                "E2E Docker {kind} {} must have mode {expected_mode:04o}; found {mode:04o}",
                path.display(),
            ));
        }
        if (metadata.uid(), metadata.gid()) != (uid, gid) {
            return Err(format!(
                "E2E Docker {kind} {} must be owned by {uid}:{gid}; found {}:{}",
                path.display(),
                metadata.uid(),
                metadata.gid()
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_private_socket(_socket_path: &Path, _expected_owner: (u32, u32)) -> Result<(), String> {
    Ok(())
}

async fn wait_for_inner_docker(
    socket_path: &Path,
    expected_owner: (u32, u32),
    timeout: Duration,
    outer_docker: &Docker,
    container_id: &str,
) -> Result<Docker, String> {
    let deadline = Instant::now() + timeout;
    let socket = socket_path.to_string_lossy();
    loop {
        let permissions = assert_private_socket(socket_path, expected_owner);
        if permissions.is_ok()
            && let Ok(probe) = Docker::connect_with_socket(
                socket.as_ref(),
                INNER_READINESS_TIMEOUT_SECONDS,
                &INNER_DOCKER_API_VERSION,
            )
            && probe.ping().await.is_ok()
        {
            return Docker::connect_with_socket(
                socket.as_ref(),
                INNER_DOCKER_TIMEOUT_SECONDS,
                &INNER_DOCKER_API_VERSION,
            )
            .map_err(|error| format!("connect to ready inner Docker with long timeout: {error}"));
        }
        match outer_docker
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(info) => {
                let state = info.state.unwrap_or_default();
                if matches!(
                    state.status,
                    Some(ContainerStateStatusEnum::EXITED | ContainerStateStatusEnum::DEAD)
                ) {
                    return Err(format!(
                        "DinD container exited during startup: status={:?} exit_code={:?} error={:?}",
                        state.status, state.exit_code, state.error
                    ));
                }
            }
            Err(error) => return Err(format!("inspect DinD container during startup: {error}")),
        }
        if Instant::now() >= deadline {
            let detail = permissions
                .err()
                .map(|error| format!("; last socket validation error: {error}"))
                .unwrap_or_default();
            return Err(format!(
                "inner Docker socket did not become ready within {timeout:?}{detail}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn build_backend_image(
    backend_root: &Path,
    tag: &str,
    dockerfile: &Path,
) -> Result<(), String> {
    let context = tempfile::tempdir().map_err(|e| format!("create backend build context: {e}"))?;
    let backend_dir = context.path().join("backend");
    std::fs::create_dir(&backend_dir)
        .map_err(|e| format!("create context backend directory: {e}"))?;
    std::fs::copy(
        backend_root.join("Cargo.toml"),
        backend_dir.join("Cargo.toml"),
    )
    .map_err(|e| format!("copy backend manifest into build context: {e}"))?;
    std::fs::copy(
        backend_root.join("Cargo.lock"),
        backend_dir.join("Cargo.lock"),
    )
    .map_err(|e| format!("copy backend lockfile into build context: {e}"))?;
    copy_tree(&backend_root.join("src"), &backend_dir.join("src"))?;
    let output = tokio::time::timeout(Duration::from_secs(300), async {
        TokioCommand::new("docker")
            .kill_on_drop(true)
            .args(["build", "--file"])
            .arg(dockerfile)
            .args(["--tag", tag])
            .arg(context.path())
            .output()
            .await
    })
    .await
    .map_err(|_| "backend test image build exceeded 300 seconds".to_owned())?
    .map_err(|e| format!("run outer Docker CLI build: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "backend test image build failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

fn is_not_found(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::create_dir_all(destination)
        .map_err(|e| format!("create build context source directory: {e}"))?;
    for entry in
        std::fs::read_dir(source).map_err(|e| format!("read backend source directory: {e}"))?
    {
        let entry = entry.map_err(|e| format!("read backend source entry: {e}"))?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_tree(&source_path, &destination_path)?;
        } else {
            std::fs::copy(&source_path, &destination_path)
                .map_err(|e| format!("copy backend source file: {e}"))?;
        }
    }
    Ok(())
}

async fn print_logs(docker: &Docker, id: &str, label: &str) {
    let options = LogsOptions::<String> {
        stdout: true,
        stderr: true,
        follow: false,
        ..Default::default()
    };
    match docker.logs(id, Some(options)).try_collect::<Vec<_>>().await {
        Ok(logs) => {
            eprintln!("--- {label} ({id}) logs ---");
            for log in logs {
                eprintln!("{log}");
            }
        }
        Err(error) => eprintln!("--- unable to read {label} logs ({id}): {error} ---"),
    }
}

fn apply_config_overrides(path: &Path, overrides: &HarnessOverrides) -> Result<(), String> {
    if overrides.config.is_empty() {
        return Ok(());
    }
    let contents = std::fs::read_to_string(path)
        .map_err(|error| format!("read backend config overrides: {error}"))?;
    let mut value: serde_yaml::Value = serde_yaml::from_str(&contents)
        .map_err(|error| format!("parse backend config overrides: {error}"))?;
    let mapping = value
        .as_mapping_mut()
        .ok_or_else(|| "backend config fixture must be a YAML mapping".to_owned())?;
    for (key, raw_value) in &overrides.config {
        let parsed: serde_yaml::Value = serde_yaml::from_str(raw_value)
            .map_err(|error| format!("parse backend config override {key}: {error}"))?;
        mapping.insert(serde_yaml::Value::String(key.clone()), parsed);
    }
    let rendered = serde_yaml::to_string(&value)
        .map_err(|error| format!("render backend config overrides: {error}"))?;
    std::fs::write(path, rendered)
        .map_err(|error| format!("write backend config overrides: {error}"))?;
    Ok(())
}

fn backend_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn unique_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos:x}", std::process::id())
}
