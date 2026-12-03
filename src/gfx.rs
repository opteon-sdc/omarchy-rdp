//! Graphics pipeline (EGFX, MS-RDPEGFX) output.
//!
//! Modern clients, and Microsoft's in particular, draw the desktop through the
//! graphics pipeline: a dynamic channel carrying surfaces, framed updates
//! (StartFrame/EndFrame) and frame acknowledgements. Their older "surface bits"
//! path is less well maintained: the macOS Windows App silently drops some of
//! those updates, which leaves stale bands on screen.
//!
//! When a client opens the pipeline, the capture thread sends frames here
//! instead of through IronRDP's legacy encoder, with the client's frame
//! acknowledgements as flow control:
//!
//! * **Large changes** (scrolling, switching windows, video) go out as H.264
//!   (AVC420), if the client decodes it: a fraction of the bandwidth.
//! * **Small changes** (typing, a blinking cursor) go out as ClearCodec, which
//!   is lossless and mandatory for every EGFX client.
//! * **Refinement:** once the screen stops changing, areas last sent as H.264
//!   are re-sent losslessly a few tiles at a time, so text ends up pixel-exact.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use ironrdp_egfx::pdu::{
    Avc420Region, CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags,
    CapabilitiesV107Flags, CapabilitySet, CapabilityVersion, RawCapabilitySet,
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

use crate::h264::{H264, surface_size};

/// Tile size for change detection.
const TILE: usize = 64;
/// Changed tiles next to each other are merged into one ClearCodec update, up
/// to this many, to keep per-update overhead low without huge single PDUs.
const MAX_MERGE: usize = 4;
/// Changes up to this many tiles go out losslessly; bigger ones as H.264.
const SMALL_CHANGE_TILES: usize = 8;
/// Tiles refined losslessly per frame while the screen is still: bounds the
/// burst (≈ 64 KiB–1 MiB) so it never delays input feedback for long.
const REFINE_TILES: usize = 24;
/// Frames the client may have unacknowledged before we hold back.
const MAX_FRAMES_IN_FLIGHT: u32 = 2;
/// AVC420 region metadata (informational for the client).
const AVC_QP: u8 = 22;
const AVC_QUALITY: u8 = 100;

#[derive(Clone, Copy, Debug)]
pub struct GfxConfig {
    /// Use H.264 for large changes when the client supports it.
    pub h264: bool,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

/// One connection's pipeline.
struct Session {
    id: u64,
    handle: GfxServerHandle,
    ready: Arc<AtomicBool>,
    /// The client accepted H.264 (AVC420).
    avc: Arc<AtomicBool>,
}

struct Shared {
    config: GfxConfig,
    sender: Option<UnboundedSender<ServerEvent>>,
    session: Option<Session>,
    next_id: u64,
}

/// Shared between IronRDP (which opens the channel per connection) and the
/// capture thread (which sends frames).
#[derive(Clone)]
pub struct Gfx(Arc<Mutex<Shared>>);

impl Gfx {
    pub fn new(config: GfxConfig) -> Self {
        Self(Arc::new(Mutex::new(Shared { config, sender: None, session: None, next_id: 0 })))
    }
}

impl ServerEventSender for Gfx {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.0.lock().unwrap().sender = Some(sender);
    }
}

impl GfxServerFactory for Gfx {
    fn build_gfx_handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        // Only used if `build_server_with_handle` returns None, which it never does.
        Box::new(Handler::new(false, Arc::default(), Arc::default()))
    }

    fn build_server_with_handle(&self) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let mut shared = self.0.lock().unwrap();
        let (ready, avc) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let handler = Handler::new(shared.config.h264, Arc::clone(&ready), Arc::clone(&avc));
        // No ZGFX compression: IronRDP's compressor slows down as its history
        // fills (hundreds of ms per frame, then seconds).
        let server = GraphicsPipelineServer::with_compression(Box::new(handler), CompressionMode::Never);
        let handle: GfxServerHandle = Arc::new(Mutex::new(server));

        shared.next_id += 1;
        let id = shared.next_id;
        shared.session = Some(Session { id, handle: Arc::clone(&handle), ready, avc });
        Some((GfxDvcBridge::new(Arc::clone(&handle)), handle))
    }
}

