//! Container log history and live-follow endpoint scenarios.

use std::time::Duration;

use bollard::{
    container::RemoveContainerOptions,
    models::{HostConfig, HostConfigLogConfig},
};
use reqwest::{
    StatusCode,
    header::{self, HeaderMap},
};
use serde_json::Value;
use tokio::time::{Instant, sleep};

use super::{E2eHarness, fixtures};

const TICK_COMMAND: &str = "i=0; while true; do echo tick-$i; i=$((i+1)); sleep 0.2; done";
const LIVE_WAIT: Duration = Duration::from_secs(10);
const SLOT_RELEASE_WAIT: Duration = Duration::from_secs(5);

/// A client with no short total-request timeout so follow streams can stay open.
fn live_client() -> reqwest::Client {
    reqwest::Client::builder()
        .build()
        .expect("create streaming HTTP client")
}

fn header_value(headers: &HeaderMap, name: header::HeaderName) -> &str {
    headers
        .get(&name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_else(|| panic!("follow response is missing the {name} header"))
}

fn tick_number(line: &str) -> Option<u64> {
    line.trim().strip_prefix("tick-")?.parse().ok()
}

fn max_history_tick(body: &Value) -> Option<u64> {
    body["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("history entries must be an array: {body}"))
        .iter()
        .filter_map(|entry| entry["line"].as_str().and_then(tick_number))
        .max()
}

fn find_container_id(query: &Value) -> &str {
    query["container_id"]
        .as_str()
        .unwrap_or_else(|| panic!("log response is missing a container_id: {query}"))
}

#[tokio::test]
async fn container_logs_history_and_follow_show_recent_and_live_output() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a running container that continuously prints tick lines
            fixtures::ensure_image(h).await;
            let running = fixtures::create_container(
                h,
                &h.unique_name("logs-running"),
                &["sh", "-c", TICK_COMMAND],
                HostConfig::default(),
                None,
                None,
                "logs",
            )
            .await;
            fixtures::start_container(h, &running.id).await;
            fixtures::wait_state(h, &running.id, "running", Duration::from_secs(10)).await;

            // AND an exited container that printed two distinct marker lines
            let exited = fixtures::create_container(
                h,
                &h.unique_name("logs-exited"),
                &["sh", "-c", "echo marker-alpha; echo marker-beta"],
                HostConfig::default(),
                None,
                None,
                "logs",
            )
            .await;
            fixtures::start_container(h, &exited.id).await;
            fixtures::wait_state(h, &exited.id, "exited", Duration::from_secs(10)).await;

            // WHEN finite history is requested for the exited container
            let exited_path = format!("/api/containers/{}/logs?tail=200", exited.id);
            let (status, exited_history) = h.get(&exited_path).await;

            // THEN the response contains both marker lines with timestamps
            assert_eq!(
                status,
                StatusCode::OK,
                "exited container history: {exited_history}"
            );
            assert_eq!(find_container_id(&exited_history), exited.id);
            fixtures::assert_timestamp(&exited_history["fetched_at"]);
            let exited_entries = exited_history["entries"]
                .as_array()
                .unwrap_or_else(|| panic!("exited history entries must be an array: {exited_history}"));
            let exited_lines: Vec<&str> = exited_entries
                .iter()
                .filter_map(|entry| entry["line"].as_str())
                .collect();
            for marker in ["marker-alpha", "marker-beta"] {
                assert!(
                    exited_lines.contains(&marker),
                    "exited history is missing {marker}: {exited_history}"
                );
            }
            assert!(
                exited_entries
                    .iter()
                    .any(|entry| entry["timestamp"].is_string()),
                "exited history must include a timestamp: {exited_history}"
            );

            // AND finite history for the running container eventually includes tick lines
            let running_path = format!("/api/containers/{}/logs?tail=200", running.id);
            let deadline = Instant::now() + Duration::from_secs(10);
            let (running_history, history_max_tick) = loop {
                let (status, body) = h.get(&running_path).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "running container history: {body}"
                );
                assert_eq!(find_container_id(&body), running.id);
                if let Some(max_tick) = max_history_tick(&body) {
                    break (body, max_tick);
                }
                assert!(
                    Instant::now() < deadline,
                    "running container never produced tick history: {body}"
                );
                sleep(Duration::from_millis(100)).await;
            };
            let running_entries = running_history["entries"]
                .as_array()
                .unwrap_or_else(|| panic!("running history entries must be an array: {running_history}"));
            assert!(
                running_entries
                    .iter()
                    .any(|entry| entry["timestamp"].is_string()),
                "running history must include a timestamp: {running_history}"
            );

            // WHEN a follow stream is opened for the running container
            let stream_url = format!(
                "{}/api/containers/{}/logs/stream?tail=200",
                h.base_url, running.id
            );
            let mut response = live_client()
                .get(&stream_url)
                .send()
                .await
                .expect("open follow stream");

            // THEN the stream exposes the documented NDJSON headers
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "follow stream status: {}",
                response.status()
            );
            assert_eq!(
                header_value(response.headers(), header::CONTENT_TYPE),
                "application/x-ndjson"
            );
            assert_eq!(
                header_value(response.headers(), header::CACHE_CONTROL),
                "no-store"
            );
            assert_eq!(
                header_value(response.headers(), header::HeaderName::from_static("x-accel-buffering")),
                "no"
            );

            // AND it emits a live tick beyond the largest tick already in history
            let mut buffer = Vec::new();
            let mut received = Vec::new();
            let mut max_streamed_tick = None;
            let mut saw_streamed_timestamp = false;
            let saw_live_tick = tokio::time::timeout(LIVE_WAIT, async {
                loop {
                    let chunk = response
                        .chunk()
                        .await
                        .unwrap_or_else(|error| panic!("read follow stream chunk: {error}"));
                    let Some(chunk) = chunk else {
                        return false;
                    };
                    buffer.extend_from_slice(&chunk);
                    while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                        let frame: Vec<u8> = buffer.drain(..=newline).collect();
                        let text =
                            String::from_utf8_lossy(&frame[..frame.len() - 1]).into_owned();
                        if text.trim().is_empty() {
                            continue;
                        }
                        received.push(text.clone());
                        let event: Value = serde_json::from_str(&text)
                            .unwrap_or_else(|error| panic!("invalid NDJSON event ({error}): {text}"));
                        if event["type"] == "line" {
                            if let Some(tick) =
                                event["line"].as_str().and_then(tick_number)
                            {
                                max_streamed_tick =
                                    Some(max_streamed_tick.map_or(tick, |max: u64| max.max(tick)));
                            }
                            if event["timestamp"].is_string() {
                                saw_streamed_timestamp = true;
                            }
                        }
                        if max_streamed_tick.is_some_and(|tick| tick > history_max_tick)
                            && saw_streamed_timestamp
                        {
                            return true;
                        }
                    }
                }
            })
            .await;

            match saw_live_tick {
                Ok(true) => {}
                Ok(false) => panic!(
                    "follow stream closed before a live tick beyond {history_max_tick} arrived; received: {received:?}"
                ),
                Err(_) => panic!(
                    "follow stream produced no live tick beyond {history_max_tick} within {LIVE_WAIT:?}; received: {received:?}"
                ),
            }
            assert!(
                saw_streamed_timestamp,
                "follow stream must include a timestamp: {received:?}"
            );
            drop(response);
        })
    })
    .await;
}

