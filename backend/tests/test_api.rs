use actix_web::{App, test, web};
use docker_web::{api, config::Config};
use serde_json::Value;

async fn get_config(config: Config) -> Value {
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(config))
            .service(web::scope("/api").route("/config", web::get().to(api::get_config))),
    )
    .await;

    let request = test::TestRequest::get().uri("/api/config").to_request();
    let response = test::call_service(&app, request).await;
    assert!(response.status().is_success());
    let body = test::read_body(response).await;
    serde_json::from_slice(&body).expect("config response must be valid JSON")
}

#[tokio::test]
async fn get_config_with_default_settings_returns_default_values() {
    // GIVEN the default application configuration
    let config = Config::with_defaults();

    // WHEN the config endpoint is requested
    let response = get_config(config).await;

    // THEN the public configuration contains the expected defaults
    assert_eq!(response["demo_mode"], false);
    assert_eq!(response["theme"], "light");
    assert_eq!(response["discovery_interval"], 30);
}

#[tokio::test]
async fn get_config_with_demo_mode_and_dark_theme_returns_configured_values() {
    // GIVEN a non-default demo mode and theme
    let mut config = Config::with_defaults();
    config.demo_mode = true;
    config.frontend_theme = "dark".to_owned();

    // WHEN the config endpoint is requested
    let response = get_config(config).await;

    // THEN those configured values are returned
    assert_eq!(response["demo_mode"], true);
    assert_eq!(response["theme"], "dark");
    assert_eq!(response["discovery_interval"], 30);
}