/// What the capture thread needs to send on the current connection.
struct Active {
    id: u64,
    handle: GfxServerHandle,
    sender: UnboundedSender<ServerEvent>,
    avc: bool,
    config: GfxConfig,
}

impl Gfx {
    /// The current connection's pipeline, once the client has negotiated it.
    fn active(&self) -> Option<Active> {
        let shared = self.0.lock().unwrap();
        let s = shared.session.as_ref()?;
        if !s.ready.load(Ordering::Acquire) {
            return None;
        }
        Some(Active {
            id: s.id,
            handle: Arc::clone(&s.handle),
            sender: shared.sender.clone()?,
            avc: s.avc.load(Ordering::Acquire),
            config: shared.config,
        })
    }
}

/// Callbacks from the pipeline. Runs with the pipeline's mutex held, so it
/// must not touch `Shared` (the capture thread locks them the other way round).
struct Handler {
    h264: bool,
    ready: Arc<AtomicBool>,
    avc: Arc<AtomicBool>,
    advertised: Vec<RawCapabilitySet>,
}

impl Handler {
    fn new(h264: bool, ready: Arc<AtomicBool>, avc: Arc<AtomicBool>) -> Self {
        Self { h264, ready, avc, advertised: Vec::new() }
    }
}

/// Whether the client's own capability set for `version` allows AVC420.
/// (IronRDP intersects flags when negotiating, which loses the client's
/// "AVC disabled" bit, so this looks at what the client actually sent.)
fn client_allows_avc(advertised: &[RawCapabilitySet], version: CapabilityVersion) -> bool {
    let Some(raw) = advertised.iter().find(|c| c.version == version) else { return false };
    let flags = raw.data.get(..4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    match version {
        CapabilityVersion::V8 => false,
        CapabilityVersion::V8_1 => flags & CapabilitiesV81Flags::AVC420_ENABLED.bits() != 0,
        CapabilityVersion::V10_1 => true,
        // V10 and later: the AVC_DISABLED bit (0x20) is the same in every version.
        _ => flags & CapabilitiesV10Flags::AVC_DISABLED.bits() == 0,
    }
}

impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        tracing::debug!("client graphics pipeline capabilities: {pdu:?}");
        self.advertised = pdu.0.clone();
    }

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        let avc = self.h264 && client_allows_avc(&self.advertised, negotiated.version());
        tracing::info!(
            "graphics pipeline ready ({negotiated:?}), {}",
            if avc { "H.264 for large changes" } else { "lossless only" }
        );
        self.avc.store(avc, Ordering::Release);
        self.ready.store(true, Ordering::Release);
    }

    fn on_close(&mut self) {
        tracing::info!("graphics pipeline closed");
        self.ready.store(false, Ordering::Release);
    }

    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        if self.h264 {
            vec![
                CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE },
                CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE },
                CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED },
                CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
            ]
        } else {
            vec![
                CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE | CapabilitiesV107Flags::AVC_DISABLED },
                CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE | CapabilitiesV10Flags::AVC_DISABLED },
                CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE },
                CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
            ]
        }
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

/// Outcome of a refinement step.
#[derive(PartialEq, Eq)]
pub enum Refine {
    /// Everything on screen is pixel-exact (or there is no pipeline).
    Settled,
    /// More to do: call again on the next tick.
    Pending,
}

/// Per-client sending state, owned by the capture thread.
pub struct GfxStream {
    session: u64,
    surface: u16,
    size: (u16, u16),
    /// What the client's surface shows now (up to H.264 loss).
    shown: Option<Vec<u8>>,
    /// Tiles whose last update was lossy (H.264).
    lossy: Vec<bool>,
    clear: ClearCodecEncoder,
    h264: Option<H264>,
    epoch: std::time::Instant,
}