#[tokio::test]
async fn project_logs_history_selected_engine_and_service_labels_return_recent_tails() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN two stopped real Compose containers with distinct services and log markers.
            fixtures::ensure_image(h).await;
            let project = h.unique_name("history-project");
            let api = fixtures::create_compose_history_container(
                h,
                &h.unique_name("history-api"),
                &["sh", "-c", "echo api-history-marker"],
                &project,
                "api",
                "project-logs",
            )
            .await;
            let db = fixtures::create_compose_history_container(
                h,
                &h.unique_name("history-db"),
                &["sh", "-c", "echo db-history-marker"],
                &project,
                "db",
                "project-logs",
            )
            .await;
            fixtures::start_container(h, &api.id).await;
            fixtures::wait_state(h, &api.id, "exited", Duration::from_secs(10)).await;
            fixtures::start_container(h, &db.id).await;
            fixtures::wait_state(h, &db.id, "exited", Duration::from_secs(10)).await;

            // WHEN history is requested for the exact Engine/project and then narrowed to one service.
            let path = format!("/api/project-logs?engine_id=local&project={project}&limit=20");
            let (status, body) = h.get(&path).await;
            let (filtered_status, filtered) = h.get(&format!("{path}&services=api")).await;

            // THEN both stopped sources appear in the merge and service narrowing excludes the other source.
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["project"], project);
            assert_eq!(body["complete"], true);
            assert!(body["entries"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["line"] == "api-history-marker")
            }));
            assert!(body["entries"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["line"] == "db-history-marker")
            }));
            assert_eq!(filtered_status, StatusCode::OK, "{filtered}");
            assert_eq!(filtered["sources"].as_array().map(Vec::len), Some(1));
            assert_eq!(filtered["sources"][0]["service"], "api");
            assert!(filtered["entries"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .all(|entry| entry["line"] != "db-history-marker")
            }));
            let (_, headers, _) = h.get_with_headers(&path).await;
            assert_eq!(header_value(&headers, header::CACHE_CONTROL), "no-store");

            // AND unknown and duplicate keys are rejected before reading Docker logs.
            let (unknown_status, unknown) = h.get(&format!("{path}&extra=x")).await;
            let (duplicate_status, duplicate) = h.get(&format!("{path}&limit=20")).await;
            assert_eq!(unknown_status, StatusCode::BAD_REQUEST, "{unknown}");
            assert_eq!(duplicate_status, StatusCode::BAD_REQUEST, "{duplicate}");
        })
    })
    .await;
}

