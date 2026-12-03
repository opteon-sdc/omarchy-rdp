//! Graphics pipeline (EGFX, MS-RDPEGFX) output.
//!
//! Modern clients, and Microsoft's in particular, draw the desktop through the
//! graphics pipeline: a dynamic channel carrying surfaces, framed updates
//! (StartFrame/EndFrame) and frame acknowledgements. Their older "surface bits"
//! path is less well maintained: the macOS Windows App silently drops some of
//! those updates, which leaves stale bands on screen.
//!
//! When a client opens the pipeline, the capture thread sends frames here
//! instead of through IronRDP's legacy encoder: changed 64×64 tiles, encoded
//! with ClearCodec (lossless, mandatory for every EGFX client), with the
//! client's frame acknowledgements as flow control.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use ironrdp_egfx::pdu::{
    CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV107Flags,
    CapabilitySet,
};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer, MixedTilePayload};
use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use ironrdp_graphics::zgfx::CompressionMode;
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_server::tokio::sync::mpsc::UnboundedSender;
use ironrdp_server::{
    EgfxServerMessage, GfxDvcBridge, GfxServerFactory, GfxServerHandle, ServerEvent, ServerEventSender,
};
use ironrdp_svc::ChannelFlags;

/// Tile size for change detection.
const TILE: usize = 64;
/// Changed tiles next to each other are merged into one update, up to this
/// many, to keep per-update overhead low without making single PDUs huge.
const MAX_MERGE: usize = 4;
/// Frames the client may have unacknowledged before we hold back.
const MAX_FRAMES_IN_FLIGHT: u32 = 2;

/// One connection's pipeline.
struct Session {
    id: u64,
    handle: GfxServerHandle,
    ready: Arc<AtomicBool>,
}

#[derive(Default)]
struct Shared {
    sender: Option<UnboundedSender<ServerEvent>>,
    session: Option<Session>,
    next_id: u64,
}

/// Shared between IronRDP (which opens the channel per connection) and the
/// capture thread (which sends frames).
#[derive(Clone, Default)]
pub struct Gfx(Arc<Mutex<Shared>>);

impl ServerEventSender for Gfx {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.0.lock().unwrap().sender = Some(sender);
    }
}

impl GfxServerFactory for Gfx {
    fn build_gfx_handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        // Only used if `build_server_with_handle` returns None, which it never does.
        Box::new(Handler { ready: Arc::new(AtomicBool::new(false)) })
    }

    fn build_server_with_handle(&self) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let ready = Arc::new(AtomicBool::new(false));
        let handler = Handler { ready: Arc::clone(&ready) };
        // No ZGFX compression: IronRDP's compressor slows down as its history
        // fills (hundreds of ms per frame, then seconds). ClearCodec already
        // run-length encodes; H.264 is the real bandwidth answer.
        let server = GraphicsPipelineServer::with_compression(Box::new(handler), CompressionMode::Never);
        let handle: GfxServerHandle = Arc::new(Mutex::new(server));

        let mut shared = self.0.lock().unwrap();
        shared.next_id += 1;
        let id = shared.next_id;
        shared.session = Some(Session { id, handle: Arc::clone(&handle), ready });
        Some((GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

impl Gfx {
    /// The current connection's pipeline, once the client has negotiated it.
    fn active(&self) -> Option<(u64, GfxServerHandle, UnboundedSender<ServerEvent>)> {
        let shared = self.0.lock().unwrap();
        let s = shared.session.as_ref()?;
        if !s.ready.load(Ordering::Acquire) {
            return None;
        }
        Some((s.id, Arc::clone(&s.handle), shared.sender.clone()?))
    }
}

/// Callbacks from the pipeline. Runs with the pipeline's mutex held, so it
/// must not touch `Shared` (the capture thread locks them the other way round).
struct Handler {
    ready: Arc<AtomicBool>,
}

impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        tracing::debug!("client graphics pipeline capabilities: {pdu:?}");
    }

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        tracing::info!("graphics pipeline ready ({negotiated:?})");
        self.ready.store(true, Ordering::Release);
    }

    fn on_close(&mut self) {
        tracing::info!("graphics pipeline closed");
        self.ready.store(false, Ordering::Release);
    }

    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        // No H.264 yet: tell the client not to expect it.
        vec![
            CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_DISABLED },
            CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE | CapabilitiesV10Flags::AVC_DISABLED },
            CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE },
            CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
        ]
    }

    fn max_frames_in_flight(&self) -> u32 {
        MAX_FRAMES_IN_FLIGHT
    }
}

