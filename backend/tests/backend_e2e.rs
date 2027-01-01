// Keep existing fixture option structs while Bollard still accepts them.
#![allow(deprecated)]

mod e2e_support;

use std::{collections::HashMap, fs, path::PathBuf, time::Duration};

use argon2::{Argon2, password_hash::PasswordHasher};
use bollard::models::{HostConfig, PortBinding};
use e2e_support::{E2eHarness, HarnessOverrides, fixtures};
use serde_json::Value;

const DEMO_NETWORKS: [(&str, usize); 3] = [("frontend", 2), ("backend", 3), ("data", 4)];
const DEMO_CONTAINER_COMMAND: [&str; 3] = ["sh", "-c", "sleep 3600"];
const DEMO_HOLD_SECONDS_DEFAULT: u64 = 900;

async fn wait_container_health(h: &E2eHarness, id: &str, wanted: &str, timeout: Duration) {
    let end = tokio::time::Instant::now() + timeout;
    loop {
        let inspect = fixtures::inspect(h, id).await;
        let health = inspect
            .state
            .as_ref()
            .and_then(|state| state.health.as_ref())
            .and_then(|health| health.status.as_ref())
            .map(|status| format!("{status:?}").to_ascii_lowercase());
        if health.as_deref() == Some(wanted) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "healthcheck did not reach {wanted}; got {health:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test]
async fn backend_requires_password_sign_in_and_revokes_session_on_sign_out() {
    // GIVEN a backend configured with an Argon2 password hash in an isolated Docker fixture
    let hash = Argon2::default()
        .hash_password(b"correct-horse")
        .unwrap()
        .to_string();
    let auth_yaml = format!(
        "password_hash: {hash}\nsession_ttl_seconds: 60\nsecure_cookie: false\npublic_origin: http://localhost"
    );
    let overrides = HarnessOverrides::new().config("auth", &auth_yaml);
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // WHEN unauthenticated inventory and public session status are requested
            let (status, body) = h.get("/api/topology").await;
            // THEN inventory access is denied and the sign-in boundary remains public
            assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body["error"], "authentication required");
            let (alerts_status, _) = h.get("/api/alerts").await;
            assert_eq!(alerts_status, reqwest::StatusCode::UNAUTHORIZED);
            let (stream_status, _) = h.get("/api/topology/events").await;
            assert_eq!(stream_status, reqwest::StatusCode::UNAUTHORIZED);
            let (status, body) = h.get("/api/auth/status").await;
            assert_eq!(status, reqwest::StatusCode::OK, "{body}");
            assert_eq!(body["enabled"], true);
            assert_eq!(body["authenticated"], false);

            // GIVEN an isolated container that keeps emitting log lines
            fixtures::ensure_image(h).await;
            let log_container = fixtures::create_container(
                h,
                &h.unique_name("auth-logs"),
                &[
                    "sh",
                    "-c",
                    "while true; do echo auth-log-tick; sleep 0.2; done",
                ],
                HostConfig::default(),
                None,
                None,
                "auth-logs",
            )
            .await;
            fixtures::start_container(h, &log_container.id).await;
            let quiet_project = h.unique_name("quiet-auth-project");
            let quiet_source = fixtures::create_compose_history_container(
                h,
                &h.unique_name("quiet-auth-logs"),
                &["sh", "-c", "sleep 3600"],
                &quiet_project,
                "api",
                "auth-logs",
            )
            .await;
            fixtures::start_container(h, &quiet_source.id).await;

            // WHEN an HTTPS origin is sent against the configured HTTP origin
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "https://localhost")
                .json(&serde_json::json!({"password":"correct-horse"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

            // WHEN an incorrect password is submitted from the configured origin
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .json(&serde_json::json!({"password":"wrong-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .json(&serde_json::json!({"password":"wrong-password"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
            tokio::time::sleep(Duration::from_secs(2)).await;

            // WHEN the valid password is submitted from the configured origin
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .json(&serde_json::json!({"password":"correct-horse"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
            let cookie = response
                .headers()
                .get(reqwest::header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned();

            // THEN inventory becomes accessible, and sign-out revokes that session
            let response = h
                .http
                .get(format!("{}/api/topology", h.base_url))
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);

            // WHEN the authenticated browser opens the event stream and signs out
            let stream_response = h
                .http
                .get(format!("{}/api/topology/events", h.base_url))
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(stream_response.status(), reqwest::StatusCode::OK);
            let mut event_body = stream_response.bytes_stream();
            use futures_util::StreamExt;
            let initial = tokio::time::timeout(Duration::from_secs(3), event_body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&initial).contains("reconcile"));
            let mut log_body = h
                .http
                .get(format!(
                    "{}/api/containers/{}/logs/stream",
                    h.base_url, log_container.id
                ))
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes_stream();
            let initial_log = tokio::time::timeout(Duration::from_secs(5), log_body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&initial_log).contains("auth-log-tick"));
            let project_response = h
                .http
                .get(format!(
                    "{}/api/project-logs/stream?engine_id=local&project={quiet_project}",
                    h.base_url
                ))
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(project_response.status(), reqwest::StatusCode::OK);
            let mut project_body = project_response.bytes_stream();
            let initial_project = tokio::time::timeout(Duration::from_secs(3), project_body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&initial_project).contains("\"type\":\"start\""));
            let response = h
                .http
                .post(format!("{}/api/auth/logout", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
            // THEN revocation terminates the already-open stream promptly
            tokio::time::timeout(Duration::from_secs(4), async {
                while let Some(frame) = project_body.next().await {
                    assert!(
                        frame.is_ok(),
                        "revoked project stream returned an error frame"
                    );
                }
            })
            .await
            .expect("a quiet project stream must close after revocation");
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(frame) = log_body.next().await {
                    assert!(frame.is_ok(), "revoked log stream returned an error frame");
                }
            })
            .await
            .expect("revoked log stream must close even while Docker is emitting lines");
            let ended = tokio::time::timeout(Duration::from_secs(3), event_body.next())
                .await
                .unwrap();
            let mut ended = ended;
            while let Some(frame) = ended {
                assert!(frame.is_ok(), "revoked stream returned an error frame");
                ended = tokio::time::timeout(Duration::from_secs(3), event_body.next())
                    .await
                    .expect("revoked stream must close rather than emit heartbeats forever");
            }
            let response = h
                .http
                .get(format!("{}/api/topology", h.base_url))
                .header(reqwest::header::COOKIE, &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

            // WHEN a fresh session is left idle beyond its configured lifetime
            tokio::time::sleep(Duration::from_secs(2)).await;
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .json(&serde_json::json!({"password":"correct-horse"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
            let expiring_cookie = response
                .headers()
                .get(reqwest::header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned();
            let expiry_stream = h
                .http
                .get(format!("{}/api/topology/events", h.base_url))
                .header(reqwest::header::COOKIE, &expiring_cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(expiry_stream.status(), reqwest::StatusCode::OK);
            let mut expiry_body = expiry_stream.bytes_stream();
            let initial = tokio::time::timeout(Duration::from_secs(3), expiry_body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&initial).contains("reconcile"));
            tokio::time::sleep(Duration::from_secs(61)).await;

            // THEN the expired session cannot retrieve inventory and its open stream terminates
            let mut expiry_end = tokio::time::timeout(Duration::from_secs(3), expiry_body.next())
                .await
                .unwrap();
            while matches!(expiry_end, Some(Ok(_))) {
                expiry_end = tokio::time::timeout(Duration::from_secs(3), expiry_body.next())
                    .await
                    .expect("expired stream must close rather than emit heartbeats forever");
            }
            let response = h
                .http
                .get(format!("{}/api/topology", h.base_url))
                .header(reqwest::header::COOKIE, &expiring_cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        })
    })
    .await;
}

#[tokio::test]
async fn backend_authenticates_password_file_secret_in_isolated_fixture() {
    // GIVEN a backend configured through deployment environment variables and a mounted password file
    let overrides = HarnessOverrides::new().password_file_from_environment("file-secret");
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // WHEN the password from the mounted file is submitted at the configured origin
            let response = h
                .http
                .post(format!("{}/api/auth/login", h.base_url))
                .header(reqwest::header::HOST, "localhost")
                .header(reqwest::header::ORIGIN, "http://localhost")
                .json(&serde_json::json!({"password":"file-secret"}))
                .send()
                .await
                .unwrap();

            // THEN the backend accepts it and provides an authenticated inventory session
            assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
            let cookie = response
                .headers()
                .get(reqwest::header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let response = h
                .http
                .get(format!("{}/api/topology", h.base_url))
                .header(reqwest::header::COOKIE, cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
        })
    })
    .await;
}

#[tokio::test]
async fn alerts_health_incident_read_by_two_clients_is_deduplicated_and_resolved() {
    // GIVEN an isolated private DinD daemon and a healthy initial server baseline
    E2eHarness::run(|h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let healthcheck = bollard::models::HealthConfig {
                test: Some(vec!["CMD-SHELL".into(), "test -f /tmp/healthy".into()]),
                interval: Some(1_000_000_000),
                timeout: Some(1_000_000_000),
                retries: Some(2),
                ..Default::default()
            };
            let incident = fixtures::create_container(
                h,
                &h.unique_name("alerts-unhealthy"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                Some(healthcheck),
                "alerts",
            )
            .await;
            fixtures::start_container(h, &incident.id).await;
            wait_container_health(h, &incident.id, "unhealthy", Duration::from_secs(20)).await;
            let without_healthcheck = fixtures::create_container(
                h,
                &h.unique_name("alerts-no-healthcheck"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                None,
                "alerts",
            )
            .await;
            fixtures::start_container(h, &without_healthcheck.id).await;

            // WHEN two independent browser clients open the read-only view after the incident
            let read_alerts = || async {
                let response = h
                    .http
                    .get(format!("{}/api/alerts", h.base_url))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                response.json::<Value>().await.unwrap()
            };
            let (left, right) = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let left = read_alerts().await;
                    if left["alerts"].as_array().is_some_and(|alerts| {
                        alerts.iter().any(|alert| {
                            alert["resource_id"] == incident.id && alert["status"] == "active"
                        })
                    }) {
                        break (left, read_alerts().await);
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            })
            .await
            .expect("background reconciler should observe unhealthy container");

            // THEN both clients share one stable alert ID and safe resource metadata
            let alert = left["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|alert| alert["resource_id"] == incident.id)
                .unwrap();
            assert!(
                !left["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|alert| alert["resource_id"] == without_healthcheck.id
                        && alert["condition"] == "container_unhealthy")
            );
            let other = right["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|alert| alert["resource_id"] == incident.id)
                .unwrap();
            assert_eq!(alert["id"], other["id"]);
            assert_eq!(alert["condition"], "container_unhealthy");
            assert_eq!(alert["baseline"], false);
            assert!(alert["first_seen"].as_str().is_some());
            assert_eq!(
                left["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["resource_id"] == incident.id)
                    .count(),
                1
            );

            // WHEN the private fixture becomes healthy and the authoritative reconciler samples it
            let exec = h
                .docker
                .create_exec(
                    &incident.id,
                    bollard::exec::CreateExecOptions {
                        cmd: Some(vec!["sh", "-c", "touch /tmp/healthy"]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            h.docker.start_exec(&exec.id, None).await.unwrap();
            wait_container_health(h, &incident.id, "healthy", Duration::from_secs(20)).await;
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let value = read_alerts().await;
                    if value["alerts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|alert| alert["id"] == other["id"] && alert["status"] == "resolved")
                    {
                        break value;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            })
            .await
            .expect("authoritative healthy observation should resolve incident");
            let final_view = read_alerts().await;
            assert_eq!(
                final_view["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["resource_id"] == incident.id)
                    .count(),
                1
            );
            assert!(final_view["alerts"].as_array().unwrap().iter().any(
                |item| item["resource_id"] == incident.id
                    && item["resolution"] == "recovered"
                    && item["resolved_at"].as_str().is_some()
            ));
        })
    })
    .await;
}

#[tokio::test]
async fn alerts_private_engine_outage_is_resolved_after_ping_recovers() {
    // GIVEN an isolated DinD-backed service with a successful inventory baseline
    E2eHarness::run(|h| {
        Box::pin(async move {
            let read_alerts = || async {
                let response = h
                    .http
                    .get(format!("{}/api/alerts", h.base_url))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                response.json::<Value>().await.unwrap()
            };
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if snapshot["observed_at"].as_str().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("initial inventory baseline");

            // WHEN only the private test daemon is stopped
            h.stop_dind().await;
            let outage = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if snapshot["alerts"].as_array().is_some_and(|alerts| {
                        alerts.iter().any(|alert| {
                            alert["condition"] == "engine_unavailable"
                                && alert["status"] == "active"
                        })
                    }) {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("background reconciler should report engine outage");
            assert_eq!(outage["stale"], true);
            let active: Vec<_> = outage["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|alert| {
                    alert["condition"] == "engine_unavailable" && alert["status"] == "active"
                })
                .collect();
            assert_eq!(active.len(), 1);
            assert_eq!(active[0]["resource_kind"], "engine");
            let alert_id = active[0]["id"].clone();
            assert_eq!(active[0]["stale"], false);

            // WHEN the private daemon returns and a complete inventory succeeds
            h.start_dind().await;
            let recovered = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if snapshot["alerts"].as_array().is_some_and(|alerts| {
                        alerts
                            .iter()
                            .any(|alert| alert["id"] == alert_id && alert["status"] == "resolved")
                    }) {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("successful inventory should resolve the engine alert");

            // THEN the same host incident is resolved exactly once after recovery
            assert_eq!(
                recovered["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|alert| alert["condition"] == "engine_unavailable")
                    .count(),
                1
            );
            assert!(
                recovered["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|alert| alert["id"] == alert_id
                        && alert["resolution"] == "recovered"
                        && alert["resolved_at"].as_str().is_some())
            );
        })
    })
    .await;
}

#[tokio::test]
async fn alerts_default_engine_offline_keeps_its_container_alert_stale_when_another_engine_is_reachable()
 {
    // GIVEN an unhealthy container alert on default engine alpha and a reachable beta engine
    E2eHarness::run_with_overrides(HarnessOverrides::new().with_engine_count(2), |h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let healthcheck = bollard::models::HealthConfig {
                test: Some(vec!["CMD-SHELL".into(), "exit 1".into()]),
                interval: Some(1_000_000_000),
                timeout: Some(1_000_000_000),
                retries: Some(2),
                ..Default::default()
            };
            let container = fixtures::create_container(
                h,
                &h.unique_name("alerts-alpha-unhealthy"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                Some(healthcheck),
                "alerts",
            )
            .await;
            fixtures::start_container(h, &container.id).await;
            wait_container_health(h, &container.id, "unhealthy", Duration::from_secs(20)).await;

            let read_alerts = || async {
                let response = h
                    .http
                    .get(format!("{}/api/alerts", h.base_url))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                response.json::<Value>().await.unwrap()
            };
            let scoped_id = format!("alpha:{}", container.id);
            let alert_id = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if let Some(alert) = snapshot["alerts"].as_array().and_then(|alerts| {
                        alerts.iter().find(|alert| {
                            alert["resource_id"] == scoped_id && alert["status"] == "active"
                        })
                    }) {
                        break alert["id"].clone();
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("default-engine reconciler should observe unhealthy container");

            // WHEN alpha goes offline while beta remains reachable
            h.stop_dind().await;
            assert!(h.second_docker.as_ref().unwrap().ping().await.is_ok());
            let outage = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    let alerts = snapshot["alerts"].as_array().unwrap();
                    if alerts.iter().any(|alert| {
                        alert["id"] == alert_id
                            && alert["status"] == "active"
                            && alert["stale"] == true
                    }) && alerts.iter().any(|alert| {
                        alert["engine_id"] == "alpha"
                            && alert["condition"] == "engine_unavailable"
                            && alert["status"] == "active"
                    }) {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("alpha outage should preserve its alert as stale and report alpha unavailable");

            // THEN the alert is not resolved from beta's unrelated inventory
            assert_eq!(outage["engine_id"], "alpha");
            assert!(outage["alerts"].as_array().unwrap().iter().any(|alert| {
                alert["id"] == alert_id
                    && alert["status"] == "active"
                    && alert["resolution"].is_null()
                    && alert["stale"] == true
            }));
            let sequence: Vec<u64> = outage["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|alert| {
                    alert["id"]
                        .as_str()
                        .and_then(|id| id.strip_prefix("alert-"))
                        .and_then(|id| id.parse().ok())
                        .unwrap()
                })
                .collect();
            assert!(sequence.windows(2).all(|pair| pair[0] > pair[1]));
            h.start_dind().await;
        })
    })
    .await;
}

#[tokio::test]
async fn alerts_unhealthy_container_is_resolved_when_authoritative_inventory_omits_it() {
    // GIVEN an isolated engine reporting one unhealthy container
    E2eHarness::run(|h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let healthcheck = bollard::models::HealthConfig {
                test: Some(vec!["CMD-SHELL".into(), "exit 1".into()]),
                interval: Some(1_000_000_000),
                timeout: Some(1_000_000_000),
                retries: Some(2),
                ..Default::default()
            };
            let container = fixtures::create_container(
                h,
                &h.unique_name("alerts-removed"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                Some(healthcheck),
                "alerts",
            )
            .await;
            fixtures::start_container(h, &container.id).await;
            wait_container_health(h, &container.id, "unhealthy", Duration::from_secs(20)).await;
            let read_alerts = || async {
                h.http
                    .get(format!("{}/api/alerts", h.base_url))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            };
            let active = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if snapshot["alerts"].as_array().is_some_and(|alerts| {
                        alerts.iter().any(|alert| {
                            alert["resource_id"] == container.id && alert["status"] == "active"
                        })
                    }) {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("unhealthy observation should create an alert");
            let alert_id = active["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|alert| alert["resource_id"] == container.id)
                .unwrap()["id"]
                .clone();

            // WHEN the container is removed and a successful authoritative inventory follows
            h.docker
                .remove_container(
                    &container.id,
                    Some(bollard::container::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
            let resolved = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let snapshot = read_alerts().await;
                    if snapshot["alerts"].as_array().is_some_and(|alerts| {
                        alerts
                            .iter()
                            .any(|alert| alert["id"] == alert_id && alert["status"] == "resolved")
                    }) {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .expect("authoritative inventory should resolve a removed resource");

            // THEN the original alert has one documented resource_removed resolution
            assert!(
                resolved["alerts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|alert| alert["id"] == alert_id
                        && alert["resolution"] == "resource_removed")
            );
        })
    })
    .await;
}

#[tokio::test]
async fn backend_serves_http_against_an_isolated_docker_engine() {
    let overrides = HarnessOverrides::new()
        .config("frontend_theme", "dark")
        .config("demo_mode", "true")
        .config("discovery_interval", "17");
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN non-default application settings supplied to the isolated backend
            // WHEN its public runtime configuration endpoint is requested
            let (status, config) = h.get("/api/config").await;
            // THEN the HTTP contract exposes the configured values
            assert_eq!(status, reqwest::StatusCode::OK, "config response: {config}");
            assert_eq!(config["demo_mode"], true);
            assert_eq!(config["theme"], "dark");
            assert_eq!(config["discovery_interval"], 17);

            let (status, body) = h.get("/api/health").await;
            assert_eq!(status, reqwest::StatusCode::OK, "health response: {body}");
            assert_eq!(body["service"], "docker-web-api");
            assert_eq!(body["docker"], true);

            let (status, topology) = h.get("/api/topology").await;
            assert_eq!(
                status,
                reqwest::StatusCode::OK,
                "topology response: {topology}"
            );
            assert!(topology["containers"].is_array());
            assert!(topology["networks"].is_array());
            assert!(topology["edges"].is_array());
            let hosts = topology["hosts"].as_array().expect("hosts array");
            let expected_hosts: &[&str] = &["local"];
            assert_eq!(hosts.len(), expected_hosts.len());
            for id in expected_hosts {
                assert!(
                    hosts
                        .iter()
                        .any(|host| host["id"] == *id && host["online"] == true)
                );
            }

            let response_json: Value = topology;
            assert!(response_json["timestamp"].as_str().is_some());
        })
    })
    .await;
}

/// Builds the real UI with the E2E bridge, serves it with Vite preview, and runs
/// the Playwright suite against the actual backend and private DinD daemon.
///
/// Run it through the frontend runner:
/// `frontend/docker-web-ui/tests/run_frontend_e2e.sh`.
#[tokio::test]
#[ignore = "browser E2E: builds the UI and runs Playwright against the private DinD fixture"]
async fn playwright_frontend_e2e() {
    e2e_support::browser::run_playwright_frontend_e2e().await;
}

/// Runs the real host-filter browser regression against two isolated Docker daemons.
///
/// Run it through the frontend E2E runner or select it directly with:
/// `backend/tests/run_backend_e2e.sh playwright_multi_host_host_filter_e2e --ignored --exact --nocapture`.
#[tokio::test]
#[ignore = "browser E2E: real host filtering against two private DinD fixtures"]
async fn playwright_multi_host_host_filter_e2e() {
    e2e_support::browser::run_playwright_multi_host_host_filter_e2e().await;
}

#[tokio::test]
async fn topology_reads_compose_project_labels_and_retains_unlabelled_containers() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN two Compose-labelled containers and a regular container on one private network
            fixtures::ensure_image(h).await;
            let network = fixtures::create_network(
                h,
                &h.unique_name("compose-shared"),
                "bridge",
                false,
                "compose",
            )
            .await;
            let one = fixtures::create_compose_container(
                h,
                &h.unique_name("compose-one-web"),
                &network.name,
                "project-one",
                "web",
                "compose",
            )
            .await;
            let two = fixtures::create_compose_container(
                h,
                &h.unique_name("compose-two-api"),
                &network.name,
                "project-two",
                "api",
                "compose",
            )
            .await;
            let plain = fixtures::create_and_start_network_container(
                h,
                &h.unique_name("compose-plain"),
                &network.name,
                &DEMO_CONTAINER_COMMAND,
                "compose",
            )
            .await;
            let blank_labels = fixtures::create_compose_container(
                h,
                &h.unique_name("compose-blank-labels"),
                &network.name,
                "",
                " ",
                "compose",
            )
            .await;
            fixtures::start_container(h, &one.id).await;
            fixtures::start_container(h, &two.id).await;
            fixtures::start_container(h, &blank_labels.id).await;

            // WHEN the combined topology endpoint is requested
            let (status, body) = h.get("/api/topology").await;

            // THEN label metadata is returned without excluding containers that have no Compose labels
            assert_eq!(status, reqwest::StatusCode::OK, "topology: {body}");
            for (id, project, service) in [
                (&one.id, "project-one", "web"),
                (&two.id, "project-two", "api"),
            ] {
                let container = body["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["id"] == *id)
                    .unwrap();
                assert_eq!(container["compose_project"], project);
                assert_eq!(container["compose_service"], service);
            }
            for id in [plain.id.as_str(), blank_labels.id.as_str()] {
                let container = body["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["id"] == id)
                    .unwrap();
                assert!(container["compose_project"].is_null());
                assert!(container["compose_service"].is_null());
            }
            for id in [&one.id, &two.id] {
                assert!(
                    body["edges"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|edge| edge["source"] == *id && edge["target"] == network.id)
                );
            }
        })
    })
    .await;
}

#[tokio::test]
async fn topology_declared_network_reference_resolves_named_running_target() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN two running containers on one isolated user-defined bridge
            fixtures::ensure_image(h).await;
            let network = fixtures::create_network(h, &h.unique_name("reference-network"), "bridge", false, "application-reference").await;
            let target_name = h.unique_name("reference-db");
            let target = fixtures::create_labeled_network_container(h, &target_name, &network.name, "fixture.target", "yes", "application-reference").await;
            let source = fixtures::create_labeled_network_container(
                h, &h.unique_name("reference-web"), &network.name,
                "docker-web.reference.database",
                &format!("{{\"host\":\"db\",\"port\":5432,\"network\":\"{}\",\"target_container\":\"{}\"}}", network.name, target_name),
                "application-reference",
            ).await;
            fixtures::start_container(h, &target.id).await;
            fixtures::start_container(h, &source.id).await;

            // WHEN the isolated backend returns topology
            let (status, topology) = h.get("/api/topology").await;

            // THEN the configured dependency is a separate, directed application reference
            assert_eq!(status, reqwest::StatusCode::OK);
            let reference = topology["application_references"].as_array().unwrap().iter().find(|item| item["source_container_id"].as_str().is_some_and(|id| id.ends_with(&source.id)) && item["reference_id"] == "database").expect("declared reference");
            assert_eq!(reference["resolution"], "resolved");
            assert_eq!(reference["match_kind"], "declared_container");
            assert!(reference["target_container_id"].as_str().is_some_and(|id| id.ends_with(&target.id)));
            assert!(topology["compose_dependencies"].as_array().is_some_and(|items| items.is_empty()));
        })
    }).await;
}

#[tokio::test]
async fn topology_events_private_container_create_emits_sanitized_invalidation() {
    // GIVEN the real backend and Docker event watcher connected to this test's private DinD engine
    E2eHarness::run(|h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let response = h
                .http
                .get(format!("{}/api/topology/events", h.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let mut body = response.bytes_stream();
            use futures_util::StreamExt;
            let first = tokio::time::timeout(Duration::from_secs(3), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&first).contains("reconcile"));

            // WHEN a fixture container is created in the isolated daemon
            let created = fixtures::create_container(
                h,
                &h.unique_name("event-create"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                None,
                "events",
            )
            .await;
            let mut frame = String::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !frame.contains("container") {
                    if let Some(chunk) = body.next().await {
                        frame.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                    }
                }
            })
            .await
            .expect(
                "Docker create invalidation should arrive before the 30 second polling fallback",
            );

            // THEN only the sanitized resource invalidation is forwarded, with no raw Actor payload
            assert!(frame.contains(&created.id));
            assert!(frame.contains("\"engine_id\":\"local\""));
            assert!(!frame.contains("Attributes"));

            let healthcheck = bollard::models::HealthConfig {
                test: Some(vec!["CMD".into(), "true".into()]),
                interval: Some(1_000_000_000),
                timeout: Some(1_000_000_000),
                retries: Some(3),
                ..Default::default()
            };
            let healthy = fixtures::create_container(
                h,
                &h.unique_name("event-health"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                Some(healthcheck),
                "events-health",
            )
            .await;
            fixtures::start_container(h, &healthy.id).await;
            let mut health_frame = String::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !health_frame.contains("\"kind\":\"health_status\"")
                    || !health_frame.contains(&healthy.id)
                {
                    if let Some(chunk) = body.next().await {
                        health_frame.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                    }
                }
            })
            .await
            .expect("health status changes should emit sanitized invalidations");
            assert!(health_frame.contains(&healthy.id));
            assert!(health_frame.contains("\"engine_id\":\"local\""));
            assert!(health_frame.contains("\"kind\":\"health_status\""));
            assert!(!health_frame.contains("Attributes"));
            h.docker
                .remove_container(
                    &created.id,
                    None::<bollard::query_parameters::RemoveContainerOptions>,
                )
                .await
                .unwrap();
            h.docker
                .remove_container(
                    &healthy.id,
                    Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap();
        })
    })
    .await;
}

