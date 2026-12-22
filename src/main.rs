// the default limit of 128 is too low for songbird's driver types
#![recursion_limit = "256"]

mod api;
mod audio;
mod config;
mod log;
mod lyrics;
mod memory;
mod metrics;
mod player;
mod session;
mod source;
mod track;
mod voice;

use std::{
    io::Write,
    sync::{Arc, Mutex, MutexGuard},
};

use config::Config;

/// A poisoned lock only means something panicked elsewhere, the data is still usable.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn main() {
    memory::set_up();
    if std::env::args().nth(1).as_deref() == Some(audio::worker::ARGUMENT) {
        audio::worker::main();
    }
    serve();
}

#[tokio::main]
async fn serve() {
    let config = match Config::from_env(|key| std::env::var(key).ok()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("jade: {message}");
            std::process::exit(2);
        }
    };
    let no_color = std::env::var("NO_COLOR").ok();
    let colour = log::wants_colour(config.log_color.as_deref(), no_color.as_deref());
    // Not `print!`, which panics when nobody reads stdout.
    let _ = std::io::stdout().write_all(log::banner(colour).as_bytes());
    log::init(&config.log_level, colour);

    let address = config.address;
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%address, %error, "cannot listen");
            std::process::exit(1);
        }
    };
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), %address, pid = std::process::id(), cores, "jade is listening");

    audio::ffmpeg::set_path(config.ffmpeg_path.clone());
    let ytdlp = source::ytdlp::YtDlp::new(config.ytdlp_path.clone(), config.ytdlp_cookies.clone());
    let youtube = Arc::new(source::youtube::YouTube::new().with_fallback(ytdlp));
    tokio::spawn({
        let youtube = youtube.clone();
        async move { youtube.warm_up().await }
    });
    let mut sources: Vec<Arc<dyn source::Source>> = vec![youtube];
    let spotify = config.spotify_token_url.clone().map(|url| Arc::new(source::spotify::Spotify::new(url)));
    match &spotify {
        Some(spotify) => sources.push(spotify.clone()),
        None => tracing::warn!("JADE_SPOTIFY_TOKEN_URL is not set; Spotify links and searches will find nothing"),
    }
    let apple = Arc::new(source::applemusic::AppleMusic::new());
    let soundcloud = Arc::new(source::soundcloud::SoundCloud::new());
    sources.push(apple.clone());
    sources.push(soundcloud.clone());
    sources.push(Arc::new(source::deezer::Deezer::new()));
    sources.push(Arc::new(source::tidal::Tidal::new()));
    // last, so it only gets links nobody else wants
    if config.http {
        sources.push(Arc::new(source::http::Http::new(true)));
    }
    // Get the tokens now so the first search is fast
    tokio::spawn(async move {
        if let Some(spotify) = spotify {
            spotify.warm_up().await;
        }
    });
    tokio::spawn({
        let apple = apple.clone();
        async move { apple.warm_up().await }
    });
    tokio::spawn(async move { soundcloud.warm_up().await });

    let sources = source::Sources::new(sources);
    let stats_every = config.stats_interval.map_or("off".to_string(), |every| format!("{}s", every.as_secs()));
    tracing::info!(sources = %sources.names().join(" "), log_level = config.log_level, stats_every, "sources ready");
    let stats_interval = config.stats_interval;
    let state = Arc::new(api::AppState::with_sources(config, sources, apple));
    metrics::watch(state.clone(), stats_interval);
    memory::watch(state.clone());
    let app = api::router(state).into_make_service_with_connect_info::<api::guard::Login>();
    if let Err(error) = axum::serve(api::guard::Guarded::new(listener), app).with_graceful_shutdown(shutdown()).await {
        tracing::error!(%error, "server stopped");
    }
}

/// Ctrl-C or SIGTERM.
async fn shutdown() {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => drop(term.recv().await),
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
    tracing::info!("shutting down");
}