/// Outcome of offering a frame to the pipeline.
pub enum Sent {
    /// No pipeline on this connection (yet): use the legacy path.
    NoPipeline,
    /// The client is behind on acknowledgements; try again later.
    Busy,
    /// Queued (possibly nothing, if the picture didn't change).
    Done,
}

/// Per-client sending state, owned by the capture thread.
pub struct GfxStream {
    session: u64,
    surface: u16,
    size: (u16, u16),
    /// What the client's surface shows now.
    shown: Option<Vec<u8>>,
    clear: ClearCodecEncoder,
    epoch: std::time::Instant,
}

impl Gfx {
    /// Sends `frame` (`size`, tightly packed BGRX) to the current client over
    /// the graphics pipeline, creating or resizing its surface as needed.
    pub fn send(&self, stream: &mut Option<GfxStream>, frame: &[u8], size: (u16, u16)) -> Result<Sent> {
        let Some((id, handle, sender)) = self.active() else {
            *stream = None;
            return Ok(Sent::NoPipeline);
        };
        let mut server = handle.lock().unwrap();

        // (Re)create the surface for a new session or a new desktop size.
        if stream.as_ref().is_none_or(|s| s.session != id || s.size != size) {
            if stream.take().is_some_and(|old| old.session == id) {
                tracing::info!("graphics pipeline: desktop resized to {}x{}", size.0, size.1);
            }
            // ResetGraphics (with the one monitor clients insist on), which
            // also drops any previous surface.
            let monitor = Monitor {
                left: 0,
                top: 0,
                right: i32::from(size.0) - 1,
                bottom: i32::from(size.1) - 1,
                flags: MonitorFlags::PRIMARY,
            };
            server.resize_with_monitors(size.0, size.1, vec![monitor]);
            let surface = server.create_surface(size.0, size.1).context("could not create a surface")?;
            server.map_surface_to_output(surface, 0, 0);
            *stream = Some(GfxStream {
                session: id,
                surface,
                size,
                shown: None,
                clear: ClearCodecEncoder::new(),
                epoch: std::time::Instant::now(),
            });
        }
        let s = stream.as_mut().unwrap();

        if server.should_backpressure() {
            flush(&mut server, &sender)?;
            return Ok(Sent::Busy);
        }

        let tiles = s.changed_tiles(frame);
        if !tiles.is_empty() {
            if tracing::enabled!(tracing::Level::DEBUG) {
                let bytes: usize = tiles
                    .iter()
                    .map(|t| match t {
                        MixedTilePayload::ClearCodec { bitmap_data, .. } => bitmap_data.len(),
                        _ => 0,
                    })
                    .sum();
                tracing::debug!("gfx frame: {} updates, {bytes} bytes encoded", tiles.len());
            }
            let ts = u32::try_from(s.epoch.elapsed().as_millis() % u128::from(u32::MAX)).unwrap_or(0);
            if server.send_mixed_frame(s.surface, tiles, ts).is_none() {
                return Ok(Sent::Busy);
            }
            s.shown = Some(frame.to_vec());
        }
        flush(&mut server, &sender)?;
        Ok(Sent::Done)
    }
}

/// Hands the pipeline's queued PDUs to IronRDP's connection loop.
fn flush(server: &mut GraphicsPipelineServer, sender: &UnboundedSender<ServerEvent>) -> Result<()> {
    if !server.has_pending_output() {
        return Ok(());
    }
    let channel = server.channel_id().context("graphics pipeline has no channel")?;
    let messages = ironrdp_dvc::encode_dvc_messages(channel, server.drain_output(), ChannelFlags::SHOW_PROTOCOL)
        .map_err(|e| anyhow::anyhow!("encoding graphics pipeline messages: {e}"))?;
    sender
        .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }))
        .map_err(|_| anyhow::anyhow!("connection is gone"))
}