#[tokio::test]
async fn topology_events_private_dind_reconnect_reconciles_and_resumes_invalidations() {
    // GIVEN an authenticated event subscription to the private DinD-backed service
    E2eHarness::run(|h| {
        Box::pin(async move {
            fixtures::ensure_image(h).await;
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(45))
                .build()
                .unwrap();
            let response = client
                .get(format!("{}/api/topology/events", h.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let mut body = response.bytes_stream();
            use futures_util::StreamExt;
            let first = tokio::time::timeout(Duration::from_secs(3), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(String::from_utf8_lossy(&first).contains("reconcile"));

            // GIVEN a delivered Docker event that proves the watcher is attached before outage.
            let marker = fixtures::create_container(
                h,
                &h.unique_name("events-established"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                None,
                "events-established",
            )
            .await;
            let mut marker_frame = String::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !marker_frame.contains(&marker.id) {
                    if let Some(chunk) = body.next().await {
                        marker_frame.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                    }
                }
            })
            .await
            .expect("a live Docker event proves the watcher is established");
            h.docker
                .remove_container(
                    &marker.id,
                    None::<bollard::query_parameters::RemoveContainerOptions>,
                )
                .await
                .unwrap();

            // WHEN the isolated event source is interrupted and its DinD daemon reconnects
            h.stop_dind().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            h.start_dind().await;
            let mut reconciled = false;
            tokio::time::timeout(Duration::from_secs(20), async {
                while !reconciled {
                    if let Some(chunk) = body.next().await {
                        reconciled =
                            String::from_utf8_lossy(&chunk.unwrap()).contains("\"reconcile\":true");
                    }
                }
            })
            .await
            .expect("a successful event handshake after outage must reconcile topology");

            // THEN the recovered watcher continues to forward new events without manual refresh
            let created = fixtures::create_container(
                h,
                &h.unique_name("event-recovered"),
                &DEMO_CONTAINER_COMMAND,
                bollard::models::HostConfig::default(),
                None,
                None,
                "events-recovery",
            )
            .await;
            let mut frame = String::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !frame.contains(&created.id) {
                    if let Some(chunk) = body.next().await {
                        frame.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                    }
                }
            })
            .await
            .expect("the event stream should resume after reconnect");
            h.docker
                .remove_container(
                    &created.id,
                    None::<bollard::query_parameters::RemoveContainerOptions>,
                )
                .await
                .unwrap();
        })
    })
    .await;
}

