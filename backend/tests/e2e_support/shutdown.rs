use std::time::Duration;

use serde_json::Value;
use tokio::time::{Instant, sleep, timeout};

use super::E2eHarness;

async fn assert_signal_drains_active_health_request(signal: &'static str) {
    E2eHarness::run(|h| {
        Box::pin(async move {
            // GIVEN a ready backend and a responsive HTTP connection
            let (status, config) = h.get("/api/config").await;
            assert_eq!(status, reqwest::StatusCode::OK, "config: {config}");

            // WHEN Docker is paused and an HTTP health request waits on Docker
            h.pause_dind().await;
            let client = h.http.clone();
            let url = format!("{}/api/health", h.base_url);
            let request = tokio::spawn(async move {
                let response = client.get(url).send().await?;
                let status = response.status();
                let body = response.json::<Value>().await?;
                Ok::<_, reqwest::Error>((status, body))
            });
            sleep(Duration::from_millis(300)).await;
            assert!(
                !request.is_finished(),
                "health request should remain in flight while its Docker dependency is paused"
            );

            h.signal_backend(signal).await;
            let fresh_client = reqwest::Client::builder()
                .timeout(Duration::from_millis(400))
                .pool_max_idle_per_host(0)
                .build()
                .expect("build fresh shutdown probe client");
            let config_url = format!("{}/api/config", h.base_url);
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut consecutive_refusals = 0;
            loop {
                assert!(
                    !request.is_finished(),
                    "active health request must remain pending until DinD resumes"
                );
                match fresh_client.get(&config_url).send().await {
                    Ok(response) if response.status().is_success() => {
                        consecutive_refusals = 0;
                    }
                    Ok(_) | Err(_) => consecutive_refusals += 1,
                }
                if consecutive_refusals >= 3 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "backend did not stop accepting new HTTP requests after {signal}"
                );
                sleep(Duration::from_millis(50)).await;
            }
            h.unpause_dind().await;

            // THEN the accepted request completes and the backend exits successfully
            let (status, body) = timeout(Duration::from_secs(10), request)
                .await
                .expect("active health request must drain before timeout")
                .expect("health request task must join")
                .expect("health request must receive an HTTP response");
            assert_eq!(status, reqwest::StatusCode::OK, "health: {body}");
            assert_eq!(body["status"], "healthy", "health: {body}");
            assert_eq!(body["docker"], true, "health: {body}");

            let exit_code = h.wait_backend_exit(Duration::from_secs(10)).await;
            assert_eq!(exit_code, 0, "backend exit code after {signal}");
        })
    })
    .await;
}

// GIVEN a health request waiting on a paused private daemon, WHEN SIGTERM arrives,
// THEN the request drains and the real backend exits successfully.
#[tokio::test]
async fn given_health_request_when_sigterm_then_request_drains_and_backend_exits_cleanly() {
    assert_signal_drains_active_health_request("SIGTERM").await;
}

// GIVEN a health request waiting on a paused private daemon, WHEN SIGINT arrives,
// THEN the request drains and the real backend exits successfully.
#[tokio::test]
async fn given_health_request_when_sigint_then_request_drains_and_backend_exits_cleanly() {
    assert_signal_drains_active_health_request("SIGINT").await;
}