#[tokio::test]
async fn project_logs_follow_running_source_streams_scoped_lines() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN one running project source that continuously emits live markers.
            fixtures::ensure_image(h).await;
            let project = h.unique_name("follow-project");
            let source = fixtures::create_compose_history_container(
                h,
                &h.unique_name("follow-api"),
                &["sh", "-c", TICK_COMMAND],
                &project,
                "api",
                "project-logs-follow",
            )
            .await;
            fixtures::start_container(h, &source.id).await;
            fixtures::wait_state(h, &source.id, "running", Duration::from_secs(10)).await;

            // WHEN the selected project follow is opened.
            let url = format!(
                "{}/api/project-logs/stream?engine_id=local&project={project}&services=api",
                h.base_url
            );
            let mut response = live_client()
                .get(url.clone())
                .send()
                .await
                .expect("open project follow");

            // THEN start, source status, and a source-tagged line arrive as NDJSON.
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                header_value(response.headers(), header::CONTENT_TYPE),
                "application/x-ndjson"
            );
            let mut buffered = String::new();
            let mut events = Vec::new();
            let deadline = Instant::now() + LIVE_WAIT;
            while Instant::now() < deadline {
                let chunk = tokio::time::timeout(Duration::from_secs(2), response.chunk()).await;
                let Ok(Ok(Some(chunk))) = chunk else {
                    continue;
                };
                buffered.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(index) = buffered.find('\n') {
                    let line = buffered.drain(..=index).collect::<String>();
                    if let Ok(event) = serde_json::from_str::<Value>(line.trim()) {
                        events.push(event);
                    }
                }
                if events.iter().any(|event| event["type"] == "line") {
                    break;
                }
            }
            assert_eq!(
                events.first().map(|event| event["type"].as_str()),
                Some(Some("start")),
                "{events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|event| event["type"] == "source_status" && event["state"] == "following"),
                "{events:?}"
            );
            assert!(
                events.iter().any(|event| event["type"] == "line"
                    && event["line"]
                        .as_str()
                        .is_some_and(|line| line.starts_with("tick-"))
                    && event["container_id"]
                        .as_str()
                        .is_some_and(|id| id.ends_with(&source.id))),
                "{events:?}"
            );
            drop(response);

            // AND history-only parameters are rejected on the stream route.
            let (status, body) = h.get(&format!("/api/project-logs/stream?engine_id=local&project={project}&services=api&limit=10")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

            // AND the project source competes atomically with existing single-container followers.
            let client = live_client();
            let container_url = format!(
                "{}/api/containers/{}/logs/stream?tail=0",
                h.base_url, source.id
            );
            let mut container_streams = Vec::new();
            let release_deadline = Instant::now() + SLOT_RELEASE_WAIT;
            loop {
                let response = client.get(&container_url).send().await.expect("open container follower after project cleanup");
                if response.status() == StatusCode::OK {
                    container_streams.push(response);
                    break;
                }
                assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                assert!(Instant::now() < release_deadline, "project follow did not release its shared slot");
                sleep(Duration::from_millis(100)).await;
            }
            for _ in 0..2 {
                let response = client.get(&container_url).send().await.expect("open container follower");
                assert_eq!(response.status(), StatusCode::OK);
                container_streams.push(response);
            }
            let project_stream = client
                .get(url.clone())
                .send()
                .await
                .expect("open fourth shared follower slot");
            assert_eq!(project_stream.status(), StatusCode::OK);
            let excess = client
                .get(&container_url)
                .send()
                .await
                .expect("request excess shared follower");
            assert_eq!(excess.status(), StatusCode::TOO_MANY_REQUESTS);
            drop(project_stream);
            drop(container_streams);
            let deadline = Instant::now() + SLOT_RELEASE_WAIT;
            loop {
                let replacement = client
                    .get(&container_url)
                    .send()
                    .await
                    .expect("retry after follower cleanup");
                if replacement.status() == StatusCode::OK {
                    drop(replacement);
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "shared follower permits were not released"
                );
                sleep(Duration::from_millis(100)).await;
            }
        })
    })
    .await;
}