#[tokio::test]
async fn compose_services_reconcile_missing_profile_and_existing_instances() {
    let compose = "services:\n  pending: {image: alpine}\n  diagnostics: {image: alpine, profiles: [debug]}\n  optional: {image: alpine, profiles: [never-enabled]}\n  running:\n    image: alpine\n    depends_on:\n      pending: {condition: service_healthy}\n      diagnostics: {condition: service_started}\n      external-optional: {required: false}\n  stopped: {image: alpine}\n  replica: {image: alpine}\n  oneoff: {image: alpine}\n";
    let overrides = HarnessOverrides::new()
        .compose_source("planned-project", compose, &["debug"])
        .additional_compose_source(
            "second-project",
            "services:\n  pending: {image: alpine}\n  running: {image: alpine, depends_on: [pending, pending]}\n",
            &[],
        );
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN an explicit Compose source and an isolated DinD inventory with running,
            // stopped, and replica service containers
            fixtures::ensure_image(h).await;
            let network = fixtures::create_network(
                h,
                &h.unique_name("planned-compose"),
                "bridge",
                false,
                "compose-planned",
            )
            .await;
            let running = fixtures::create_compose_container(
                h,
                &h.unique_name("planned-running"),
                &network.name,
                "planned-project",
                "running",
                "compose-planned",
            )
            .await;
            let stopped = fixtures::create_compose_container(
                h,
                &h.unique_name("planned-stopped"),
                &network.name,
                "planned-project",
                "stopped",
                "compose-planned",
            )
            .await;
            let replica_a = fixtures::create_compose_container(
                h,
                &h.unique_name("planned-replica-a"),
                &network.name,
                "planned-project",
                "replica",
                "compose-planned",
            )
            .await;
            let replica_b = fixtures::create_compose_container(
                h,
                &h.unique_name("planned-replica-b"),
                &network.name,
                "planned-project",
                "replica",
                "compose-planned",
            )
            .await;
            let oneoff = fixtures::create_compose_oneoff_container(
                h,
                &h.unique_name("planned-oneoff"),
                &network.name,
                "planned-project",
                "oneoff",
                "compose-planned",
            )
            .await;
            fixtures::start_container(h, &running.id).await;
            fixtures::start_container(h, &stopped.id).await;
            h.docker
                .stop_container(
                    &stopped.id,
                    None::<bollard::query_parameters::StopContainerOptions>,
                )
                .await
                .expect("stop isolated Compose fixture");
            fixtures::start_container(h, &replica_a.id).await;
            fixtures::start_container(h, &replica_b.id).await;

            // WHEN topology is read with a complete Docker inventory
            let (status, before) = h.get("/api/topology").await;

            // THEN absent services are separate planned entries while stopped containers
            // and all replicas remain actual inventory records
            assert_eq!(status, reqwest::StatusCode::OK, "{before}");
            let planned = before["planned_services"].as_array().unwrap();
            assert!(
                planned.iter().any(|service| service["service"] == "pending"
                    && service["profile_state"] == "default")
            );
            assert!(planned.iter().any(|service| {
                service["host_id"] == "local" && service["service"] == "pending"
            }));
            assert!(
                planned
                    .iter()
                    .any(|service| service["project"] == "second-project"
                        && service["service"] == "pending")
            );
            assert!(
                planned
                    .iter()
                    .any(|service| service["service"] == "diagnostics"
                        && service["profile_state"] == "active")
            );
            assert!(
                planned
                    .iter()
                    .any(|service| service["service"] == "optional"
                        && service["profile_state"] == "inactive")
            );
            assert!(planned.iter().any(|service| service["service"] == "oneoff"));
            assert!(planned.iter().any(|service| {
                service["project"] == "second-project" && service["service"] == "running"
            }));
            assert!(
                !planned
                    .iter()
                    .any(|service| service["project"] == "planned-project"
                        && (service["service"] == "stopped"
                            || service["service"] == "replica"
                            || service["service"] == "running"))
            );
            for id in [&stopped.id, &replica_a.id, &replica_b.id] {
                assert!(
                    before["containers"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|container| container["id"] == *id)
                );
            }
            assert!(
                before["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|container| {
                        container["id"] == oneoff.id && container["compose_oneoff"] == true
                    })
            );
            assert!(before["compose_diagnostics"].as_array().unwrap().is_empty());
            let dependencies = before["compose_dependencies"].as_array().unwrap();
            assert_eq!(
                dependencies.len(),
                4,
                "one record per scoped service pair: {before}"
            );
            assert!(dependencies.iter().any(|dependency| {
                dependency["host_id"] == "local"
                    && dependency["project"] == "planned-project"
                    && dependency["source_service"] == "running"
                    && dependency["target_service"] == "pending"
                    && dependency["condition"] == "service_healthy"
            }));
            assert!(dependencies.iter().any(|dependency| {
                dependency["project"] == "planned-project"
                    && dependency["source_service"] == "running"
                    && dependency["target_service"] == "external-optional"
            }));

            // WHEN a container appears with the planned service identity
            let pending = fixtures::create_compose_container(
                h,
                &h.unique_name("planned-later"),
                &network.name,
                "planned-project",
                "pending",
                "compose-planned",
            )
            .await;
            let (status, after) = h.get("/api/topology").await;

            // THEN reconciliation removes the planned duplicate and keeps the real DTO
            assert_eq!(status, reqwest::StatusCode::OK, "{after}");
            assert!(
                !after["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| service["project"] == "planned-project"
                        && service["service"] == "pending")
            );
            assert!(
                after["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| service["project"] == "second-project"
                        && service["service"] == "pending")
            );
            assert!(
                after["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| service["project"] == "second-project"
                        && service["service"] == "running")
            );
            assert!(
                after["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|container| container["id"] == pending.id)
            );

            // WHEN the isolated Docker daemon goes offline while configured sources remain readable
            h.pause_dind().await;
            let (offline_status, offline) =
                tokio::time::timeout(Duration::from_secs(8), h.get("/api/topology"))
                    .await
                    .expect("offline topology request must remain bounded");

            // THEN no planned entries are fabricated from a partial or offline inventory
            assert_eq!(
                offline_status,
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "{offline}"
            );
            assert!(
                offline.get("planned_services").is_none(),
                "offline response must not contain planned services: {offline}"
            );

            // WHEN the private daemon recovers
            h.unpause_dind().await;
            let (recovered_status, recovered) = h.get("/api/topology").await;

            // THEN both Docker and Compose projections are available again
            assert_eq!(recovered_status, reqwest::StatusCode::OK, "{recovered}");
            assert!(
                recovered["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| service["project"] == "planned-project"
                        && service["service"] == "diagnostics")
            );
        })
    })
    .await;
}

