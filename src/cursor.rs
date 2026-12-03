//! Client-side cursor: capture the cursor *image* (not its position) with
//! ext-image-copy-capture and send it to the RDP client as a pointer shape.
//! The client then draws the cursor itself at its local mouse position, so
//! pointer movement feels instant regardless of network latency.

use std::time::{Duration, Instant};

use ironrdp_server::{DisplayUpdate, RGBAPointer};
use wayland_client::protocol::wl_shm;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use crate::wayland::{BufferSpec, ShmBuffer, State, alloc_shm};

/// Largest pointer the plain RDP "new pointer" update may carry.
const MAX_POINTER_SIZE: u32 = 96;
/// Don't re-capture the cursor image more often than this.
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);

#[derive(PartialEq, Eq, Clone, Copy)]
enum FrameStatus {
    Pending,
    Ready,
    Failed,
}

pub struct Cursor {
    _cursor_session: ExtImageCopyCaptureCursorSessionV1,
    session: ExtImageCopyCaptureSessionV1,
    size: (u32, u32),
    /// Formats announced since the last `done` (event order varies by compositor).
    pending_formats: Vec<wl_shm::Format>,
    formats: Vec<wl_shm::Format>,
    constraints_changed: bool,
    buffer: Option<ShmBuffer>,
    frame: Option<(ExtImageCopyCaptureFrameV1, FrameStatus)>,
    last_frame: Instant,
    failures: u32,
    hotspot: (i32, i32),
    /// Last image, straight-alpha BGRA, top-down.
    pixels: Option<(u32, u32, Vec<u8>)>,
    /// Shape or hotspot changed since it was last sent.
    pub dirty: bool,
    pub stopped: bool,
}

impl Cursor {
    pub fn new(cursor_session: ExtImageCopyCaptureCursorSessionV1, session: ExtImageCopyCaptureSessionV1) -> Self {
        Self {
            _cursor_session: cursor_session,
            session,
            size: (0, 0),
            pending_formats: Vec::new(),
            formats: Vec::new(),
            constraints_changed: false,
            buffer: None,
            frame: None,
            last_frame: Instant::now() - MIN_FRAME_INTERVAL,
            failures: 0,
            hotspot: (0, 0),
            pixels: None,
            dirty: false,
            stopped: false,
        }
    }

