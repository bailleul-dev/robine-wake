//! Robine Wake 2 device daemon.
//!
//! Phase 1: the alarm API prototype ported from the v1 repository
//! (`experimental/robine-wake-rs`). See `doc/specs`.

mod air_play;
mod ambience;
mod audio;
mod auth;
mod bluetooth_audio;
mod breathing;
mod cli;
mod clock;
mod event_log;
mod events;
#[cfg(test)]
mod evening_tests;
mod guide_light;
mod health;
mod host;
mod http;
mod lora;
mod mcp;
mod mdns;
mod meditation_dsp;
mod night_radio;
mod pi;
mod port;
mod rain_dsp;
mod sounds;
mod sx1276;
mod speaker;
mod v1file;
mod watchdog;

use std::path::PathBuf;
use std::sync::Arc;

use audio::{AlsaConfig, AlsaOutput, AudioSink};
use clock::Clock;
use events::EventStream;
use host::{Host, HostConfig};
use http::App;
use mdns::MdnsResponder;
use sounds::Sounds;

/// Defaults resolve against the crate directory, never against the Elixir
/// application's data file, so running the prototype cannot clobber it.
fn setting(name: &str, default: &str) -> PathBuf {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(default),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = std::env::var("ROBINE_RS_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(4000);

    // If invoked with a CLI subcommand (OPS-001.2, OPS-002), run it synchronously.
    if args.len() > 1 && args[1] != "daemon" && args[1] != "run" {
        if let Err(code) = cli::run(&args, port) {
            std::process::exit(code);
        }
        return;
    }

    run_daemon(port);
}

/// `:target` of the v1 application (`rpi3`), or `host` off the device.
fn target() -> &'static str {
    match std::env::var("ROBINE_TARGET").as_deref() {
        Ok("rpi3") => "rpi3",
        Ok("rpi0") => "rpi0",
        _ => "host",
    }
}

/// `music_receivers`: AirPlay, then Bluetooth, each disabled unless its
/// `ROBINE_*_ENABLED` flag is set (the Pi's env.board, as v1's target.exs).
fn music_receivers() -> Vec<Arc<dyn audio::MusicReceiver>> {
    let airplay = air_play::AirPlay::start(
        air_play::AirPlayConfig::from_env(),
        Box::new(|| !host::ipv4_addresses().is_empty()),
    );
    let bluetooth = bluetooth_audio::BluetoothAudio::start(bluetooth_audio::BluetoothAudioConfig::from_env(
        Box::new(|| AlsaConfig::from_env().device),
    ));
    vec![Arc::new(airplay), Arc::new(bluetooth)]
}

#[tokio::main]
async fn run_daemon(port: u16) {
    let data = setting("ROBINE_RS_DATA", "data/robine_wake_rs.json");
    let web_dir = setting("ROBINE_RS_WEB", "../../../../priv/web");
    let sounds_dir = setting("ROBINE_RS_SOUNDS", "../../../../priv/sounds");
    let custom_sounds_dir = setting("ROBINE_RS_CUSTOM_SOUNDS", "/data/sounds");

    let sounds = Arc::new(Sounds::with_custom(&sounds_dir, &custom_sounds_dir));
    let clock = Arc::new(Clock::for_target(target()));
    if let Err(e) = sounds.ensure_default() {
        eprintln!("warning: cannot write the default alarm sound: {e}");
    }
    // ROBINE_AUDIO=alsa drives the speaker; otherwise commands are only recorded.
    let audio = match std::env::var("ROBINE_AUDIO").as_deref() {
        Ok("alsa") => {
            let config = AlsaConfig::from_env();
            eprintln!("  audio  alsa {} ({})", config.device, config.control);
            AudioSink::new().with_output(AlsaOutput::new(config, sounds.clone()))
        }
        _ => AudioSink::new(),
    };
    let audio = Arc::new(audio.with_receivers(music_receivers()));
    tokio::spawn(audio.clone().restore_music_level_at_boot());
    let host = Host::new(
        HostConfig {
            data: data.clone(),
            http_port: port,
            version: env!("CARGO_PKG_VERSION"),
            target: target(),
        },
        clock,
        EventStream::new(),
        sounds,
        audio,
        guide_light::GuideLight::from_env(),
    );
    host::start_ticker(host.clone());
    lora::start_from_env(&host);
    tokio::spawn(host::run_audio(host.clone()));

    let app = Arc::new(App {
        host,
        web_dir: web_dir.clone(),
        csrf_token: http::csrf_token(),
        mcp_limiter: mcp::RateLimiter::default(),
        mcp_allowed_origins: std::env::var("ROBINE_MCP_ALLOWED_ORIGINS")
            .map(|origins| origins.split(',').map(|origin| origin.trim().to_string()).filter(|o| !o.is_empty()).collect())
            .unwrap_or_default(),
    });

    eprintln!("robine-wake {}", env!("CARGO_PKG_VERSION"));
    eprintln!("  data   {}", data.display());
    eprintln!(
        "  web    {}{}",
        web_dir.display(),
        if web_dir.join("index.html").is_file() {
            ""
        } else {
            "  (missing web bundle)"
        }
    );
    eprintln!("  sounds {}", sounds_dir.display());
    eprintln!("  http   http://127.0.0.1:{port}");

    // Announce robine-wake.local via mDNS (PLT-003.1).
    let ssh_port: u16 = std::env::var("SSH_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(22);
    let _mdns = MdnsResponder::start(port, ssh_port).ok();

    // Feed /dev/watchdog if present (PLT-004.4).
    watchdog::Watchdog::start();

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .unwrap_or_else(|error| panic!("cannot bind port {port}: {error}"));
    let host = app.host.clone();
    axum::serve(
        listener,
        http::router(app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        // NightRadio.terminate/2: never leave the radios blocked behind us.
        host.shutdown();
        // Open SSE streams never end on their own.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            std::process::exit(0);
        });
    })
    .await
    .expect("http server");
}