#[tokio::test]
async fn planned_services_scope_identity_and_offline_inventory_by_engine() {
    let compose = "services:\n  web: {image: alpine}\n";
    let overrides = HarnessOverrides::new()
        .with_engine_count(2)
        .compose_source_on_engine("alpha", "shared-project", compose, &[])
        .compose_source_on_engine("beta", "shared-project", compose, &[]);
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN two isolated engines with the same Compose project and service configured
            fixtures::ensure_image(h).await;
            let alpha_container = fixtures::create_compose_container_on_engine(
                h,
                &h.docker,
                &h.unique_name("alpha-web"),
                "none",
                "shared-project",
                "web",
                "compose-host-scope",
            )
            .await;

            // WHEN both engines are online but only alpha has a matching container
            let (status, online) = h.get("/api/topology").await;

            // THEN alpha's instance does not suppress beta's host-scoped planned service
            assert_eq!(status, reqwest::StatusCode::OK, "{online}");
            assert!(
                online["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|container| {
                        container["id"] == format!("alpha:{}", alpha_container.id)
                            && container["host_id"] == "alpha"
                    })
            );
            assert!(
                online["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| {
                        service["host_id"] == "beta"
                            && service["project"] == "shared-project"
                            && service["service"] == "web"
                    })
            );
            assert!(
                !online["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| {
                        service["host_id"] == "alpha" && service["service"] == "web"
                    })
            );

            // WHEN beta goes offline
            h.pause_second_dind().await;
            let (offline_status, offline) = h.get("/api/topology").await;

            // THEN alpha's complete inventory remains visible and beta's planned view is withheld
            assert_eq!(offline_status, reqwest::StatusCode::OK, "{offline}");
            assert!(
                offline["hosts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|host| { host["id"] == "alpha" && host["online"] == true })
            );
            assert!(
                offline["hosts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|host| { host["id"] == "beta" && host["online"] == false })
            );
            assert!(
                offline["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|container| {
                        container["id"] == format!("alpha:{}", alpha_container.id)
                            && container["host_id"] == "alpha"
                    })
            );
            assert!(
                !offline["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| { service["host_id"] == "beta" })
            );
            assert!(
                offline["compose_diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| {
                        diagnostic["host_id"] == "beta" && diagnostic["project"] == "shared-project"
                    })
            );

            // WHEN beta recovers
            h.unpause_second_dind().await;

            // THEN its planned service is available again from the same source
            let (recovered_status, recovered) = h.get("/api/topology").await;
            assert_eq!(recovered_status, reqwest::StatusCode::OK, "{recovered}");
            assert!(
                recovered["planned_services"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|service| { service["host_id"] == "beta" && service["service"] == "web" })
            );
        })
    })
    .await;
}

