//! Hyprland/Wayland side: output discovery, screen capture (wlr-screencopy) and
//! the virtual pointer/keyboard objects used for input injection.
//!
//! All Wayland event dispatch happens on one dedicated thread. Requests on the
//! input objects are sent from the RDP input handler thread; libwayland's
//! proxies are thread-safe for that, we only need to flush afterwards.

use std::num::{NonZeroU16, NonZeroUsize};
use std::os::fd::AsFd as _;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use ironrdp_server::{BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat};
use memmap2::MmapMut;
use tokio::sync::mpsc as tokio_mpsc;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::{self, WlShmPool};
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::backend::WaylandError;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;

use crate::cursor::Cursor;
use crate::gfx::{Gfx, GfxStream, Refine, Sent};
use crate::scale::Scaler;
use crate::view::View;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
    zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};

#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub name: String,
    pub description: String,
    pub width: i32,
    pub height: i32,
}

/// Messages from the RDP side to the capture thread.
pub enum Command {
    /// A client connected: stream frames into this channel until it closes.
    Start(tokio_mpsc::Sender<DisplayUpdate>),
}

/// What the rest of the program gets to talk to the compositor.
pub struct WaylandHandle {
    pub conn: Connection,
    pub pointer: ZwlrVirtualPointerV1,
    pub keyboard: ZwpVirtualKeyboardV1,
    pub output_name: String,
    /// Output size and the connected client's desktop size.
    pub view: Arc<Mutex<View>>,
    pub commands: std_mpsc::Sender<Command>,
}

// ---------------------------------------------------------------------------
// Dispatch state
// ---------------------------------------------------------------------------

struct Output {
    wl: WlOutput,
    name: String,
    description: String,
    width: i32,
    height: i32,
    transform: wl_output::Transform,
}

