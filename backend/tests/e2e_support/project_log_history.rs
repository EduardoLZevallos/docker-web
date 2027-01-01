use std::collections::HashMap;
use std::time::Duration;

use bollard::{
    Docker,
    container::{Config, CreateContainerOptions},
    models::{HostConfig, HostConfigLogConfig},
    query_parameters::StartContainerOptions,
};
use reqwest::StatusCode;
use serde_json::Value;

use super::{E2eHarness, HarnessOverrides, fixtures};

async fn create_source(
    docker: &Docker,
    name: &str,
    project: &str,
    service: &str,
    command: &str,
    flags: (&str, bool),
) -> String {
    let (log_driver, oneoff) = flags;
    let labels = HashMap::from([
        ("com.docker.compose.project".into(), project.to_owned()),
        ("com.docker.compose.service".into(), service.to_owned()),
        ("com.docker.compose.oneoff".into(), oneoff.to_string()),
    ]);
    docker
        .create_container(
            Some(CreateContainerOptions {
                name: name.to_owned(),
                platform: None,
            }),
            Config {
                image: Some(fixtures::IMAGE.to_owned()),
                cmd: Some(vec!["sh".into(), "-c".into(), command.to_owned()]),
                labels: Some(labels),
                host_config: Some(HostConfig {
                    log_config: Some(HostConfigLogConfig {
                        typ: Some(log_driver.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("create isolated project log source")
        .id
}

#[tokio::test]
async fn project_logs_follow_unsupported_source_and_shutdown_report_outcomes() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a project with one emitting source and one unreadable logging driver.
            fixtures::ensure_image(h).await;
            let project = h.unique_name("follow-mixed");
            let healthy = create_source(
                &h.docker,
                &h.unique_name("follow-healthy"),
                &project,
                "api",
                "while true; do echo healthy-live; sleep 0.2; done",
                ("json-file", false),
            )
            .await;
            let unsupported = create_source(
                &h.docker,
                &h.unique_name("follow-unsupported"),
                &project,
                "worker",
                "sleep 3600",
                ("none", false),
            )
            .await;
            for source in [&healthy, &unsupported] {
                fixtures::start_container(h, source).await;
                fixtures::wait_state(h, source, "running", Duration::from_secs(10)).await;
            }

            // WHEN the project follower starts, the readable source emits lines alongside the failure.
            let mut response = reqwest::Client::new()
                .get(format!(
                    "{}/api/project-logs/stream?engine_id=local&project={project}",
                    h.base_url
                ))
                .send()
                .await
                .expect("open project stream");
            assert_eq!(response.status(), StatusCode::OK);
            let mut pending = Vec::new();
            tokio::time::timeout(Duration::from_secs(8), async {
                let mut saw_line = false;
                let mut saw_unsupported = false;
                while !(saw_line && saw_unsupported) {
                    let chunk = response.chunk().await.unwrap().expect("stream stays open");
                    pending.extend_from_slice(&chunk);
                    while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                        let frame: Value = serde_json::from_slice(&pending[..end]).unwrap();
                        pending.drain(..=end);
                        let source = frame["container_id"].as_str().unwrap_or_default();
                        saw_line |= frame["type"] == "line"
                            && frame["line"] == "healthy-live"
                            && source.ends_with(&healthy);
                        saw_unsupported |= frame["type"] == "source_status"
                            && frame["state"] == "unsupported"
                            && frame["code"] == "logs_unsupported"
                            && source.ends_with(&unsupported);
                    }
                }
            })
            .await
            .expect("both source outcomes must arrive while the project stream is open");

            // THEN shutting down the backend terminates the surviving follower and drains the response.
            h.signal_backend("SIGTERM").await;
            let rest = tokio::time::timeout(Duration::from_secs(8), response.bytes())
                .await
                .expect("project stream closes after SIGTERM")
                .expect("project stream closes cleanly");
            pending.extend_from_slice(&rest);
            assert!(pending.split(|byte| *byte == b'\n').any(|line| {
                serde_json::from_slice::<Value>(line).is_ok_and(|frame| {
                    frame["type"] == "end" && frame["reason"] == "server_shutdown"
                })
            }));
            assert_eq!(h.wait_backend_exit(Duration::from_secs(8)).await, 0);
        })
    })
    .await;
}

#[tokio::test]
async fn project_logs_history_repeated_project_names_use_only_the_requested_engine() {
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            // GIVEN two isolated Engines with the same Compose project and service names
            fixtures::ensure_image(h).await;
            let beta = h
                .second_docker
                .as_ref()
                .expect("second Engine is available");
            fixtures::ensure_image_on_engine(beta).await;
            let alpha_id = create_source(
                &h.docker,
                "same-api",
                "shared-logs",
                "api.v2",
                "echo alpha-only",
                ("json-file", false),
            )
            .await;
            let beta_id = create_source(
                beta,
                "same-api",
                "shared-logs",
                "api.v2",
                "echo beta-only",
                ("json-file", false),
            )
            .await;
            let oneoff = create_source(
                &h.docker,
                "oneoff-api",
                "shared-logs",
                "api.v2",
                "echo one-off-only",
                ("json-file", true),
            )
            .await;
            for id in [&alpha_id, &oneoff] {
                fixtures::start_container(h, id).await;
                fixtures::wait_state(h, id, "exited", Duration::from_secs(10)).await;
            }
            beta.start_container(&beta_id, None::<StartContainerOptions>)
                .await
                .expect("start the same-named Beta source");

            // WHEN the operator requests Alpha's history and invalid alternatives
            let path = "/api/project-logs?engine_id=alpha&project=shared-logs&services=api.v2";
            let (status, history) = h.get(path).await;
            let (missing_service_status, missing_service) = h.get(&format!("{path},missing")).await;
            let (missing_engine_status, missing_engine) = h
                .get("/api/project-logs?engine_id=absent&project=shared-logs")
                .await;

            // THEN only Alpha's normal source contributes, and other scopes never fall back
            assert_eq!(status, StatusCode::OK);
            assert_eq!(history["engine_id"], "alpha");
            assert_eq!(history["sources"].as_array().unwrap().len(), 1);
            assert_eq!(
                history["sources"][0]["container_id"],
                format!("alpha:{alpha_id}")
            );
            assert_eq!(history["entries"].as_array().unwrap().len(), 1);
            assert_eq!(history["entries"][0]["line"], "alpha-only");
            assert_eq!(missing_service_status, StatusCode::NOT_FOUND);
            assert_eq!(missing_service["code"], "project_scope_not_found");
            assert_eq!(missing_engine_status, StatusCode::BAD_REQUEST);
            assert_eq!(missing_engine["code"], "invalid_request");
        })
    })
    .await;
}