#[tokio::test]
async fn container_logs_empty_invalid_unsupported_and_removed_are_explicit() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a running container that prints nothing
            fixtures::ensure_image(h).await;
            let empty = fixtures::create_container(
                h,
                &h.unique_name("logs-empty"),
                &["sh", "-c", "sleep 60"],
                HostConfig::default(),
                None,
                None,
                "logs",
            )
            .await;
            fixtures::start_container(h, &empty.id).await;
            fixtures::wait_state(h, &empty.id, "running", Duration::from_secs(10)).await;

            // AND a running container whose logging driver cannot be read
            let unsupported = fixtures::create_container(
                h,
                &h.unique_name("logs-none-driver"),
                &["sh", "-c", "sleep 60"],
                HostConfig {
                    log_config: Some(HostConfigLogConfig {
                        typ: Some("none".to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
                None,
                "logs",
            )
            .await;
            fixtures::start_container(h, &unsupported.id).await;
            fixtures::wait_state(h, &unsupported.id, "running", Duration::from_secs(10)).await;

            // AND a container that is created then removed
            let removed = fixtures::create_container(
                h,
                &h.unique_name("logs-removed"),
                &["sh", "-c", "true"],
                HostConfig::default(),
                None,
                None,
                "logs",
            )
            .await;
            h.docker
                .remove_container(
                    &removed.id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap_or_else(|error| panic!("remove fixture container {}: {error}", removed.id));
            assert_eq!(
                empty.id.len(),
                64,
                "Docker must return a full container ID for the tail checks"
            );

            // WHEN history is requested for the empty container
            let empty_path = format!("/api/containers/{}/logs?tail=200", empty.id);
            let (status, empty_history) = h.get(&empty_path).await;

            // THEN it is an explicit empty result
            assert_eq!(
                status,
                StatusCode::OK,
                "empty container history: {empty_history}"
            );
            assert_eq!(find_container_id(&empty_history), empty.id);
            assert_eq!(
                empty_history["entries"],
                serde_json::json!([]),
                "empty container history: {empty_history}"
            );
            assert_eq!(
                empty_history["truncated"], false,
                "empty container history: {empty_history}"
            );
            fixtures::assert_timestamp(&empty_history["fetched_at"]);

            // WHEN an invalid container ID is requested
            let invalid_id_path = format!("/api/containers/{}/logs?tail=200", "A".repeat(64));
            let (status, invalid_id_body) = h.get(&invalid_id_path).await;

            // THEN it is rejected as an invalid request
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "invalid container id: {invalid_id_body}"
            );
            assert_eq!(
                invalid_id_body["code"], "invalid_request",
                "invalid container id: {invalid_id_body}"
            );

            // WHEN a valid container ID is combined with out-of-range tails
            for tail in ["0", "1001"] {
                let path = format!("/api/containers/{}/logs?tail={tail}", empty.id);
                let (status, body) = h.get(&path).await;

                // THEN history rejects both ends of the range as invalid requests
                assert_eq!(status, StatusCode::BAD_REQUEST, "tail={tail}: {body}");
                assert_eq!(body["code"], "invalid_request", "tail={tail}: {body}");
            }

            // WHEN history or follow receives an ambiguous query or an unknown engine
            for suffix in ["logs", "logs/stream"] {
                let path = format!("/api/containers/{}/{suffix}", empty.id);
                let (status, body) = h.get(&format!("{path}?tail=1&tail=2")).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
                assert_eq!(body["code"], "invalid_request");

                let (status, body) = h.get(&format!("{path}?engine_id=missing")).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
                assert_eq!(body["code"], "container_not_found");
            }
            let invalid_follow_tail = format!("/api/containers/{}/logs/stream?tail=1001", empty.id);
            let (status, body) = h.get(&invalid_follow_tail).await;
            // THEN invalid follow requests fail before the NDJSON stream is committed.
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["code"], "invalid_request");

            // WHEN history is requested for the unsupported logging driver
            let unsupported_path = format!("/api/containers/{}/logs?tail=200", unsupported.id);
            let (status, unsupported_body) = h.get(&unsupported_path).await;

            // THEN the daemon's unsupported-driver response is explicit
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "unsupported logging driver: {unsupported_body}"
            );
            assert_eq!(
                unsupported_body["code"], "logs_unsupported",
                "unsupported logging driver: {unsupported_body}"
            );

            // WHEN history is requested for the removed container
            let removed_path = format!("/api/containers/{}/logs?tail=200", removed.id);
            let (status, removed_body) = h.get(&removed_path).await;

            // THEN the missing container is reported explicitly
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "removed container: {removed_body}"
            );
            assert_eq!(
                removed_body["code"], "container_not_found",
                "removed container: {removed_body}"
            );
        })
    })
    .await;
}

