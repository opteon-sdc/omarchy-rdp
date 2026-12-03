//! Audio: desktop sound to the client over RDPSND.
//!
//! While a client is connected, a "Remote desktop" output is added to
//! PipeWire (a `pw-record` stream acting as a sink) and made the default, so
//! apps play to the client instead of the local speakers, the way RDP
//! normally works. The previous default output is restored on disconnect.
//! With `audio_play_locally`, the default output's monitor is captured
//! instead and sound plays in both places.
//!
//! Sound is sent as IMA ADPCM (4:1) when the client supports it, else as PCM.

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use tokio::sync::mpsc::UnboundedSender;

use crate::adpcm;

/// PipeWire node name of the "Remote desktop" output.
const SINK_NAME: &str = "omarchy-rdp";
const CHANNELS: u16 = 2;
/// Audio per PCM wave.
const PCM_CHUNK_MS: u32 = 40;
/// ADPCM blocks per wave (~42 ms at 48 kHz).
const ADPCM_BLOCKS_PER_WAVE: usize = 2;

#[derive(Clone, Copy, Debug)]
pub struct AudioConfig {
    pub play_locally: bool,
    pub lossless: bool,
}

fn pcm(rate: u32) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: CHANNELS,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * u32::from(CHANNELS) * 2,
        n_block_align: CHANNELS * 2,
        bits_per_sample: 16,
        data: None,
    }
}

fn ima_adpcm(rate: u32) -> AudioFormat {
    let spb = adpcm::samples_per_block(adpcm::BLOCK_ALIGN, CHANNELS);
    AudioFormat {
        format: WaveFormat::DVI_ADPCM,
        n_channels: CHANNELS,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * u32::from(adpcm::BLOCK_ALIGN) / u32::from(spb),
        n_block_align: adpcm::BLOCK_ALIGN,
        bits_per_sample: 4,
        data: Some(spb.to_le_bytes().to_vec()),
    }
}

/// Offered formats, most preferred first.
fn formats(lossless: bool) -> Vec<AudioFormat> {
    let compressed = [ima_adpcm(48000), ima_adpcm(44100)];
    let raw = [pcm(48000), pcm(44100)];
    if lossless { raw.into_iter().chain(compressed).collect() } else { compressed.into_iter().chain(raw).collect() }
}

type Sender = Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>;
/// The running capture, tagged with the connection that owns it.
type Slot = Arc<Mutex<Option<(u64, Running)>>>;

/// Registered with IronRDP; builds one handler per connection.
pub struct Audio {
    config: AudioConfig,
    sender: Sender,
    running: Slot,
    next_session: Mutex<u64>,
}

impl Audio {
    pub fn new(config: AudioConfig) -> Self {
        Self { config, sender: Arc::default(), running: Arc::default(), next_session: Mutex::new(0) }
    }

    /// Stops capturing and restores the default output (on shutdown).
    pub fn shutdown_handle(&self) -> impl FnOnce() + use<> {
        let running = Arc::clone(&self.running);
        move || drop(running.lock().unwrap().take())
    }
}

impl ServerEventSender for Audio {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl SoundServerFactory for Audio {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        let mut n = self.next_session.lock().unwrap();
        *n += 1;
        Box::new(Handler {
            session: *n,
            formats: formats(self.config.lossless),
            config: self.config,
            sender: Arc::clone(&self.sender),
            running: Arc::clone(&self.running),
        })
    }
}

struct Handler {
    session: u64,
    formats: Vec<AudioFormat>,
    config: AudioConfig,
    sender: Sender,
    running: Slot,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handler").field("session", &self.session).finish_non_exhaustive()
    }
}