impl GfxStream {
    /// ClearCodec-encoded updates for every 64×64 tile that differs from what
    /// the client shows (all of them for the first frame).
    fn changed_tiles(&mut self, frame: &[u8]) -> Vec<MixedTilePayload> {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        let row = w * 4;
        let mut out = Vec::new();
        let mut pixels = Vec::new();

        for ty in (0..h).step_by(TILE) {
            let th = TILE.min(h - ty);
            let dirty: Vec<bool> = (0..w)
                .step_by(TILE)
                .map(|tx| {
                    let Some(shown) = &self.shown else { return true };
                    let tw = TILE.min(w - tx);
                    (ty..ty + th).any(|y| {
                        let a = y * row + tx * 4;
                        frame[a..a + tw * 4] != shown[a..a + tw * 4]
                    })
                })
                .collect();

            let mut i = 0;
            while i < dirty.len() {
                if !dirty[i] {
                    i += 1;
                    continue;
                }
                let mut j = i + 1;
                while j < dirty.len() && dirty[j] && j - i < MAX_MERGE {
                    j += 1;
                }
                let (x0, x1) = (i * TILE, (j * TILE).min(w));
                pixels.clear();
                for y in ty..ty + th {
                    pixels.extend_from_slice(&frame[y * row + x0 * 4..y * row + x1 * 4]);
                }
                // Sizes fit in u16: they come from a u16 desktop size.
                let (rw, rh) = ((x1 - x0) as u16, th as u16);
                out.push(MixedTilePayload::ClearCodec {
                    destination: ExclusiveRectangle {
                        left: x0 as u16,
                        top: ty as u16,
                        right: x1 as u16,
                        bottom: (ty + th) as u16,
                    },
                    bitmap_data: self.clear.encode(&pixels, rw, rh),
                });
                i = j;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::clearcodec::ClearCodecDecoder;

    /// Every changed tile decodes (with an independent decoder, as a client
    /// would) back to exactly the pixels of the new frame.
    #[test]
    fn tiles_round_trip() {
        let (w, h) = (300u16, 150u16);
        let mut frame: Vec<u8> = (0..usize::from(w) * usize::from(h))
            .flat_map(|i| {
                let v = (i as u32).wrapping_mul(2_654_435_761);
                [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, 0xff]
            })
            .collect();
        let mut s = GfxStream {
            session: 1,
            surface: 0,
            size: (w, h),
            shown: None,
            clear: ClearCodecEncoder::new(),
            epoch: std::time::Instant::now(),
        };
        let mut dec = ClearCodecDecoder::new();
        let mut client = vec![0u8; frame.len()];

        for round in 0..3 {
            if round > 0 {
                // Change a small patch (plus a flat area, to exercise runs).
                for y in 70..90 {
                    for x in 100..230 {
                        let o = (y * usize::from(w) + x) * 4;
                        frame[o..o + 4].copy_from_slice(&[round, 50, 60, 0xff]);
                    }
                }
            }
            let tiles = s.changed_tiles(&frame);
            assert!(!tiles.is_empty());
            for t in tiles {
                let MixedTilePayload::ClearCodec { destination: d, bitmap_data } = t else { panic!() };
                let (tw, th) = (d.right - d.left, d.bottom - d.top);
                let px = dec.decode(&bitmap_data, tw, th).expect("decodes");
                for y in 0..usize::from(th) {
                    let dst = ((usize::from(d.top) + y) * usize::from(w) + usize::from(d.left)) * 4;
                    let src = y * usize::from(tw) * 4;
                    for x in 0..usize::from(tw) {
                        // Compare colour only; ClearCodec carries no alpha.
                        client[dst + x * 4..dst + x * 4 + 3].copy_from_slice(&px[src + x * 4..src + x * 4 + 3]);
                        client[dst + x * 4 + 3] = 0xff;
                    }
                }
            }
            s.shown = Some(frame.clone());
            assert!(client == frame, "client picture differs after round {round}");
        }
    }
}