impl Gfx {
    /// Sends `frame` (`size`, tightly packed BGRX) to the current client over
    /// the graphics pipeline, creating or resizing its surface as needed.
    pub fn send(&self, stream: &mut Option<GfxStream>, frame: &[u8], size: (u16, u16)) -> Result<Sent> {
        let Some(a) = self.active() else {
            *stream = None;
            return Ok(Sent::NoPipeline);
        };
        let mut server = a.handle.lock().unwrap();
        prepare(&mut server, stream, &a, size)?;
        let s = stream.as_mut().unwrap();

        if server.should_backpressure() {
            flush(&mut server, &a.sender)?;
            return Ok(Sent::Busy);
        }

        let dirty = s.dirty_tiles(frame);
        let count = dirty.iter().filter(|&&d| d).count();
        if count > 0 {
            let ts = s.timestamp();
            let regions = (count > SMALL_CHANGE_TILES && s.h264.is_some()).then(|| s.regions(&dirty));
            if let (Some(regions), Some(enc)) = (regions, s.h264.as_mut()) {
                let bits = enc.encode(frame)?;
                if bits.is_empty() {
                    // Skipped to hold the bitrate: nothing changed on the client.
                    flush(&mut server, &a.sender)?;
                    return Ok(Sent::Busy);
                }
                tracing::debug!("gfx frame: H.264, {count} tiles, {} bytes", bits.len());
                if server.send_avc420_frame(s.surface, bits, &regions, ts).is_none() {
                    // Can't happen after the checks above; if it does, the
                    // encoder is ahead of the client: start over with a keyframe.
                    tracing::warn!("H.264 frame was not queued; restarting the stream");
                    *stream = None;
                    return Ok(Sent::Busy);
                }
                for (l, d) in s.lossy.iter_mut().zip(&dirty) {
                    *l |= d;
                }
            } else {
                let tiles = s.clear_tiles(frame, &dirty);
                tracing::debug!("gfx frame: lossless, {count} tiles, {} bytes", payload_len(&tiles));
                if server.send_mixed_frame(s.surface, tiles, ts).is_none() {
                    return Ok(Sent::Busy);
                }
                for (l, d) in s.lossy.iter_mut().zip(&dirty) {
                    *l &= !d;
                }
            }
            s.shown = Some(frame.to_vec());
        }
        flush(&mut server, &a.sender)?;
        Ok(Sent::Done)
    }

    /// Called while the screen is still: re-sends a batch of tiles that were
    /// last updated with H.264, losslessly.
    pub fn refine(&self, stream: &mut Option<GfxStream>) -> Result<Refine> {
        let Some(s) = stream.as_mut() else { return Ok(Refine::Settled) };
        if !s.lossy.iter().any(|&l| l) {
            return Ok(Refine::Settled);
        }
        let Some(a) = self.active().filter(|a| a.id == s.session) else { return Ok(Refine::Settled) };
        let mut server = a.handle.lock().unwrap();
        if server.should_backpressure() {
            flush(&mut server, &a.sender)?;
            return Ok(Refine::Pending);
        }

        let mut batch = vec![false; s.lossy.len()];
        for i in s.lossy.iter().enumerate().filter(|(_, l)| **l).map(|(i, _)| i).take(REFINE_TILES) {
            batch[i] = true;
        }
        let shown = s.shown.take().context("lossy tiles without a frame")?;
        let tiles = s.clear_tiles(&shown, &batch);
        s.shown = Some(shown);
        tracing::debug!("gfx refine: {} bytes", payload_len(&tiles));
        let ts = s.timestamp();
        if server.send_mixed_frame(s.surface, tiles, ts).is_some() {
            for (l, b) in s.lossy.iter_mut().zip(&batch) {
                *l &= !b;
            }
        }
        flush(&mut server, &a.sender)?;
        Ok(if s.lossy.iter().any(|&l| l) { Refine::Pending } else { Refine::Settled })
    }
}

