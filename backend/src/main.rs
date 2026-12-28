use std::{future::Future, io};

use actix_cors::Cors;
use actix_web::{App, HttpServer, http, middleware::Logger, web};
use docker_web::{
    alerts::{self, AlertStore},
    api,
    auth::{self, Sessions},
    config::Config,
    docker::DockerClient,
    logs::LogStreamState,
};
use log::info;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    Ok(async move {
        tokio::select! {
            _ = sigterm.recv() => info!("SIGTERM received; draining HTTP requests..."),
            _ = sigint.recv() => info!("SIGINT received; draining HTTP requests..."),
        }
    })
}

#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
        info!("Ctrl-C received; draining HTTP requests...");
    })
}

#[cfg(not(any(unix, windows)))]
fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send> {
    Ok(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => info!("Ctrl-C received; draining HTTP requests..."),
            Err(error) => log::error!("Ctrl-C listener failed: {error}"),
        }
    })
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    dotenvy::dotenv().ok();

    env_logger::init();

    info!("Starting Docker Web API server...");

    let config = Config::load("config/config.yaml").unwrap_or_else(|e| {
        log::error!("Failed to load configuration: {}", e);
        std::process::exit(1);
    });
    info!(
        "Loaded configuration: bind address = {}",
        config.bind_address
    );

    let docker_client = DockerClient::new(&config).map_err(|e| {
        log::error!("Failed to create Docker client during startup: {}", e);
        std::io::Error::other(e.to_string())
    })?;
    info!("Docker client initialized successfully");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    docker_client.start_event_watcher_with_shutdown(shutdown_rx.clone());
    let alert_store = AlertStore::for_engine(docker_client.default_engine_id().to_owned());
    alerts::start_reconciler(
        docker_client.clone(),
        alert_store.clone(),
        shutdown_rx.clone(),
    );

    let bind_address = config.bind_address.clone();
    let sessions = Sessions::default();
    info!("Starting server on {}", bind_address);

    let shutdown_token = CancellationToken::new();
    let log_stream_state = web::Data::new(LogStreamState::new(shutdown_token.clone()));
    let shutdown_signal = shutdown_signal()?;
    let shutdown_tx = shutdown_tx.clone();
    let shutdown_with_events = async move {
        shutdown_signal.await;
        let _ = shutdown_tx.send(true);
        shutdown_token.cancel();
    };
    // This custom hook handles SIGTERM and SIGINT; SIGQUIT remains OS-default.
    let server = HttpServer::new(move || {
        let cors = Cors::default()
            .allowed_origin("http://localhost:5173")
            .allowed_methods(vec!["GET", "POST"])
            .allowed_headers(vec![http::header::AUTHORIZATION, http::header::ACCEPT])
            .allowed_header(http::header::CONTENT_TYPE)
            .max_age(3600);

        App::new()
            .wrap(cors)
            .app_data(web::Data::new(docker_client.clone()))
            .app_data(web::Data::new(alert_store.clone()))
            .app_data(web::Data::new(config.clone()))
            .app_data(log_stream_state.clone())
            .app_data(web::Data::new(sessions.clone()))
            .app_data(web::Data::new(shutdown_rx.clone()))
            .wrap(Logger::default())
            .service(
                web::scope("/api")
                    .route("/auth/status", web::get().to(auth::status))
                    .service(
                        web::resource("/auth/login")
                            .app_data(
                                web::JsonConfig::default()
                                    .limit(docker_web::config::LOGIN_REQUEST_MAX_BYTES),
                            )
                            .route(web::post().to(auth::login)),
                    )
                    .route("/auth/logout", web::post().to(auth::logout))
                    .wrap(actix_web::middleware::from_fn(auth::require_session))
                    .configure(api::configure_routes),
            )
    })
    .shutdown_signal(shutdown_with_events)
    .bind(&bind_address)?
    .run();

    server.await
}
