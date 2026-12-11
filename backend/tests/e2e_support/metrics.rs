//! Selected-container metrics over a private DinD engine.
use super::{E2eHarness, fixtures};
use bollard::{models::HostConfig, query_parameters::StartContainerOptions};
use serde_json::Value;

fn assert_nonnegative_number(value: &Value, field: &str) {
    if let Some(value) = value.get(field).and_then(Value::as_f64) {
        assert!(
            value.is_finite() && value >= 0.0,
            "{field} must be a nonnegative number: {value}"
        );
    }
}

#[tokio::test]
async fn selected_running_container_returns_real_metrics_without_blocking_topology() {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a real running workload created in the isolated DinD fixture
            fixtures::ensure_image(h).await;
            let running = fixtures::create_container(
                h,
                &h.unique_name("metrics-running"),
                &["sh", "-c", "sleep 3600"],
                HostConfig::default(),
                None,
                None,
                "metrics",
            )
            .await;
            h.docker
                .start_container(&running.id, None::<StartContainerOptions>)
                .await
                .unwrap_or_else(|error| panic!("start metrics fixture: {error}"));

            // WHEN a selected-container sample and an independent topology request run together
            let path = format!("/api/engines/default/containers/{}/metrics", running.id);
            let (topology_response, metrics_response) = tokio::join!(
                h.http.get(format!("{}/api/topology", h.base_url)).send(),
                h.http.get(format!("{}{}", h.base_url, path)).send()
            );
            let metrics_response =
                metrics_response.unwrap_or_else(|error| panic!("metrics request failed: {error}"));
            let topology_response = topology_response
                .unwrap_or_else(|error| panic!("topology request failed: {error}"));
            let metrics_status = metrics_response.status();
            let metrics: Value = metrics_response
                .json()
                .await
                .unwrap_or_else(|error| panic!("metrics JSON failed: {error}"));
            let topology_status = topology_response.status();
            let topology: Value = topology_response
                .json()
                .await
                .unwrap_or_else(|error| panic!("topology JSON failed: {error}"));

            // THEN the real sample is scoped, timestamped and has usable Docker measurements
            assert_eq!(
                metrics_status,
                reqwest::StatusCode::OK,
                "metrics response: {metrics}"
            );
            assert_eq!(
                topology_status,
                reqwest::StatusCode::OK,
                "topology response: {topology}"
            );
            assert_eq!(metrics["engine_id"], "default");
            assert_eq!(metrics["container_id"], running.id);
            assert_eq!(metrics["status"], "available");
            assert!(
                metrics["sampled_at"].as_str().is_some(),
                "sample time: {metrics}"
            );
            assert!(
                metrics["age_ms"].as_u64().is_some(),
                "sample age: {metrics}"
            );
            assert!(
                metrics["memory_used_bytes"].as_u64().is_some(),
                "memory sample: {metrics}"
            );
            assert!(
                metrics["memory_limit_bytes"].as_u64().is_some(),
                "memory limit: {metrics}"
            );
            assert_nonnegative_number(&metrics, "cpu_percent");
            assert_nonnegative_number(&metrics, "network_rx_bytes");
            assert_nonnegative_number(&metrics, "network_tx_bytes");

            // WHEN the sampled container is stopped after a cached running sample
            h.docker
                .stop_container(
                    &running.id,
                    Some(bollard::query_parameters::StopContainerOptions {
                        t: Some(1),
                        ..Default::default()
                    }),
                )
                .await
                .unwrap_or_else(|error| panic!("stop metrics fixture: {error}"));
            let (stopped_status, stopped_metrics) = h.get(&path).await;

            // THEN the lifecycle change removes that container's last sample
            assert_eq!(
                stopped_status,
                reqwest::StatusCode::OK,
                "stopped metrics: {stopped_metrics}"
            );
            assert_eq!(stopped_metrics["status"], "stopped");
            assert_eq!(stopped_metrics["sampled_at"], Value::Null);
            for field in [
                "cpu_percent",
                "memory_used_bytes",
                "memory_limit_bytes",
                "network_rx_bytes",
                "network_tx_bytes",
            ] {
                assert!(
                    stopped_metrics.get(field).is_none_or(Value::is_null),
                    "stopped sample unexpectedly has {field}: {stopped_metrics}"
                );
            }
        })
    })
    .await;
}