#[tokio::test]
async fn container_logs_dropped_stream_releases_concurrency_slot() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a running container that emits periodic lines
            fixtures::ensure_image(h).await;
            let container = fixtures::create_container(
                h,
                &h.unique_name("logs-slots"),
                &["sh", "-c", TICK_COMMAND],
                HostConfig::default(),
                None,
                None,
                "logs",
            )
            .await;
            fixtures::start_container(h, &container.id).await;
            fixtures::wait_state(h, &container.id, "running", Duration::from_secs(10)).await;

            // WHEN four follow streams are opened and fully established
            let client = live_client();
            let stream_url = format!(
                "{}/api/containers/{}/logs/stream?tail=200",
                h.base_url, container.id
            );
            let mut streams = Vec::new();
            for index in 0..4 {
                let response =
                    tokio::time::timeout(Duration::from_secs(10), client.get(&stream_url).send())
                        .await
                        .unwrap_or_else(|_| {
                            panic!("follow stream {index} did not establish within 10s")
                        })
                        .unwrap_or_else(|error| panic!("open follow stream {index}: {error}"));
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "follow stream {index} status: {}",
                    response.status()
                );
                streams.push(response);
            }

            // AND a fifth follow stream is attempted
            let fifth =
                tokio::time::timeout(Duration::from_secs(10), client.get(&stream_url).send())
                    .await
                    .expect("fifth follow stream request timed out")
                    .expect("send fifth follow stream request");

            // THEN the stream budget rejects it explicitly
            assert_eq!(
                fifth.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "fifth follow stream status: {}",
                fifth.status()
            );
            let fifth_body = tokio::time::timeout(Duration::from_secs(10), fifth.json::<Value>())
                .await
                .expect("read fifth follow stream response")
                .expect("decode fifth follow stream response");
            assert_eq!(
                fifth_body["code"], "too_many_streams",
                "fifth follow stream response: {fifth_body}"
            );

            // WHEN one established stream is dropped
            drop(streams.pop().expect("four established streams are held"));

            // THEN the backend eventually accepts a replacement stream
            let deadline = Instant::now() + SLOT_RELEASE_WAIT;
            let replacement = loop {
                let response =
                    tokio::time::timeout(Duration::from_secs(2), client.get(&stream_url).send())
                        .await
                        .expect("replacement follow stream request timed out")
                        .expect("send replacement follow stream request");
                if response.status() == StatusCode::OK {
                    break response;
                }
                assert_eq!(
                    response.status(),
                    StatusCode::TOO_MANY_REQUESTS,
                    "replacement follow stream status: {}",
                    response.status()
                );
                assert!(
                    Instant::now() < deadline,
                    "log stream permit was not released within {SLOT_RELEASE_WAIT:?}"
                );
                sleep(Duration::from_millis(100)).await;
            };
            streams.push(replacement);

            // AND dropping every stream at the end leaves no held responses
            drop(streams);
        })
    })
    .await;
}