    /// The pointer update to send to the client for the current shape.
    pub fn update(&self) -> DisplayUpdate {
        if self.stopped {
            // Capture unavailable: let the client draw its own arrow.
            return DisplayUpdate::DefaultPointer;
        }
        match &self.pixels {
            Some((w, h, px)) => DisplayUpdate::RGBAPointer(to_rdp_pointer(*w, *h, px, self.hotspot)),
            None => DisplayUpdate::HidePointer,
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.dirty = true;
        if let Some((frame, _)) = self.frame.take() {
            frame.destroy();
        }
    }

    /// Drives the capture state machine. Call after every event dispatch.
    pub fn pump(&mut self, shm: &wl_shm::WlShm, qh: &QueueHandle<State>) {
        if self.stopped {
            return;
        }

        if self.constraints_changed {
            self.constraints_changed = false;
            if let Some((frame, _)) = self.frame.take() {
                frame.destroy();
            }
            self.buffer = None;
            let (w, h) = self.size;
            if w == 0 || h == 0 {
                // Cursor hidden (e.g. a game grabbed the pointer).
                if self.pixels.take().is_some() {
                    self.dirty = true;
                }
                return;
            }
            let format = [wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888]
                .into_iter()
                .find(|f| self.formats.contains(f));
            let Some(format) = format else {
                tracing::warn!(formats = ?self.formats, "cursor capture offers no ARGB8888 shm format; client cursor disabled");
                self.stop();
                return;
            };
            let spec = BufferSpec { format, width: w, height: h, stride: w * 4 };
            match alloc_shm(shm, spec, "omarchy-rdp-cursor", qh) {
                Ok(b) => self.buffer = Some(b),
                Err(e) => {
                    tracing::warn!("allocating cursor buffer: {e:#}");
                    self.stop();
                    return;
                }
            }
        }

        match self.frame.as_ref().map(|(_, s)| *s) {
            Some(FrameStatus::Ready) => {
                let (frame, _) = self.frame.take().unwrap();
                frame.destroy();
                self.failures = 0;
                if let Some(buf) = &self.buffer {
                    let (w, h) = (buf.spec.width, buf.spec.height);
                    let opaque = buf.spec.format == wl_shm::Format::Xrgb8888;
                    let px = unpremultiply(&buf.map[..(w * h * 4) as usize], opaque);
                    // Hyprland 0.56 completes cursor captures into shm buffers
                    // without drawing anything (all transparent or all black).
                    // A uniform image can't be a real cursor: fall back.
                    if px.as_chunks::<4>().0.windows(2).all(|p| p[0] == p[1]) {
                        tracing::warn!(
                            "compositor returned a blank cursor image; clients will draw their own arrow \
                             (set overlay_cursor = true to see the real cursor shape, with network lag)"
                        );
                        self.stop();
                        return;
                    }
                    if self.pixels.as_ref().is_none_or(|(pw, ph, old)| (*pw, *ph) != (w, h) || *old != px) {
                        tracing::debug!(w, h, hotspot = ?self.hotspot, "cursor shape changed");
                        self.pixels = Some((w, h, px));
                        self.dirty = true;
                    }
                }
            }
            Some(FrameStatus::Failed) => {
                let (frame, _) = self.frame.take().unwrap();
                frame.destroy();
                self.failures += 1;
                if self.failures > 20 {
                    tracing::warn!("cursor capture keeps failing; client cursor disabled");
                    self.stop();
                    return;
                }
            }
            Some(FrameStatus::Pending) | None => {}
        }

        // Keep one capture in flight; the compositor completes it when the
        // cursor image next changes.
        if self.frame.is_none()
            && let Some(buf) = &self.buffer
            && self.last_frame.elapsed() >= MIN_FRAME_INTERVAL
        {
            let frame = self.session.create_frame(qh, ());
            frame.attach_buffer(&buf.buffer);
            frame.damage_buffer(0, 0, buf.spec.width as i32, buf.spec.height as i32);
            frame.capture();
            self.frame = Some((frame, FrameStatus::Pending));
            self.last_frame = Instant::now();
        }
    }
}

/// wl_shm ARGB8888 is premultiplied B,G,R,A in memory; RDP wants straight alpha.
fn unpremultiply(src: &[u8], opaque: bool) -> Vec<u8> {
    let mut out = src.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        if opaque {
            px[3] = 255;
            continue;
        }
        let a = u32::from(px[3]);
        if a == 0 {
            px[..3].fill(0);
        } else if a < 255 {
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    out
}

/// Builds the RDP 32-bpp pointer: straight-alpha BGRA rows stored bottom-up,
/// clipped to the largest size a plain pointer update may carry.
pub fn to_rdp_pointer(width: u32, height: u32, bgra: &[u8], hotspot: (i32, i32)) -> RGBAPointer {
    let w = width.min(MAX_POINTER_SIZE);
    let h = height.min(MAX_POINTER_SIZE);
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in (0..h).rev() {
        let start = (y * width * 4) as usize;
        data.extend_from_slice(&bgra[start..start + (w * 4) as usize]);
    }
    let clamp = |v: i32, max: u32| v.clamp(0, max.saturating_sub(1) as i32) as u16;
    RGBAPointer {
        cache_index: 0,
        width: w as u16,
        height: h as u16,
        hot_x: clamp(hotspot.0, w),
        hot_y: clamp(hotspot.1, h),
        data,
    }
}

// ---------------------------------------------------------------------------
// Event handling
// ---------------------------------------------------------------------------

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(cursor) = state.cursor.as_mut() else { return };
        if let ext_image_copy_capture_cursor_session_v1::Event::Hotspot { x, y } = event
            && cursor.hotspot != (x, y)
        {
            cursor.hotspot = (x, y);
            cursor.dirty |= cursor.pixels.is_some();
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let Some(cursor) = state.cursor.as_mut() else { return };
        match event {
            Event::BufferSize { width, height } => cursor.size = (width, height),
            Event::ShmFormat { format: WEnum::Value(f) } => cursor.pending_formats.push(f),
            Event::Done => {
                cursor.formats = std::mem::take(&mut cursor.pending_formats);
                tracing::debug!(size = ?cursor.size, formats = ?cursor.formats, "cursor capture constraints");
                cursor.constraints_changed = true;
            }
            Event::Stopped => {
                tracing::info!("cursor capture session stopped");
                cursor.stopped = true;
                cursor.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let Some(cursor) = state.cursor.as_mut() else { return };
        let Some((frame, status)) = cursor.frame.as_mut() else { return };
        if frame != proxy {
            return;
        }
        match event {
            Event::Ready => *status = FrameStatus::Ready,
            Event::Failed { reason } => {
                tracing::debug!(?reason, "cursor frame failed");
                *status = FrameStatus::Failed;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::pointer::{DecodedPointer, PointerBitmapTarget};
    use ironrdp_pdu::pointer::{ColorPointerAttribute, Point16, PointerAttribute};

    /// Round-trips a pointer through IronRDP's *client-side* decoder to prove the
    /// row order, channel order and alpha handling are what clients expect.
    #[test]
    fn pointer_round_trips_through_client_decoder() {
        let (w, h) = (3u32, 2u32);
        // Distinct pixels, straight alpha, B,G,R,A top-down.
        let bgra: Vec<u8> = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 255, 255, //
            70, 80, 90, 255, 100, 110, 120, 255, 255, 0, 0, 255,
        ];
        let p = to_rdp_pointer(w, h, &bgra, (1, 1));
        let attr = PointerAttribute {
            xor_bpp: 32,
            color_pointer: ColorPointerAttribute {
                cache_index: 0,
                hot_spot: Point16 { x: p.hot_x, y: p.hot_y },
                width: p.width,
                height: p.height,
                xor_mask: &p.data,
                and_mask: &[],
            },
        };
        let decoded = DecodedPointer::decode_pointer_attribute(&attr, PointerBitmapTarget::Accelerated).unwrap();
        // Decoder output is RGBA, top-down.
        let expected: Vec<u8> = bgra.chunks(4).flat_map(|c| [c[2], c[1], c[0], c[3]]).collect();
        assert_eq!(decoded.bitmap_data, expected);
        assert_eq!((decoded.hotspot_x, decoded.hotspot_y), (1, 1));
    }

    #[test]
    fn unpremultiply_restores_color() {
        // 50% alpha white, premultiplied → straight white.
        assert_eq!(unpremultiply(&[128, 128, 128, 128], false), vec![255, 255, 255, 128]);
        assert_eq!(unpremultiply(&[0, 0, 0, 0], false), vec![0, 0, 0, 0]);
        assert_eq!(unpremultiply(&[1, 2, 3, 0], true), vec![1, 2, 3, 255]);
    }
}
