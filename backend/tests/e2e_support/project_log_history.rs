use std::collections::HashMap;
use std::time::Duration;

use bollard::{
    Docker,
    container::{Config, CreateContainerOptions},
    models::{HostConfig, HostConfigLogConfig},
    query_parameters::StartContainerOptions,
};
use reqwest::StatusCode;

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
        })
    }).await;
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

            // WHEN two history requests wait on inventory and a third arrives
            let query = "/api/project-logs?engine_id=local&project=budget-logs";
            let (first, second, excess) = tokio::join!(h.get(query), h.get(query), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                h.get(query).await
            });
            h.unpause_dind().await;

            // THEN inventory failures and the request limit use separate statuses, and history recovers
            for (status, body) in [first, second] {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(body["code"], "docker_unavailable");
            }
            assert_eq!(excess.0, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(excess.1["code"], "too_many_log_requests");
            let (status, history) = h.get(query).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(history["complete"], true);
        })
    })
    .await;
}