#[tokio::test]
async fn malformed_compose_source_preserves_complete_docker_inventory() {
    let overrides = HarnessOverrides::new()
        .compose_source("broken-project", "services: [\n", &[])
        .additional_compose_source(
            "alias-project",
            "services:\n  base: &service {image: alpine}\n  alias: *service\n",
            &[],
        )
        .additional_compose_source(
            "duplicate-project",
            "services:\n  same: {image: alpine}\n  same: {image: nginx}\n",
            &[],
        )
        .additional_compose_source(
            "missing-dependency",
            "services:\n  web: {image: alpine, depends_on: [absent]}\n",
            &[],
        )
        .additional_compose_source(
            "invalid-condition",
            "services:\n  db: {image: alpine}\n  web: {image: alpine, depends_on: {db: {condition: service_unknown}}}\n",
            &[],
        );
    let overrides = overrides
        .additional_compose_source(
            "include-project",
            "include: [common.yaml]\nservices: {}\n",
            &[],
        )
        .additional_compose_source(
            "root-merge-project",
            "<<: {services: {base: {image: alpine}}}\n",
            &[],
        )
        .additional_compose_source("missing-services-project", "name: no-services\n", &[])
        .additional_compose_source("services-type-project", "services: []\n", &[])
        .additional_compose_source(
            "service-name-project",
            "services:\n  'bad/name': {image: alpine}\n",
            &[],
        )
        .additional_compose_source("service-type-project", "services:\n  worker: null\n", &[])
        .additional_compose_source(
            "extends-project",
            "services:\n  worker:\n    extends: base\n",
            &[],
        )
        .additional_compose_source(
            "service-merge-project",
            "services:\n  worker:\n    <<: {image: alpine}\n",
            &[],
        )
        .additional_compose_source(
            "profiles-type-project",
            "services:\n  worker:\n    profiles: debug\n",
            &[],
        )
        .additional_compose_source(
            "profile-interpolation-project",
            "services:\n  worker:\n    profiles: ['${DEBUG}']\n",
            &[],
        )
        .additional_compose_source(
            "profile-name-project",
            "services:\n  worker:\n    profiles: ['.debug']\n",
            &[],
        )
        .additional_compose_source(
            "service-interpolation-project",
            "services:\n  '${SERVICE}': {image: alpine}\n",
            &[],
        )
        .additional_compose_source(
            "broken-project",
            "services:\n  still-broken: {image: alpine}\n",
            &[],
        );
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN an invalid explicit Compose file and a real container in the private daemon
            fixtures::ensure_image(h).await;
            let network = fixtures::create_network(
                h,
                &h.unique_name("bad-compose"),
                "bridge",
                false,
                "compose-bad",
            )
            .await;
            let actual = fixtures::create_and_start_network_container(
                h,
                &h.unique_name("actual-survives"),
                &network.name,
                &DEMO_CONTAINER_COMMAND,
                "compose-bad",
            )
            .await;

            // WHEN topology loading encounters the malformed source
            let (status, body) = h.get("/api/topology").await;

            // THEN source diagnostics are explicit and the complete live inventory remains visible
            assert_eq!(status, reqwest::StatusCode::OK, "{body}");
            assert!(
                body["containers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["id"] == actual.id)
            );
            assert!(
                body["networks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["id"] == network.id)
            );
            assert!(body["planned_services"].as_array().unwrap().is_empty());
            assert!(!body["compose_diagnostics"].as_array().unwrap().is_empty());
            assert!(
                body["compose_diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| {
                        diagnostic["project"] == "alias-project"
                            && diagnostic["error"]
                                .as_str()
                                .unwrap_or_default()
                                .contains("anchors or aliases")
                    })
            );
            for project in ["missing-dependency", "invalid-condition"] {
                assert!(
                    body["compose_diagnostics"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|diagnostic| diagnostic["project"] == project),
                    "expected diagnostic for {project}: {body}"
                );
            }
            assert!(
                body["compose_diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| {
                        diagnostic["project"] == "duplicate-project"
                            && diagnostic["error"]
                                .as_str()
                                .unwrap_or_default()
                                .contains("duplicate")
                    })
            );
            for (project, reason) in [
                ("include-project", "include"),
                ("root-merge-project", "merge"),
                ("missing-services-project", "services mapping"),
                ("services-type-project", "services mapping"),
                ("service-name-project", "identifier"),
                ("service-type-project", "expected a mapping"),
                ("extends-project", "extends"),
                ("service-merge-project", "merge keys"),
                ("profiles-type-project", "invalid profiles"),
                ("profile-interpolation-project", "interpolation"),
                ("profile-name-project", "profile identifier"),
                ("service-interpolation-project", "interpolation"),
                ("broken-project", "duplicate Compose source project"),
            ] {
                assert!(
                    body["compose_diagnostics"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|diagnostic| {
                            diagnostic["project"] == project
                                && diagnostic["error"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .contains(reason)
                        }),
                    "expected diagnostic for {project} containing {reason}: {}",
                    body["compose_diagnostics"]
                );
            }
        })
    })
    .await;
}

