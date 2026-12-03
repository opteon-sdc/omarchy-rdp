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
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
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
    /// Current size (in buffer pixels) of the shared output.
    pub size: Arc<Mutex<(u16, u16)>>,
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
struct BufferSpec {
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
}

struct ShmBuffer {
    spec: BufferSpec,
    buffer: WlBuffer,
    pool: WlShmPool,
    map: MmapMut,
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

struct State {
    outputs: Vec<Output>,
    shm: Option<WlShm>,
    buffer: Option<ShmBuffer>,
    frame: Option<Frame>,
}

impl State {
    fn new() -> Self {
        Self { outputs: Vec::new(), shm: None, buffer: None, frame: None }
    }

    /// Makes sure `self.buffer` matches `spec`, reallocating if needed.
    fn ensure_buffer(&mut self, spec: BufferSpec, qh: &QueueHandle<Self>) -> Result<()> {
        if self.buffer.as_ref().is_some_and(|b| b.spec == spec) {
            return Ok(());
        }
        self.buffer = None;
        let shm = self.shm.as_ref().context("no wl_shm")?;
        let size = spec.stride as usize * spec.height as usize;
        let fd = rustix::fs::memfd_create("omarchy-rdp-frame", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, size as u64)?;
        let file = std::fs::File::from(fd);
        // SAFETY: the memfd is private to us and the compositor; we only read it
        // after the compositor signals `ready`.
        let map = unsafe { MmapMut::map_mut(&file)? };
        let pool = shm.create_pool(file.as_fd(), i32::try_from(size)?, qh, ());
        let buffer = pool.create_buffer(
            0,
            spec.width as i32,
            spec.height as i32,
            spec.stride as i32,
            spec.format,
            qh,
            (),
        );
        self.buffer = Some(ShmBuffer { spec, buffer, pool, map });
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
pub fn start(output: &str, fps: u32, overlay_cursor: bool) -> Result<WaylandHandle> {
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
    let size = Arc::new(Mutex::new((u16::try_from(w)?, u16::try_from(h)?)));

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

    // Absolute pointer coordinates are mapped onto the shared output only.
    let pointer = vptr_mgr.create_virtual_pointer_with_output(Some(&seat), Some(&output_wl), &qh, ());
    let keyboard = vkbd_mgr.create_virtual_keyboard(&seat, &qh, ());
    queue.roundtrip(&mut state)?;

    let (cmd_tx, cmd_rx) = std_mpsc::channel();
    let thread_size = Arc::clone(&size);
    std::thread::Builder::new().name("wayland-capture".into()).spawn(move || {
        let mut capture = Capture {
            queue,
            state,
            screencopy,
            output: output_wl,
            overlay_cursor,
            interval: Duration::from_millis(1000 / u64::from(fps.clamp(1, 120))),
            size: thread_size,
            commands: cmd_rx,
        };
        if let Err(e) = capture.run() {
            tracing::error!("capture thread stopped: {e:#}");
            std::process::exit(1);
        }
    })?;

    Ok(WaylandHandle { conn, pointer, keyboard, output_name, size, commands: cmd_tx })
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
    size: Arc<Mutex<(u16, u16)>>,
    commands: std_mpsc::Receiver<Command>,
}

struct Sink {
    tx: tokio_mpsc::Sender<DisplayUpdate>,
    /// Size last announced to the client.
    announced: Option<(u16, u16)>,
    /// Next frame must be captured immediately and in full (no damage wait).
    need_full: bool,
}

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
                        if self.overlay_cursor {
                            let _ = tx.blocking_send(DisplayUpdate::HidePointer);
                        }
                        sink = Some(Sink { tx, announced: None, need_full: true });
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

            // 2. Request a frame when one is due.
            let now = Instant::now();
            if let Some(s) = &sink
                && self.state.frame.is_none()
                && now >= next_capture
            {
                let proxy = self.screencopy.capture_output(i32::from(self.overlay_cursor), &self.output, &qh, ());
                self.state.frame = Some(Frame {
                    proxy,
                    spec: None,
                    with_damage: !s.need_full,
                    y_invert: false,
                    status: FrameStatus::Pending,
                });
                next_capture = now + self.interval;
            }

            // 3. Wait for compositor events (bounded so commands stay responsive).
            self.queue.dispatch_pending(&mut self.state)?;
            self.queue.flush()?;
            if let Some(guard) = self.queue.prepare_read() {
                let timeout = if sink.is_some() && self.state.frame.is_none() {
                    next_capture.saturating_duration_since(Instant::now()).min(Duration::from_millis(50))
                } else {
                    Duration::from_millis(50)
                };
                let fd = guard.connection_fd();
                let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
                let ts = rustix::event::Timespec::try_from(timeout)?;
                match rustix::event::poll(&mut fds, Some(&ts)) {
                    Ok(n) if n > 0 => {
                        guard.read()?;
                    }
                    Ok(_) | Err(rustix::io::Errno::INTR) => drop(guard),
                    Err(e) => bail!("poll: {e}"),
                }
            }
            self.queue.dispatch_pending(&mut self.state)?;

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
                s.need_full = true;
                continue;
            }

            match self.deliver(s, frame.y_invert) {
                Ok(true) => s.need_full = false,
                Ok(false) => {}
                Err(e) => {
                    tracing::info!("dropping client stream: {e:#}");
                    sink = None;
                }
            }
        }
    }

    /// Sends the captured buffer to the RDP encoder. IronRDP diffs it against the
    /// client's framebuffer, so sending the whole frame is correct and simple.
    fn deliver(&mut self, sink: &mut Sink, y_invert: bool) -> Result<bool> {
        let buf = self.state.buffer.as_ref().context("frame ready without buffer")?;
        let spec = buf.spec;
        let format = pixel_format(spec.format).context("unsupported pixel format")?;
        let (w, h) = (u16::try_from(spec.width)?, u16::try_from(spec.height)?);
        let (Some(width), Some(height)) = (NonZeroU16::new(w), NonZeroU16::new(h)) else {
            return Ok(false);
        };

        if sink.announced != Some((w, h)) {
            if sink.announced.is_some() {
                tracing::info!("output resized to {w}x{h}");
                sink.tx.blocking_send(DisplayUpdate::Resize(DesktopSize { width: w, height: h }))?;
            }
            sink.announced = Some((w, h));
            *self.size.lock().unwrap() = (w, h);
        }

        let row = usize::from(w) * 4;
        let stride = spec.stride as usize;
        let mut data = Vec::with_capacity(row * usize::from(h));
        for y in 0..usize::from(h) {
            let src_y = if y_invert { usize::from(h) - 1 - y } else { y };
            data.extend_from_slice(&buf.map[src_y * stride..src_y * stride + row]);
        }

        let update = BitmapUpdate {
            x: 0,
            y: 0,
            width,
            height,
            format,
            data: Bytes::from(data),
            stride: NonZeroUsize::new(row).unwrap(),
        };
        sink.tx.blocking_send(DisplayUpdate::Bitmap(update))?;
        Ok(true)
    }
}