impl Output {
    /// Size of the output in buffer pixels, after rotation.
    fn pixel_size(&self) -> (i32, i32) {
        use wl_output::Transform as T;
        match self.transform {
            T::_90 | T::_270 | T::Flipped90 | T::Flipped270 => (self.height, self.width),
            _ => (self.width, self.height),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct BufferSpec {
    pub format: wl_shm::Format,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

pub(crate) struct ShmBuffer {
    pub spec: BufferSpec,
    pub buffer: WlBuffer,
    pool: WlShmPool,
    pub map: MmapMut,
}

/// Allocates a wl_shm buffer backed by a memfd that we can read directly.
pub(crate) fn alloc_shm(shm: &WlShm, spec: BufferSpec, name: &str, qh: &QueueHandle<State>) -> Result<ShmBuffer> {
    let size = spec.stride as usize * spec.height as usize;
    let fd = rustix::fs::memfd_create(name, rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, size as u64)?;
    let file = std::fs::File::from(fd);
    // SAFETY: the memfd is shared only with the compositor; we read it after
    // the compositor signals that a copy into it is complete.
    let map = unsafe { MmapMut::map_mut(&file)? };
    let pool = shm.create_pool(file.as_fd(), i32::try_from(size)?, qh, ());
    let buffer = pool.create_buffer(
        0,
        i32::try_from(spec.width)?,
        i32::try_from(spec.height)?,
        i32::try_from(spec.stride)?,
        spec.format,
        qh,
        (),
    );
    Ok(ShmBuffer { spec, buffer, pool, map })
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

#[derive(PartialEq, Eq)]
enum FrameStatus {
    Pending,
    Ready,
    Failed,
}

struct Frame {
    proxy: ZwlrScreencopyFrameV1,
    spec: Option<BufferSpec>,
    with_damage: bool,
    y_invert: bool,
    status: FrameStatus,
}

pub(crate) struct State {
    outputs: Vec<Output>,
    shm: Option<WlShm>,
    buffer: Option<ShmBuffer>,
    frame: Option<Frame>,
    pub(crate) cursor: Option<Cursor>,
}

impl State {
    fn new() -> Self {
        Self { outputs: Vec::new(), shm: None, buffer: None, frame: None, cursor: None }
    }

    /// Makes sure `self.buffer` matches `spec`, reallocating if needed.
    fn ensure_buffer(&mut self, spec: BufferSpec, qh: &QueueHandle<Self>) -> Result<()> {
        if self.buffer.as_ref().is_some_and(|b| b.spec == spec) {
            return Ok(());
        }
        self.buffer = None;
        let shm = self.shm.as_ref().context("no wl_shm")?;
        self.buffer = Some(alloc_shm(shm, spec, "omarchy-rdp-frame", qh)?);
        Ok(())
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlOutput, usize> for State {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, idx: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(out) = state.outputs.get_mut(*idx) else { return };
        match event {
            wl_output::Event::Name { name } => out.name = name,
            wl_output::Event::Description { description } => out.description = description,
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    out.width = width;
                    out.height = height;
                }
            }
            wl_output::Event::Geometry { transform: WEnum::Value(t), .. } => out.transform = t,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let Some(frame) = state.frame.as_mut().filter(|f| &f.proxy == proxy) else { return };
        match event {
            Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                // Several formats may be offered; keep the first one we can use.
                if frame.spec.is_none() && pixel_format(format).is_some() {
                    frame.spec = Some(BufferSpec { format, width, height, stride });
                }
            }
            Event::Flags { flags } => {
                frame.y_invert = matches!(flags, WEnum::Value(f) if f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            Event::BufferDone => {
                let Some(spec) = frame.spec else {
                    tracing::error!("compositor offered no usable shm format for screencopy");
                    frame.status = FrameStatus::Failed;
                    return;
                };
                let with_damage = frame.with_damage;
                if let Err(e) = state.ensure_buffer(spec, qh) {
                    tracing::error!("allocating capture buffer: {e:#}");
                    state.frame.as_mut().unwrap().status = FrameStatus::Failed;
                    return;
                }
                let buffer = &state.buffer.as_ref().unwrap().buffer;
                if with_damage {
                    proxy.copy_with_damage(buffer);
                } else {
                    proxy.copy(buffer);
                }
            }
            Event::Ready { .. } => frame.status = FrameStatus::Ready,
            Event::Failed => frame.status = FrameStatus::Failed,
            _ => {}
        }
    }
}

fn pixel_format(format: wl_shm::Format) -> Option<PixelFormat> {
    // wl_shm formats are little-endian packed words; IronRDP names formats by
    // byte order in memory, so XRGB8888 is stored as B,G,R,X.
    match format {
        wl_shm::Format::Xrgb8888 => Some(PixelFormat::BgrX32),
        wl_shm::Format::Argb8888 => Some(PixelFormat::BgrA32),
        wl_shm::Format::Xbgr8888 => Some(PixelFormat::RgbX32),
        wl_shm::Format::Abgr8888 => Some(PixelFormat::RgbA32),
        _ => None,
    }
}

wayland_client::delegate_noop!(State: ignore WlShm);
wayland_client::delegate_noop!(State: ignore WlShmPool);
wayland_client::delegate_noop!(State: ignore WlBuffer);
wayland_client::delegate_noop!(State: ignore WlSeat);
wayland_client::delegate_noop!(State: ignore WlPointer);
wayland_client::delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(State: ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrScreencopyManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);
wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardV1);

// Silence "unused import" for modules only referenced via delegate_noop.
#[allow(unused_imports)]
use {wl_buffer as _, wl_seat as _, wl_shm_pool as _, zwlr_screencopy_manager_v1 as _,
     zwlr_virtual_pointer_manager_v1 as _, zwlr_virtual_pointer_v1 as _,
     zwp_virtual_keyboard_manager_v1 as _, zwp_virtual_keyboard_v1 as _};

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

struct Session {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    globals: wayland_client::globals::GlobalList,
}

fn connect() -> Result<Session> {
    let conn = Connection::connect_to_env()
        .context("cannot connect to the Wayland compositor (is Hyprland running and WAYLAND_DISPLAY set?)")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::new();

    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let idx = state.outputs.len();
            let wl: WlOutput = globals.registry().bind(global.name, global.version.min(4), &qh, idx);
            state.outputs.push(Output {
                wl,
                name: String::new(),
                description: String::new(),
                width: 0,
                height: 0,
                transform: wl_output::Transform::Normal,
            });
        }
    }
    queue.roundtrip(&mut state)?;
    Ok(Session { conn, queue, state, globals })
}

/// Treats EAGAIN from the Wayland socket as "nothing to do right now".
pub(crate) fn would_block_ok(r: Result<(), WaylandError>) -> Result<(), WaylandError> {
    match r {
        Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
            tracing::debug!("wayland socket busy, retrying");
            Ok(())
        }
        r => r,
    }
}

pub fn list_outputs() -> Result<Vec<OutputInfo>> {
    let session = connect()?;
    Ok(session
        .state
        .outputs
        .iter()
        .map(|o| {
            let (width, height) = o.pixel_size();
            OutputInfo { name: o.name.clone(), description: o.description.clone(), width, height }
        })
        .collect())
}

/// Connects to the compositor, creates the input devices and starts the capture thread.
pub fn start(output: &str, fps: u32, overlay_cursor: bool, gfx: Gfx) -> Result<WaylandHandle> {
    let Session { conn, mut queue, mut state, globals } = connect()?;
    let qh = queue.handle();

    let idx = if output.is_empty() {
        0
    } else {
        state.outputs.iter().position(|o| o.name == output).ok_or_else(|| {
            let names: Vec<_> = state.outputs.iter().map(|o| o.name.as_str()).collect();
            anyhow!("output {output:?} not found; available: {}", names.join(", "))
        })?
    };
    let out = state.outputs.get(idx).context("compositor reports no outputs")?;
    let output_wl = out.wl.clone();
    let output_name = out.name.clone();
    let (w, h) = out.pixel_size();
    let view = Arc::new(Mutex::new(View::new((u16::try_from(w)?, u16::try_from(h)?))));

    let shm: WlShm = globals.bind(&qh, 1..=1, ()).context("compositor lacks wl_shm")?;
    let seat: WlSeat = globals.bind(&qh, 1..=7, ()).context("compositor lacks wl_seat")?;
    let screencopy: ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 3..=3, ())
        .context("compositor lacks zwlr_screencopy_manager_v1 v3")?;
    let vptr_mgr: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .context("compositor lacks zwlr_virtual_pointer_manager_v1 v2")?;
    let vkbd_mgr: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("compositor lacks zwp_virtual_keyboard_manager_v1")?;
    state.shm = Some(shm);

    // Client-side cursor: capture the cursor image so the client can draw it
    // locally. Falls back to the client's default arrow if unsupported.
    if !overlay_cursor {
        let src_mgr: Result<ExtOutputImageCaptureSourceManagerV1, _> = globals.bind(&qh, 1..=1, ());
        let cap_mgr: Result<ExtImageCopyCaptureManagerV1, _> = globals.bind(&qh, 1..=1, ());
        match (src_mgr, cap_mgr) {
            (Ok(src_mgr), Ok(cap_mgr)) => {
                let source = src_mgr.create_source(&output_wl, &qh, ());
                let wl_pointer = seat.get_pointer(&qh, ());
                let cursor_session = cap_mgr.create_pointer_cursor_session(&source, &wl_pointer, &qh, ());
                let session = cursor_session.get_capture_session(&qh, ());
                state.cursor = Some(Cursor::new(cursor_session, session));
            }
            _ => tracing::warn!("compositor lacks ext-image-copy-capture; clients will show a default arrow cursor"),
        }
    }

    // Absolute pointer coordinates are mapped onto the shared output only.
    let pointer = vptr_mgr.create_virtual_pointer_with_output(Some(&seat), Some(&output_wl), &qh, ());
    let keyboard = vkbd_mgr.create_virtual_keyboard(&seat, &qh, ());
    queue.roundtrip(&mut state)?;

    let (cmd_tx, cmd_rx) = std_mpsc::channel();
    let thread_view = Arc::clone(&view);
    std::thread::Builder::new().name("wayland-capture".into()).spawn(move || {
        let mut capture = Capture {
            queue,
            state,
            screencopy,
            output: output_wl,
            overlay_cursor,
            interval: Duration::from_millis(1000 / u64::from(fps.clamp(1, 120))),
            view: thread_view,
            scaler: Scaler::default(),
            gfx,
            commands: cmd_rx,
        };
        if let Err(e) = capture.run() {
            tracing::error!("capture thread stopped: {e:#}");
            std::process::exit(1);
        }
    })?;

    Ok(WaylandHandle { conn, pointer, keyboard, output_name, view, commands: cmd_tx })
}

// ---------------------------------------------------------------------------
// Capture loop
// ---------------------------------------------------------------------------

struct Capture {
    queue: EventQueue<State>,
    state: State,
    screencopy: ZwlrScreencopyManagerV1,
    output: WlOutput,
    overlay_cursor: bool,
    interval: Duration,
    view: Arc<Mutex<View>>,
    scaler: Scaler,
    gfx: Gfx,
    commands: std_mpsc::Receiver<Command>,
}

/// Height of the strips a frame is split into (one RemoteFX tile row).
const STRIP_HEIGHT: usize = 64;

/// Capture strategy, chosen so that no screen change can ever be missed:
///
/// * **Active**: take plain full snapshots (`copy`) at the frame rate. A
///   snapshot always shows the current screen, however many renders happened
///   since the last one.
/// * **Idle**: once a snapshot equals the previous one, immediately ask for the
///   next *damaged* frame (`copy_with_damage`) so we sleep until something
///   changes. The request goes out right after the identical snapshot, so there
///   is no window in which a change could go unnoticed.
///
/// (A damage-wait request only reports changes that happen *after* it is sent.
/// Using it while frames are being skipped loses whatever rendered in between,
/// which shows up as stale patches on the client.)
struct Sink {
    tx: tokio_mpsc::Sender<DisplayUpdate>,
    /// Desktop size last announced to the client.
    announced: Option<(u16, u16)>,
    /// The screen stopped changing: wait for damage instead of polling.
    idle: bool,
    /// Last frame sent, to detect when the screen has become static.
    last: Option<Bytes>,
    /// Graphics pipeline state, once the client has opened one.
    gfx: Option<GfxStream>,
    /// When the client attached.
    since: Instant,
}

/// How long a new client gets to open the graphics pipeline before it is
/// served through the legacy path. Saves sending the first full frame twice
/// (that's megabytes) to clients that use the pipeline.
const PIPELINE_GRACE: Duration = Duration::from_millis(1500);

impl Capture {
    fn run(&mut self) -> Result<()> {
        let qh = self.queue.handle();
        let mut sink: Option<Sink> = None;
        let mut next_capture = Instant::now();

        loop {
            // 1. Commands from the RDP side.
            loop {
                match self.commands.try_recv() {
                    Ok(Command::Start(tx)) => {
                        tracing::info!("client attached, starting capture");
                        // Pointer mode for this client: hidden (cursor is in the
                        // video), the captured cursor shape, or the default arrow.
                        let initial = if self.overlay_cursor {
                            Some(DisplayUpdate::HidePointer)
                        } else if let Some(c) = self.state.cursor.as_mut() {
                            c.dirty = false;
                            Some(c.update())
                        } else {
                            Some(DisplayUpdate::DefaultPointer)
                        };
                        if let Some(u) = initial {
                            let _ = tx.blocking_send(u);
                        }
                        sink = Some(Sink { tx, announced: None, idle: false, last: None, gfx: None, since: Instant::now() });
                        next_capture = Instant::now();
                    }
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if sink.as_ref().is_some_and(|s| s.tx.is_closed()) {
                tracing::info!("client detached, stopping capture");
                sink = None;
            }
            // The client asked for another desktop size (window resized).
            if let Some(s) = sink.as_mut()
                && let Err(e) = self.sync_desktop_size(s)
            {
                tracing::info!("dropping client stream: {e:#}");
                sink = None;
            }

            // 2. Request a frame when one is due.
            let now = Instant::now();
            // Only capture once the encoder has room: a frame that waits in a
            // queue is a stale frame, and queued frames are what make latency grow.
            // Idle-mode damage waits go out immediately (see `Sink`).
            if let Some(s) = &sink
                && self.state.frame.is_none()
                && s.tx.capacity() > 0
                && (s.idle || now >= next_capture)
            {
                let proxy = self.screencopy.capture_output(i32::from(self.overlay_cursor), &self.output, &qh, ());
                self.state.frame = Some(Frame {
                    proxy,
                    spec: None,
                    with_damage: s.idle,
                    y_invert: false,
                    status: FrameStatus::Pending,
                });
                if !s.idle {
                    next_capture = now + self.interval;
                }
            }

            // 3. Wait for compositor events (bounded so commands stay responsive).
            self.queue.dispatch_pending(&mut self.state)?;
            // A full socket (the compositor is busy) only means: send the rest later.
            would_block_ok(self.queue.flush())?;
            if let Some(guard) = self.queue.prepare_read() {
                let timeout = match &sink {
                    // Waiting for the encoder to take the last frame: poll often.
                    Some(s) if s.tx.capacity() == 0 => Duration::from_millis(4),
                    Some(_) if self.state.frame.is_none() => {
                        next_capture.saturating_duration_since(Instant::now()).min(Duration::from_millis(50))
                    }
                    _ => Duration::from_millis(50),
                };
                let fd = guard.connection_fd();
                let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
                let ts = rustix::event::Timespec::try_from(timeout)?;
                match rustix::event::poll(&mut fds, Some(&ts)) {
                    Ok(n) if n > 0 => {
                        would_block_ok(guard.read().map(drop))?;
                    }
                    Ok(_) | Err(rustix::io::Errno::INTR) => drop(guard),
                    Err(e) => bail!("poll: {e}"),
                }
            }
            self.queue.dispatch_pending(&mut self.state)?;

            // Cursor shape: keep capturing, and forward changes to the client.
            if let (Some(cursor), Some(shm)) = (self.state.cursor.as_mut(), self.state.shm.as_ref()) {
                cursor.pump(shm, &qh);
                if let Some(s) = &sink
                    && cursor.dirty
                    && s.tx.try_send(cursor.update()).is_ok()
                {
                    cursor.dirty = false;
                }
            }

            // 4. Handle a finished frame.
            let done = self.state.frame.as_ref().is_some_and(|f| f.status != FrameStatus::Pending);
            if !done {
                continue;
            }
            let frame = self.state.frame.take().unwrap();
            frame.proxy.destroy();
            let Some(s) = sink.as_mut() else { continue };

            if frame.status == FrameStatus::Failed {
                tracing::warn!("screencopy frame failed, retrying in 1s (is the output asleep?)");
                next_capture = Instant::now() + Duration::from_secs(1);
                s.idle = false;
                continue;
            }

            match self.deliver(s, frame.y_invert) {
                Ok(()) => {}
                Err(e) => {
                    tracing::info!("dropping client stream: {e:#}");
                    sink = None;
                }
            }
        }
    }

    /// Tells the client about a new desktop size (output resized, or the client
    /// asked for another size). IronRDP then renegotiates the session, which
    /// ends this stream; the client reattaches with a fresh one.
    fn sync_desktop_size(&self, sink: &mut Sink) -> Result<()> {
        let desktop = self.view.lock().unwrap().desktop();
        match sink.announced {
            // First frame: the session was negotiated at this size already.
            None => sink.announced = Some(desktop),
            // The graphics pipeline resizes its own surface (no renegotiation).
            Some(_) if sink.gfx.is_some() => sink.announced = Some(desktop),
            Some(a) if a != desktop => {
                tracing::info!("desktop resized from {}x{} to {}x{}", a.0, a.1, desktop.0, desktop.1);
                sink.tx.blocking_send(DisplayUpdate::Resize(DesktopSize { width: desktop.0, height: desktop.1 }))?;
                sink.announced = Some(desktop);
                sink.last = None;
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Sends the captured buffer to the RDP encoder (IronRDP diffs it against
    /// the client's framebuffer), or switches to idle mode if nothing changed.
    fn deliver(&mut self, sink: &mut Sink, y_invert: bool) -> Result<()> {
        let buf = self.state.buffer.as_ref().context("frame ready without buffer")?;
        let spec = buf.spec;
        let format = pixel_format(spec.format).context("unsupported pixel format")?;
        let (w, h) = (u16::try_from(spec.width)?, u16::try_from(spec.height)?);
        if w == 0 || h == 0 {
            return Ok(());
        }

        if self.view.lock().unwrap().output != (w, h) {
            tracing::info!("output resized to {w}x{h}");
            self.view.lock().unwrap().output = (w, h);
            sink.last = None;
        }
        self.sync_desktop_size(sink)?;
        let view = *self.view.lock().unwrap();

        let row = usize::from(w) * 4;
        let stride = spec.stride as usize;
        let mut data = Vec::with_capacity(row * usize::from(h));
        for y in 0..usize::from(h) {
            let src_y = if y_invert { usize::from(h) - 1 - y } else { y };
            data.extend_from_slice(&buf.map[src_y * stride..src_y * stride + row]);
        }

        if sink.last.as_deref() == Some(data.as_slice()) {
            // Still screen: first finish sending losslessly what went out as
            // H.264, a batch per tick, before sleeping until the next change.
            if self.gfx.refine(&mut sink.gfx)? == Refine::Pending {
                sink.idle = false;
                return Ok(());
            }
            if !sink.idle {
                tracing::trace!("screen static, waiting for damage");
            }
            sink.idle = true;
            return Ok(());
        }
        sink.idle = false;
        let data = Bytes::from(data);
        sink.last = Some(data.clone());

        // A client smaller than the output gets a scaled-down picture.
        let (dw, dh) = view.desktop();
        let data = if view.is_identity() {
            data
        } else {
            Bytes::from(self.scaler.scale(&data, (w, h), (dw, dh), view.placement()))
        };
        let (Some(width), Some(_)) = (NonZeroU16::new(dw), NonZeroU16::new(dh)) else {
            return Ok(());
        };
        let (h, row) = (dh, usize::from(dw) * 4);

        match self.gfx.send(&mut sink.gfx, &data, (dw, dh))? {
            Sent::Done => return Ok(()),
            // Client still decoding earlier frames: retry with the next snapshot.
            Sent::Busy => {
                sink.last = None;
                return Ok(());
            }
            // Give the client a moment to open the pipeline first.
            Sent::NoPipeline if sink.since.elapsed() < PIPELINE_GRACE => {
                sink.last = None;
                return Ok(());
            }
            Sent::NoPipeline => {}
        }

        // Hand the frame over as full-width strips, one RemoteFX tile row
        // (64 px) high. Each strip is diffed separately, so every update stays
        // small (≤ width×64×4 bytes before compression) and starts on the
        // 64-px tile grid. Clients silently drop updates larger than their
        // reassembly buffer, and IronRDP's own splitting of oversized updates
        // isn't tile-aligned (it garbles the picture), so we never let it split.
        let stride = NonZeroUsize::new(row).unwrap();
        for y in (0..h).step_by(STRIP_HEIGHT) {
            let strip_h = (h - y).min(STRIP_HEIGHT as u16);
            let start = usize::from(y) * row;
            let update = BitmapUpdate {
                x: 0,
                y,
                width,
                height: NonZeroU16::new(strip_h).unwrap(),
                format,
                data: data.slice(start..start + usize::from(strip_h) * row),
                stride,
            };
            sink.tx.blocking_send(DisplayUpdate::Bitmap(update))?;
        }
        Ok(())
    }
}