/// Seeds three networks with 2, 3, and 4 containers, prints the live API URL,
/// and holds the isolated topology open for visual inspection.
///
/// This is an interactive demo, not a contract test. Run it through the suite
/// runner with `backend/tests/run_backend_e2e.sh demo --ignored --nocapture`.
/// Set `DEMO_HOLD_SECONDS` to bound the hold; Ctrl+C stops early and cleans up.
#[tokio::test]
#[ignore = "interactive demo: seeds a fake topology and holds it for inspection"]
async fn demo_three_networks_with_fake_containers() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            let hold_seconds = std::env::var("DEMO_HOLD_SECONDS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(DEMO_HOLD_SECONDS_DEFAULT);

            #[cfg(unix)]
            let mut interrupt =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .expect("register demo SIGINT handler");
            #[cfg(unix)]
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("register demo SIGTERM handler");

            let setup = async {
                fixtures::ensure_image(h).await;

                let mut summary = Vec::new();
                let mut demo_network_manifest = Vec::new();
                let mut demo_container_manifest = Vec::new();
                let mut created_networks = Vec::new();
                for (stem, count) in DEMO_NETWORKS {
                    let network = fixtures::create_network(
                        h,
                        &h.unique_name(&format!("demo-{stem}")),
                        "bridge",
                        false,
                        "demo",
                    )
                    .await;
                    let mut names = Vec::new();
                    for index in 1..=count {
                        let name = h.unique_name(&format!("demo-{stem}-{index}"));
                        let container = fixtures::create_and_start_network_container(
                            h,
                            &name,
                            &network.name,
                            &DEMO_CONTAINER_COMMAND,
                            "demo",
                        )
                        .await;
                        demo_container_manifest.push(serde_json::json!({
                            "name": container.name,
                            "id": container.id,
                            "networks": [network.name.clone()],
                        }));
                        names.push(name);
                    }
                    summary.push(format!("  {}: {}", network.name, names.join(", ")));
                    demo_network_manifest.push(serde_json::json!({
                        "name": network.name,
                        "id": network.id,
                    }));
                    created_networks.push(network);
                }

                let frontend_name = created_networks
                    .first()
                    .expect("demo frontend network exists")
                    .name
                    .clone();
                let backend_name = created_networks
                    .get(1)
                    .expect("demo backend network exists")
                    .name
                    .clone();
                let multi_name = h.unique_name("demo-shared");
                let multi_homed = fixtures::create_container(
                    h,
                    &multi_name,
                    &DEMO_CONTAINER_COMMAND,
                    HostConfig {
                        network_mode: Some(frontend_name.clone()),
                        port_bindings: Some(HashMap::from([
                            (
                                "8080/tcp".to_string(),
                                Some(vec![PortBinding {
                                    host_ip: Some("127.0.0.1".to_string()),
                                    host_port: Some("0".to_string()),
                                }]),
                            ),
                            (
                                "8081/tcp".to_string(),
                                Some(vec![PortBinding {
                                    host_ip: Some("0.0.0.0".to_string()),
                                    host_port: Some("0".to_string()),
                                }]),
                            ),
                        ])),
                        ..Default::default()
                    },
                    Some(vec!["8080/tcp", "8081/tcp"]),
                    None,
                    "demo",
                )
                .await;
                fixtures::start_container(h, &multi_homed.id).await;
                fixtures::connect_container_to_network(h, &multi_homed.id, &backend_name).await;
                demo_container_manifest.push(serde_json::json!({
                    "name": multi_homed.name,
                    "id": multi_homed.id,
                    "networks": [frontend_name.clone(), backend_name.clone()],
                    "host_bindings": [
                        "127.0.0.1:0 -> 8080/tcp",
                        "0.0.0.0:0 -> 8081/tcp"
                    ],
                }));
                summary.push(format!(
                    "  {}: {} + {} (loopback 8080/tcp, wildcard 8081/tcp)",
                    multi_homed.name, frontend_name, backend_name
                ));

                write_demo_ready_file(
                    h,
                    hold_seconds,
                    &demo_network_manifest,
                    &demo_container_manifest,
                );

                eprintln!("\nDEMO READY (token {})", h.run_id);
                eprintln!("  topology:   {}/api/topology", h.base_url);
                eprintln!("  containers: {}/api/containers", h.base_url);
                eprintln!("  networks:   {}/api/networks", h.base_url);
                eprintln!("  fixtures:");
                for line in &summary {
                    eprintln!("{line}");
                }
                eprintln!(
                    "Holding for up to {hold_seconds}s; press Ctrl+C to stop and clean up.\n"
                );
            };

            #[cfg(unix)]
            tokio::select! {
                _ = setup => {}
                _ = interrupt.recv() => {
                    eprintln!("SIGINT received during startup; cleaning up...");
                    return;
                }
                _ = terminate.recv() => {
                    eprintln!("SIGTERM received during startup; cleaning up...");
                    return;
                }
            }
            #[cfg(not(unix))]
            setup.await;

            #[cfg(unix)]
            tokio::select! {
                _ = interrupt.recv() => eprintln!("SIGINT received; cleaning up..."),
                _ = terminate.recv() => eprintln!("SIGTERM received; cleaning up..."),
                _ = tokio::time::sleep(Duration::from_secs(hold_seconds)) => {
                    eprintln!("Demo hold elapsed; cleaning up...");
                }
            }
            #[cfg(not(unix))]
            tokio::select! {
                _ = tokio::signal::ctrl_c() => eprintln!("Ctrl+C received; cleaning up..."),
                _ = tokio::time::sleep(Duration::from_secs(hold_seconds)) => {
                    eprintln!("Demo hold elapsed; cleaning up...");
                }
            }
        })
    })
    .await;
}