impl RdpsndServerHandler for Handler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let Some(tx) = self.sender.lock().unwrap().clone() else {
            return Err(Box::new(std::io::Error::other("no event channel")));
        };
        let f = format.format();
        tracing::info!(
            "audio: {} at {} Hz",
            if f.format == WaveFormat::PCM { "PCM" } else { "IMA ADPCM" },
            f.n_samples_per_sec
        );
        let mut slot = self.running.lock().unwrap();
        slot.take(); // a previous connection's, if still around
        match Running::start(f, self.config, tx) {
            Ok(r) => {
                *slot = Some((self.session, r));
                Ok(())
            }
            Err(e) => {
                tracing::warn!("audio unavailable: {e:#}");
                Err(Box::new(std::io::Error::other(format!("{e:#}"))))
            }
        }
    }

    fn stop(&mut self) {
        let mut slot = self.running.lock().unwrap();
        if slot.as_ref().is_some_and(|(s, _)| *s == self.session) {
            slot.take();
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `pw-record` feeding the client, and the default output to restore.
struct Running {
    child: Child,
    previous_default: Arc<Mutex<Option<String>>>,
}

impl Running {
    fn start(format: &AudioFormat, config: AudioConfig, tx: UnboundedSender<ServerEvent>) -> Result<Self> {
        let rate = format.n_samples_per_sec;
        let mut cmd = Command::new("pw-record");
        cmd.args(["--raw", "--format", "s16", "--latency", "20ms"])
            .args(["--rate", &rate.to_string(), "--channels", &CHANNELS.to_string()]);
        if config.play_locally {
            cmd.args(["-P", "{ stream.capture.sink=true node.name=omarchy-rdp-capture node.description=\"Remote desktop capture\" }"]);
        } else {
            cmd.args(["-P", &format!("{{ media.class=Audio/Sink node.name={SINK_NAME} node.description=\"Remote desktop\" }}")]);
        }
        let mut child = cmd
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting pw-record (PipeWire)")?;
        let mut stdout = child.stdout.take().context("no pw-record output")?;

        let previous_default = Arc::new(Mutex::new(None));
        let prev = Arc::clone(&previous_default);
        let adpcm = (format.format != WaveFormat::PCM).then(|| adpcm::Encoder::new(CHANNELS, format.n_block_align));
        let play_locally = config.play_locally;
        std::thread::Builder::new().name("audio".into()).spawn(move || {
            if !play_locally {
                make_default(&prev);
            }
            let frames = match &adpcm {
                Some(enc) => enc.frames_per_block() * ADPCM_BLOCKS_PER_WAVE,
                None => (rate * PCM_CHUNK_MS / 1000) as usize,
            };
            stream(&mut stdout, frames, adpcm, &tx);
        })?;
        Ok(Self { child, previous_default })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Hand the apps back to the previous output before ours disappears.
        if let Some(prev) = self.previous_default.lock().unwrap().take()
            && default_sink().as_deref() == Some(SINK_NAME)
        {
            pactl(&["set-default-sink", &prev]);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        tracing::info!("audio: stopped");
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn default_sink() -> Option<String> {
    pactl(&["get-default-sink"]).filter(|s| !s.is_empty())
}

/// Makes our output the default once PipeWire has it, remembering the old one.
fn make_default(prev: &Mutex<Option<String>>) {
    let old = default_sink().filter(|s| s != SINK_NAME);
    for _ in 0..40 {
        let ours = pactl(&["list", "short", "sinks"])
            .is_some_and(|l| l.lines().any(|line| line.split('\t').nth(1) == Some(SINK_NAME)));
        if ours {
            *prev.lock().unwrap() = old;
            if pactl(&["set-default-sink", SINK_NAME]).is_none() {
                tracing::warn!("audio: could not make the remote output the default");
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    tracing::warn!("audio: the remote output did not appear in PipeWire");
}

/// Reads PCM from `pw-record` and sends it as waves until it stops.
fn stream(stdout: &mut impl std::io::Read, frames: usize, mut adpcm: Option<adpcm::Encoder>, tx: &UnboundedSender<ServerEvent>) {
    let mut buf = vec![0u8; frames * usize::from(CHANNELS) * 2];
    let mut samples = Vec::new();
    let start = Instant::now();
    while stdout.read_exact(&mut buf).is_ok() {
        if buf.iter().all(|&b| b == 0) {
            continue; // silence: nothing to send
        }
        let data = match &mut adpcm {
            None => buf.clone(),
            Some(enc) => {
                samples.clear();
                samples.extend(buf.as_chunks::<2>().0.iter().map(|&b| i16::from_le_bytes(b)));
                let mut out = Vec::with_capacity(usize::from(adpcm::BLOCK_ALIGN) * ADPCM_BLOCKS_PER_WAVE);
                for block in samples.chunks_exact(enc.frames_per_block() * usize::from(CHANNELS)) {
                    enc.encode_block(block, &mut out);
                }
                out
            }
        };
        let ts = (start.elapsed().as_millis() & 0xFFFF_FFFF) as u32;
        if tx.send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(data, ts))).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_format_describes_its_blocks() {
        let f = ima_adpcm(48000);
        assert_eq!(f.data.as_deref(), Some(&1017u16.to_le_bytes()[..]));
        assert_eq!(f.n_avg_bytes_per_sec, 48330);
        assert_eq!(formats(true)[0].format, WaveFormat::PCM);
        assert_eq!(formats(false)[0].format, WaveFormat::DVI_ADPCM);
    }
}
