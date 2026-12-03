//! omarchy-rdp: an RDP server for Omarchy (Hyprland), built on IronRDP.

mod config;
mod display;
mod input;
mod tls;
mod wayland;

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use ironrdp_server::{Credentials, RdpServer};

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
    Outputs,
    /// Show connection details: address, user and certificate fingerprint.
    Info,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,ironrdp=warn,sspi=warn".into()),
        )
        .init();

    match Cli::parse().command.unwrap_or(Cmd::Serve) {
        Cmd::Serve => serve(),
        Cmd::SetPassword { user } => set_password(user),
        Cmd::Outputs => {
            for o in wayland::list_outputs()? {
                println!("{:<12} {}x{}  {}", o.name, o.width, o.height, o.description);
            }
            Ok(())
        }
        Cmd::Info => info(),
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

    let wl = wayland::start(&cfg.output, cfg.fps, cfg.overlay_cursor)?;
    let input = input::Input::new(&wl, &cfg.keyboard)?;
    let (w, h) = *wl.size.lock().unwrap();
    let display = display::Display { size: wl.size.clone(), commands: wl.commands.clone(), input: input.clone() };

    tracing::info!("sharing output {} ({w}x{h})", wl.output_name);
    tracing::info!("listening on {addr} (NLA required, user {:?})", creds.username);
    tracing::info!("certificate SHA-256 {}", identity.fingerprint);

    let mut server = RdpServer::builder()
        .with_addr(addr)
        .with_hybrid(identity.acceptor, identity.pub_key)
        .with_input_handler(input)
        .with_display_handler(display)
        .build();
    server.set_credentials(Some(Credentials {
        username: creds.username,
        password: creds.password,
        domain: None,
    }));

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        tokio::select! {
            r = server.run() => r,
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutting down");
                Ok(())
            }
        }
    })
}
