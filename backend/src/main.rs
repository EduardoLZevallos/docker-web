use std::{future::Future, io};

use actix_cors::Cors;
use actix_web::{App, HttpServer, http, middleware::Logger, web};
use docker_web::{api, config::Config, docker::DockerClient, logs::LogStreamState};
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

    let bind_address = config.bind_address.clone();
    info!("Starting server on {}", bind_address);

    let shutdown_token = CancellationToken::new();
    let log_stream_state = web::Data::new(LogStreamState::new(shutdown_token.clone()));
    let http_shutdown = shutdown_signal()?;
    let shutdown_with_stream_cancel = async move {
        http_shutdown.await;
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
            .app_data(web::Data::new(config.clone()))
            .app_data(log_stream_state.clone())
            .wrap(Logger::default())
            .service(web::scope("/api").configure(api::configure_routes))
    })
    .shutdown_signal(shutdown_with_stream_cancel)
    .bind(&bind_address)?
    .run();

    server.await
}
