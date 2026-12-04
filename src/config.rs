//! Configuration and credential storage under `~/.config/omarchy-rdp/`.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".config")
        });
    base.join("omarchy-rdp")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// TCP port to listen on.
    pub port: u16,
    /// Address to bind to. Use your Tailscale/WireGuard address to keep the
    /// server off the public internet, or "0.0.0.0" / "::" for all interfaces.
    pub bind_address: String,
    /// Wayland output (monitor) to share, e.g. "DP-2". Empty = first output.
    pub output: String,
    /// Maximum capture rate in frames per second.
    pub fps: u32,
    /// Draw the cursor into the video stream instead of letting the client draw
    /// it. Only useful if the client-side cursor misbehaves: it adds a full
    /// network round-trip of lag to every mouse movement.
    pub overlay_cursor: bool,
    /// Send large screen changes as H.264 to clients that support it (much
    /// less bandwidth). Small changes, and everything once the screen is
    /// still, are sent losslessly either way.
    pub h264: bool,
    /// H.264 target bitrate in kbit/s.
    pub h264_bitrate: u32,
    /// Share the clipboard (text and images) with the client.
    pub clipboard: bool,
    /// Play desktop sound on the client.
    pub audio: bool,
    /// Also keep playing it on this machine's speakers while a client is connected.
    pub audio_play_locally: bool,
    /// Send uncompressed audio (about 1.5 Mbit/s) instead of IMA ADPCM (about 400 kbit/s).
    pub audio_lossless: bool,
    pub keyboard: KeyboardConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyboardConfig {
    /// XKB layout, e.g. "us" or "us,de". Empty = read from Hyprland's input:kb_layout.
    pub layout: String,
    pub variant: String,
    pub options: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 3389,
            bind_address: "0.0.0.0".into(),
            output: String::new(),
            fps: 30,
            overlay_cursor: false,
            h264: true,
            h264_bitrate: 8000,
            clipboard: true,
            audio: true,
            audio_play_locally: false,
            audio_lossless: false,
            keyboard: KeyboardConfig::default(),
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Self::default();
                cfg.save()?;
                Ok(cfg)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Changes one setting by its name in config.toml (`keyboard.layout` for
    /// the keyboard table), checking the value the same way the server would.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        fn boolean(v: &str) -> Result<bool> {
            match v {
                "true" | "on" | "yes" | "1" => Ok(true),
                "false" | "off" | "no" | "0" => Ok(false),
                _ => bail!("expected true or false, got {v:?}"),
            }
        }
        fn number<T: std::str::FromStr + PartialOrd + std::fmt::Display>(v: &str, lo: T, hi: T) -> Result<T> {
            match v.parse::<T>() {
                Ok(n) if n >= lo && n <= hi => Ok(n),
                _ => bail!("expected a number from {lo} to {hi}, got {v:?}"),
            }
        }
        fn text(v: &str) -> Result<String> {
            if v.len() > 128 || v.chars().any(|c| c.is_control()) {
                bail!("value too long or contains control characters");
            }
            Ok(v.to_owned())
        }
        match key {
            "port" => self.port = number(value, 1, 65535)?,
            "bind_address" => {
                value
                    .parse::<std::net::IpAddr>()
                    .with_context(|| format!("{value:?} is not an IP address"))?;
                self.bind_address = value.to_owned();
            }
            "output" => self.output = text(value)?,
            "fps" => self.fps = number(value, 1, 120)?,
            "overlay_cursor" => self.overlay_cursor = boolean(value)?,
            "h264" => self.h264 = boolean(value)?,
            "h264_bitrate" => self.h264_bitrate = number(value, 250, 100_000)?,
            "clipboard" => self.clipboard = boolean(value)?,
            "audio" => self.audio = boolean(value)?,
            "audio_play_locally" => self.audio_play_locally = boolean(value)?,
            "audio_lossless" => self.audio_lossless = boolean(value)?,
            "keyboard.layout" => self.keyboard.layout = text(value)?,
            "keyboard.variant" => self.keyboard.variant = text(value)?,
            "keyboard.options" => self.keyboard.options = text(value)?,
            _ => bail!("unknown setting {key:?}"),
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(config_dir())?;
        let text = format!(
            "# omarchy-rdp configuration. Restart the service after editing:\n\
             #   systemctl --user restart omarchy-rdp\n\n{}",
            toml::to_string_pretty(self)?
        );
        fs::write(Self::path(), text)?;
        Ok(())
    }
}

/// Login credentials for RDP clients. NLA (CredSSP/NTLM) needs the plaintext
/// password on the server side, so this file is kept at mode 0600.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredCredentials {
    pub username: String,
    pub password: String,
}

impl StoredCredentials {
    pub fn path() -> PathBuf {
        config_dir().join("credentials.toml")
    }

    pub fn load() -> Result<Option<Self>> {
        let path = Self::path();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mode = fs::metadata(&path)?.permissions().mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} is readable by other users (mode {:o}); run: chmod 600 {}",
                path.display(),
                mode & 0o777,
                path.display()
            );
        }
        let creds: Self = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if creds.username.is_empty() || creds.password.is_empty() {
            bail!("{} has an empty username or password", path.display());
        }
        Ok(Some(creds))
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(config_dir())?;
        let path = Self::path();
        let tmp = path.with_extension("toml.tmp");
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(toml::to_string(self)?.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}