#[tokio::test]
async fn project_logs_history_noisy_and_unsupported_sources_preserve_healthy_recent_lines() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN one readable source, one noisy source and a source with logging disabled
            fixtures::ensure_image(h).await;
            let project = "bounded-logs";
            let sources = [
                ("noisy", r#"for i in $(seq 1 10); do head -c 70000 /dev/zero | tr '\000' '\001'; echo; done; echo newest-noisy-marker"#, "json-file"),
                ("healthy", "echo healthy-marker", "json-file"),
                ("unsupported", "echo unsupported-marker", "none"),
                ("empty", "true", "json-file"),
            ];
            for (service, command, driver) in sources {
                let id = create_source(&h.docker, service, project, service, command, (driver, false)).await;
                fixtures::start_container(h, &id).await;
                fixtures::wait_state(h, &id, "exited", Duration::from_secs(10)).await;
            }

            // WHEN the combined history and both single-service histories are requested
            let path = "/api/project-logs?engine_id=local&project=bounded-logs&limit=1000";
            let (status, body) = h.get(path).await;
            let (empty_status, empty) = h.get(&format!("{path}&services=empty")).await;
            let (failed_status, failed) = h.get(&format!("{path}&services=unsupported")).await;

            // THEN recent healthy lines survive, data stays bounded, and empty and failed differ
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["complete"], false);
            assert_eq!(body["truncated"], true);
            assert!(serde_json::to_vec(&body).unwrap().len() <= 2 * 1024 * 1024);
            let lines = body["entries"].as_array().unwrap();
            assert!(lines.iter().any(|line| line["line"] == "healthy-marker"));
            assert!(lines.iter().any(|line| line["line"] == "newest-noisy-marker"));
            for (service, expected) in [("healthy", "ok"), ("noisy", "truncated"), ("unsupported", "unsupported"), ("empty", "ok")] {
                let source = body["sources"].as_array().unwrap().iter().find(|item| item["service"] == service).expect("source outcome");
                assert_eq!(source["state"], expected);
            }
            assert_eq!(empty_status, StatusCode::OK);
            assert_eq!(empty["complete"], true);
            assert_eq!(empty["entries"].as_array().unwrap().len(), 0);
            assert_eq!(failed_status, StatusCode::OK);
            assert_eq!(failed["complete"], false);
            assert_eq!(failed["entries"].as_array().unwrap().len(), 0);
            let (status, follow) = h.get("/api/project-logs/stream?engine_id=local&project=bounded-logs").await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(follow["code"], "no_follow_sources");
        })
    }).await;
}