/// Makes sure the client has a surface of the right size for this session
/// (ResetGraphics, CreateSurface, MapSurfaceToOutput), with a fresh encoder.
fn prepare(server: &mut GraphicsPipelineServer, stream: &mut Option<GfxStream>, a: &Active, size: (u16, u16)) -> Result<()> {
    if stream.as_ref().is_some_and(|s| s.session == a.id && s.size == size) {
        return Ok(());
    }
    if stream.take().is_some_and(|old| old.session == a.id) {
        tracing::info!("graphics pipeline: desktop resized to {}x{}", size.0, size.1);
    }
    // ResetGraphics (with the one monitor clients insist on); this also drops
    // any previous surface.
    let monitor = Monitor {
        left: 0,
        top: 0,
        right: i32::from(size.0) - 1,
        bottom: i32::from(size.1) - 1,
        flags: MonitorFlags::PRIMARY,
    };
    server.resize_with_monitors(size.0, size.1, vec![monitor]);

    // The surface matches the coded H.264 picture (see `surface_size`); only
    // the desktop-sized part is ever shown.
    let avc = a.avc && server.supports_avc420();
    let dims = if avc { surface_size(size) } else { size };
    let surface = server.create_surface(dims.0, dims.1).context("could not create a surface")?;
    server.map_surface_to_output(surface, 0, 0);

    let h264 = if avc {
        match H264::new(size, a.config.fps, a.config.bitrate_kbps) {
            Ok(enc) => Some(enc),
            Err(e) => {
                tracing::warn!("H.264 unavailable, sending lossless only: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let tiles = usize::from(size.0).div_ceil(TILE) * usize::from(size.1).div_ceil(TILE);
    *stream = Some(GfxStream {
        session: a.id,
        surface,
        size,
        shown: None,
        lossy: vec![false; tiles],
        clear: ClearCodecEncoder::new(),
        h264,
        epoch: std::time::Instant::now(),
    });
    Ok(())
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

fn payload_len(tiles: &[MixedTilePayload]) -> usize {
    tiles
        .iter()
        .map(|t| match t {
            MixedTilePayload::ClearCodec { bitmap_data, .. } => bitmap_data.len(),
            _ => 0,
        })
        .sum()
}

impl GfxStream {
    fn timestamp(&self) -> u32 {
        u32::try_from(self.epoch.elapsed().as_millis() % u128::from(u32::MAX)).unwrap_or(0)
    }

    fn cols(&self) -> usize {
        usize::from(self.size.0).div_ceil(TILE)
    }

    /// Which 64×64 tiles differ from what the client shows (row-major; all of
    /// them for the first frame).
    fn dirty_tiles(&self, frame: &[u8]) -> Vec<bool> {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        let row = w * 4;
        let mut out = Vec::with_capacity(self.lossy.len());
        for ty in (0..h).step_by(TILE) {
            let th = TILE.min(h - ty);
            for tx in (0..w).step_by(TILE) {
                let tw = TILE.min(w - tx);
                out.push(self.shown.as_ref().is_none_or(|shown| {
                    (ty..ty + th).any(|y| {
                        let a = y * row + tx * 4;
                        frame[a..a + tw * 4] != shown[a..a + tw * 4]
                    })
                }));
            }
        }
        out
    }

    /// Calls `f(x0, x1, y0, y1)` (pixels, exclusive ends) for each run of
    /// selected tiles in a tile row, merging at most `max` tiles per run.
    fn runs(&self, mask: &[bool], max: usize, mut f: impl FnMut(usize, usize, usize, usize)) {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        let cols = self.cols();
        for (r, row) in mask.chunks(cols).enumerate() {
            let (y0, y1) = (r * TILE, ((r + 1) * TILE).min(h));
            let mut i = 0;
            while i < row.len() {
                if !row[i] {
                    i += 1;
                    continue;
                }
                let mut j = i + 1;
                while j < row.len() && row[j] && j - i < max {
                    j += 1;
                }
                f(i * TILE, (j * TILE).min(w), y0, y1);
                i = j;
            }
        }
    }

    /// The selected tiles as H.264 regions: only these areas of the decoded
    /// picture are copied to the surface, so losslessly refined tiles stay.
    /// Right and bottom are exclusive (MS-RDPEGFX RDPGFX_RECT16); inclusive
    /// values leave a 1 px stale line along every tile edge.
    fn regions(&self, mask: &[bool]) -> Vec<Avc420Region> {
        let mut out = Vec::new();
        // Sizes fit in u16: they come from a u16 desktop size.
        self.runs(mask, usize::MAX, |x0, x1, y0, y1| {
            out.push(Avc420Region {
                left: x0 as u16,
                top: y0 as u16,
                right: x1 as u16,
                bottom: y1 as u16,
                quantization_parameter: AVC_QP,
                quality: AVC_QUALITY,
            });
        });
        out
    }

    /// ClearCodec-encoded updates for the selected tiles of `frame`.
    fn clear_tiles(&mut self, frame: &[u8], mask: &[bool]) -> Vec<MixedTilePayload> {
        let row = usize::from(self.size.0) * 4;
        let mut rects = Vec::new();
        self.runs(mask, MAX_MERGE, |x0, x1, y0, y1| rects.push((x0, x1, y0, y1)));
        let mut pixels = Vec::new();
        rects
            .into_iter()
            .map(|(x0, x1, y0, y1)| {
                pixels.clear();
                for y in y0..y1 {
                    pixels.extend_from_slice(&frame[y * row + x0 * 4..y * row + x1 * 4]);
                }
                MixedTilePayload::ClearCodec {
                    destination: ExclusiveRectangle {
                        left: x0 as u16,
                        top: y0 as u16,
                        right: x1 as u16,
                        bottom: y1 as u16,
                    },
                    bitmap_data: self.clear.encode(&pixels, (x1 - x0) as u16, (y1 - y0) as u16),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::clearcodec::ClearCodecDecoder;

    fn stream(size: (u16, u16)) -> GfxStream {
        let tiles = usize::from(size.0).div_ceil(TILE) * usize::from(size.1).div_ceil(TILE);
        GfxStream {
            session: 1,
            surface: 0,
            size,
            shown: None,
            lossy: vec![false; tiles],
            clear: ClearCodecEncoder::new(),
            h264: None,
            epoch: std::time::Instant::now(),
        }
    }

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
        let mut s = stream((w, h));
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
            let dirty = s.dirty_tiles(&frame);
            let tiles = s.clear_tiles(&frame, &dirty);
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

    #[test]
    fn regions_cover_dirty_tiles_within_the_desktop() {
        // 3 columns (the last one 20 px wide), 2 rows (the last one 6 px high).
        let s = stream((148, 70));
        let mask = [true, true, true, false, true, false];
        let r: Vec<_> = s.regions(&mask).iter().map(|r| (r.left, r.top, r.right, r.bottom)).collect();
        assert_eq!(r, vec![(0, 0, 148, 64), (64, 64, 128, 70)]);
    }

    #[test]
    fn avc_follows_the_clients_own_flags() {
        let raw = |version, flags: u32| RawCapabilitySet { version, data: flags.to_le_bytes().to_vec() };
        // FreeRDP without an H.264 decoder: SMALL_CACHE | AVC_DISABLED.
        let caps = [raw(CapabilityVersion::V10_7, 0x22), raw(CapabilityVersion::V8_1, 0x02)];
        assert!(!client_allows_avc(&caps, CapabilityVersion::V10_7));
        assert!(!client_allows_avc(&caps, CapabilityVersion::V8_1));
        let caps = [raw(CapabilityVersion::V10_7, 0x02), raw(CapabilityVersion::V8_1, 0x12)];
        assert!(client_allows_avc(&caps, CapabilityVersion::V10_7));
        assert!(client_allows_avc(&caps, CapabilityVersion::V8_1));
        assert!(!client_allows_avc(&caps, CapabilityVersion::V10));
    }
}