fn write_demo_ready_file(
    h: &E2eHarness,
    hold_seconds: u64,
    networks: &[Value],
    containers: &[Value],
) {
    let Some(path) = std::env::var_os("DEMO_READY_FILE").map(PathBuf::from) else {
        return;
    };
    let payload = serde_json::json!({
        "base_url": h.base_url,
        "run_id": h.run_id,
        "token": h.run_id,
        "dind_id": h.dind_container_id(),
        "backend_id": h.backend_container_id(),
        "hold_seconds": hold_seconds,
        "topology_url": format!("{}/api/topology", h.base_url),
        "networks": networks,
        "containers": containers,
    });
    let temporary = path.with_extension(format!("tmp-{}-{}", std::process::id(), hold_seconds));
    let rendered = serde_json::to_vec_pretty(&payload).expect("serialize demo readiness");
    fs::write(&temporary, rendered)
        .unwrap_or_else(|error| panic!("write demo readiness {}: {error}", temporary.display()));
    fs::rename(&temporary, &path).unwrap_or_else(|error| {
        let _ = fs::remove_file(&temporary);
        panic!("publish demo readiness {}: {error}", path.display());
    });
}

#[tokio::test]
async fn topology_optional_reference_sources_select_keys_deduplicate_files_and_recover() {
    let source_config = r#"
- engine_id: local
  project: shop
  service: web
  reference_id: database-env
  kind: environment
  key: DATABASE_URL
  network: shop_default
  expected_host: db
  target_container: shop-db
- engine_id: local
  project: shop
  service: web
  reference_id: duplicate-env
  kind: environment
  key: DUPLICATE_URL
  network: shop_default
  expected_host: db
  target_container: shop-db
- engine_id: local
  project: shop
  service: web
  reference_id: cache-json
  kind: mounted_json
  path: /app/application-reference-fixture/app.json
  pointer: /services/cache/url
  network: shop_default
  expected_host: cache
  target_container: shop-cache
- engine_id: local
  project: shop
  service: web
  reference_id: database-json
  kind: mounted_json
  path: /app/application-reference-fixture/app.json
  pointer: /services/database/url
  network: shop_default
  expected_host: db
  target_container: shop-db
"#;
    let overrides = HarnessOverrides::new()
        .application_reference_fixture(None)
        .config("application_reference_sources", source_config);
    E2eHarness::run_with_overrides(overrides, |h| {
        Box::pin(async move {
            // GIVEN exact Compose selectors, one inspect key, two pointers to one absent read, and a one-off sibling
            fixtures::ensure_image(h).await;
            let network = fixtures::create_network(h, "shop_default", "bridge", false, "application-reference-source").await;
            let database = fixtures::create_labeled_network_container(h, "shop-db", &network.name, "fixture.target", "yes", "application-reference-source").await;
            let cache = fixtures::create_labeled_network_container(h, "shop-cache", &network.name, "fixture.target", "yes", "application-reference-source").await;
            let source = fixtures::create_compose_environment_container(h, "shop-web", &network.name, "shop", "web", vec![
                "DATABASE_URL=postgresql://operator:raw-secret@db:5432/app?password=query-secret".into(),
                "UNSELECTED_SECRET=not-projected".into(),
                "DUPLICATE_URL=redis://one:secret@db:6379".into(),
                "DUPLICATE_URL=redis://two:secret@db:6379".into(),
            ], "application-reference-source").await;
            let oneoff = fixtures::create_compose_oneoff_container(h, "shop-web-run", &network.name, "shop", "web", "application-reference-source").await;
            for container in [&database, &cache, &source, &oneoff] { fixtures::start_container(h, &container.id).await; }

            // WHEN the mounted JSON file is absent, the selected inspect value resolves and the file reports unavailable
            let (status, first) = h.get("/api/topology").await;
            assert_eq!(status, reqwest::StatusCode::OK);
            let refs = first["application_references"].as_array().unwrap();
            let env_reference = refs.iter().find(|item| item["reference_id"] == "database-env").expect("environment reference");
            assert_eq!(env_reference["source_container_id"], source.id);
            assert_eq!(env_reference["resolution"], "resolved");
            assert_eq!(env_reference["provenance"], "environment");
            assert!(refs.iter().all(|item| item["reference_id"] != "cache-json" && item["reference_id"] != "database-json"));
            assert!(first["application_reference_diagnostics"].as_array().unwrap().iter().any(|item| item["reference_id"] == "cache-json" && item["code"] == "source_unavailable"));
            let serialized = first.to_string();
            assert!(!serialized.contains("raw-secret"));
            assert!(!serialized.contains("query-secret"));
            assert!(!serialized.contains("not-projected"));
            assert!(!serialized.contains("one:secret"));
            assert!(!serialized.contains("two:secret"));
            assert!(first["application_reference_diagnostics"].as_array().unwrap().iter().any(|item| item["reference_id"] == "duplicate-env" && item["code"] == "invalid_source_value"));
            assert_eq!(first["containers"].as_array().unwrap().iter().filter(|item| item["compose_service"] == "web").count(), 2);

            // WHEN the read-only mounted file becomes available, both exact pointers share one file read and resolve
            h.write_application_reference_fixture(r#"{"services":{"cache":{"url":"redis://:cache-secret@cache:6379/0"},"database":{"url":"postgresql://:mount-secret@db:5432/db"}}}"#).expect("write file fixture behind read-only bind mount");
            let (recovered_status, recovered) = h.get("/api/topology").await;
            assert_eq!(recovered_status, reqwest::StatusCode::OK);
            let recovered_refs = recovered["application_references"].as_array().unwrap();
            for id in ["cache-json", "database-json"] {
                let item = recovered_refs.iter().find(|item| item["reference_id"] == id).expect("mounted reference");
                assert_eq!(item["resolution"], "resolved");
                assert_eq!(item["provenance"], "mounted_json");
            }
            let recovered_text = recovered.to_string();
            assert!(!recovered_text.contains("cache-secret"));
            assert!(!recovered_text.contains("mount-secret"));
        })
    }).await;
}