#[tokio::test]
async fn project_logs_wide_scope_reports_mode_limits_and_rejects_invalid_selection() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN 17 project sources including five running services.
            fixtures::ensure_image(h).await;
            let project = "wide-logs";
            for index in 0..17 {
                let service = format!("service-{index}");
                let id = create_source(
                    &h.docker,
                    &service,
                    project,
                    &service,
                    "sleep 3600",
                    ("json-file", false),
                )
                .await;
                if index < 5 {
                    fixtures::start_container(h, &id).await;
                }
            }

            // WHEN both modes are requested with a wide scope or an invalid selection.
            let (history_status, history) = h
                .get("/api/project-logs?engine_id=local&project=wide-logs")
                .await;
            let follow = "/api/project-logs/stream?engine_id=local&project=wide-logs";
            let (follow_status, live) = h.get(follow).await;

            // THEN each mode reports its count and never silently drops selected sources.
            for (status, body, selected, max) in [
                (history_status, history, 17, 16),
                (follow_status, live, 5, 4),
            ] {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(body["code"], "project_source_limit");
                assert_eq!(body["selected"], selected);
                assert_eq!(body["max"], max);
            }
            let (status, missing) = h.get(&format!("{follow}&services=absent")).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(missing["code"], "project_scope_not_found");
            for query in [
                "/api/project-logs/stream?engine_id=missing&project=wide-logs".to_owned(),
                "/api/project-logs/stream?engine_id=local&project=-invalid".to_owned(),
                format!("{follow}&services=service-0,,service-1"),
                format!("{follow}&services=service-0,service-0"),
                format!("{follow}&services={}", "a".repeat(4096)),
            ] {
                let (status, invalid) = h.get(&query).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
                assert_eq!(invalid["code"], "invalid_request");
            }
        })
    })
    .await;
}

#[tokio::test]
async fn project_logs_history_paused_engine_limits_requests_and_releases_capacity() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a real but quiet project source and an unresponsive private Engine
            fixtures::ensure_image(h).await;
            let id = create_source(
                &h.docker,
                "budget-api",
                "budget-logs",
                "api",
                "sleep 30",
                ("json-file", false),
            )
            .await;
            fixtures::start_container(h, &id).await;
            fixtures::wait_state(h, &id, "running", Duration::from_secs(10)).await;
            h.pause_dind().await;

            // WHEN both modes reach their own request budget while waiting on inventory
            let query = "/api/project-logs?engine_id=local&project=budget-logs";
            let follow = "/api/project-logs/stream?engine_id=local&project=budget-logs";
            let (first, second, excess, live_first, live_second, live_excess) = tokio::join!(
                h.get(query),
                h.get(query),
                async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    h.get(query).await
                },
                h.get(follow),
                h.get(follow),
                async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    h.get(follow).await
                },
            );
            h.unpause_dind().await;

            // THEN inventory failures and the request limit use separate statuses, and history recovers
            for (status, body) in [first, second, live_first, live_second] {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(body["code"], "docker_unavailable");
            }
            for (status, body) in [excess, live_excess] {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(body["code"], "too_many_log_requests");
            }
            let (status, history) = h.get(query).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(history["complete"], true);
        })
    })
    .await;
}
