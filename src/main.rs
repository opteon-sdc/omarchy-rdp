//! omarchy-rdp: an RDP server for Omarchy (Hyprland), built on IronRDP.

mod adpcm;
mod audio;
mod clipboard;
mod clipconv;
mod config;
mod cursor;
mod display;
mod gfx;
mod h264;
mod net;
mod input;
mod scale;
mod status;
mod tls;
mod view;
mod wayland;

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use ironrdp_pdu::rdp::capability_sets::{
    BitmapCodecs, Codec, CodecProperty, NsCodec, server_codecs_capabilities,
};
use ironrdp_server::{Credentials, RdpServer};
use tokio::net::TcpSocket;

use crate::config::{Config, StoredCredentials};

#[derive(Parser)]
#[command(name = "omarchy-rdp", version, about = "Remote desktop (RDP) server for Omarchy / Hyprland")]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the RDP server (default).
    Serve,
    /// Set the username and password RDP clients log in with.
    SetPassword {
        /// Username clients will enter (defaults to your login name).
        #[arg(long)]
        user: Option<String>,
    },
    /// List monitors that can be shared.
    Outputs {
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show connection details: address, user and certificate fingerprint.
    Info,
    /// Print the server's state as JSON: service, connected client, config, addresses.
    Status,
    /// Change a setting in config.toml, e.g. `omarchy-rdp config audio false`.
    Config {
        /// Setting name as in config.toml (`keyboard.layout` for the keyboard table).
        key: String,
        /// New value.
        value: String,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,ironrdp=warn,sspi=warn".into()),
        )
        .init();

    let command = Cli::parse().command.unwrap_or(Cmd::Serve);
    if !matches!(command, Cmd::Serve) {
        // CLI commands: exit quietly when piped into `head`/`grep -q` instead of
        // panicking on EPIPE. (Not for the server: there SIGPIPE must stay
        // ignored so a vanished client can't kill the process.)
        // SAFETY: called before any threads are spawned.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }

    match command {
        Cmd::Serve => serve(),
        Cmd::SetPassword { user } => set_password(user),
        Cmd::Outputs { json } => {
            let outputs = wayland::list_outputs()?;
            if json {
                let list: Vec<_> = outputs
                    .iter()
                    .map(|o| serde_json::json!({"name": o.name, "description": o.description, "width": o.width, "height": o.height}))
                    .collect();
                println!("{}", serde_json::Value::Array(list));
                return Ok(());
            }
            for o in outputs {
                println!("{:<12} {}x{}  {}", o.name, o.width, o.height, o.description);
            }
            Ok(())
        }
        Cmd::Info => info(),
        Cmd::Status => status::print_status(),
        Cmd::Config { key, value } => {
            let mut cfg = Config::load()?;
            cfg.set(&key, &value)?;
            cfg.save()
        }
    }
}

fn set_password(user: Option<String>) -> Result<()> {
    let username = match user {
        Some(u) => u,
        None => std::env::var("USER").context("$USER not set; pass --user")?,
    };
    let password = rpassword::prompt_password(format!("New RDP password for {username}: "))?;
    if password.chars().count() < 12 {
        bail!("use at least 12 characters; this server may be reachable from the internet");
    }
    if rpassword::prompt_password("Repeat password: ")? != password {
        bail!("passwords do not match");
    }
    StoredCredentials { username: username.clone(), password }.save()?;
    println!("Saved credentials for {username} to {}", StoredCredentials::path().display());
    println!("Restart the server to apply: systemctl --user restart omarchy-rdp");
    Ok(())
}

fn info() -> Result<()> {
    let cfg = Config::load()?;
    println!("Config:      {}", Config::path().display());
    println!("Listen:      {}:{}", cfg.bind_address, cfg.port);
    println!("Output:      {}", if cfg.output.is_empty() { "(first)" } else { &cfg.output });
    match StoredCredentials::load()? {
        Some(c) => println!("User:        {}", c.username),
        None => println!("User:        (none — run `omarchy-rdp set-password`)"),
    }
    match tls::current_fingerprint()? {
        Some(fp) => println!("Certificate: SHA-256 {fp}"),
        None => println!("Certificate: (generated on first start)"),
    }
    Ok(())
}

/// Codecs offered to clients for plain (non-EGFX) screen updates.
///
/// IronRDP's defaults are RemoteFX only. Microsoft's macOS client (Windows App)
/// advertises NSCodec and nothing else, so without it the session falls back
/// to raw, uncompressed pixels: huge bandwidth, and that client then leaves
/// regions of the screen stale.
fn bitmap_codecs() -> Result<BitmapCodecs> {
    let mut codecs = server_codecs_capabilities(&[]).map_err(anyhow::Error::msg)?;
    codecs.0.push(Codec {
        id: 0,
        property: CodecProperty::NsCodec(NsCodec {
            is_dynamic_fidelity_allowed: true,
            is_subsampling_allowed: true,
            color_loss_level: 3,
        }),
    });
    Ok(codecs)
}

fn serve() -> Result<()> {
    let cfg = Config::load()?;
    let creds = StoredCredentials::load()?
        .context("no login configured; run `omarchy-rdp set-password` first")?;
    let identity = tls::load_or_create()?;

    let ip: IpAddr = cfg
        .bind_address
        .parse()
        .with_context(|| format!("invalid bind_address {:?}", cfg.bind_address))?;
    let addr = SocketAddr::new(ip, cfg.port);

    let gfx = gfx::Gfx::new(gfx::GfxConfig { h264: cfg.h264, bitrate_kbps: cfg.h264_bitrate, fps: cfg.fps });
    let wl = wayland::start(&cfg.output, cfg.fps, cfg.overlay_cursor, gfx.clone())?;
    let input = input::Input::new(&wl, &cfg.keyboard)?;
    let (w, h) = wl.view.lock().unwrap().output;
    let display = display::Display { view: wl.view.clone(), commands: wl.commands.clone(), input: input.clone() };

    tracing::info!("sharing output {} ({w}x{h})", wl.output_name);
    tracing::info!("listening on {addr} (NLA required, user {:?})", creds.username);
    tracing::info!("certificate SHA-256 {}", identity.fingerprint);

    let clipboard = if cfg.clipboard {
        match clipboard::Clipboard::start() {
            Ok(c) => Some(Box::new(c) as Box<dyn ironrdp_server::CliprdrServerFactory>),
            Err(e) => {
                tracing::warn!("clipboard sharing unavailable: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let audio = cfg.audio.then(|| {
        audio::Audio::new(audio::AudioConfig { play_locally: cfg.audio_play_locally, lossless: cfg.audio_lossless })
    });
    let stop_audio = audio.as_ref().map(|a| a.shutdown_handle());

    let mut server = RdpServer::builder()
        .with_addr(addr)
        .with_hybrid(identity.acceptor, identity.pub_key)
        .with_input_handler(input)
        .with_display_handler(display)
        .with_bitmap_codecs(bitmap_codecs()?)
        .with_gfx_factory(Some(Box::new(gfx)))
        .with_cliprdr_factory(clipboard)
        .with_sound_factory(audio.map(|a| Box::new(a) as Box<dyn ironrdp_server::SoundServerFactory>))
        .build();
    server.set_credentials(Some(Credentials {
        username: creds.username,
        password: creds.password,
        domain: None,
    }));

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    status::started(&cfg, &wl.output_name);
    let result = rt.block_on(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r = accept_loop(&mut server, addr) => r,
            _ = tokio::signal::ctrl_c() => Ok(()),
            _ = term.recv() => Ok(()),
        }
    });
    tracing::info!("shutting down");
    status::stopped();
    // Give the default audio output back even if a client is still connected.
    if let Some(stop) = stop_audio {
        stop();
    }
    result
}

async fn accept_loop(server: &mut RdpServer, addr: SocketAddr) -> Result<()> {
    // Our own accept loop (instead of RdpServer::run) so each socket can be
    // tuned for low latency before IronRDP takes it over.
    let socket = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    socket.set_reuseaddr(true)?;
    socket.bind(addr).with_context(|| format!("binding {addr}"))?;
    let listener = socket.listen(8)?;

    loop {
        let (stream, peer) = listener.accept().await?;
        if let Err(e) = net::tune_for_latency(&stream) {
            tracing::warn!("could not tune socket for {peer}: {e:#}");
        }
        tracing::info!("connection from {peer}");
        status::connecting(&peer.to_string());
        match server.run_connection(stream).await {
            Ok(()) => tracing::info!("{peer} disconnected"),
            Err(e) => tracing::warn!("{peer}: connection ended: {e:#}"),
        }
        status::disconnected();
    }
}
