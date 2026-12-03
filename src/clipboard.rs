//! Clipboard sharing: RDP's clipboard channel (CLIPRDR) <-> the Wayland
//! clipboard, through `ext-data-control`.
//!
//! Data control is the protocol clipboard managers use: it reads and sets the
//! selection directly, without a window, without focus, and without sending a
//! single key. So Omarchy's Super+C / Super+V (which send Ctrl+C / Ctrl+V to
//! the focused app) keep working exactly as at the machine itself; they just
//! operate on a clipboard the client shares.
//!
//! Text and images are shared both ways. Data is fetched lazily (delayed
//! rendering): a copy only announces formats, the bytes move on paste.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use rustix::event::{PollFd, PollFlags};
use tokio::sync::mpsc::UnboundedSender;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, backend::ObjectId, event_created_child};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{self, ExtDataControlDeviceV1};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{self, ExtDataControlOfferV1};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{self, ExtDataControlSourceV1};

use crate::clipconv;

/// Offered alongside our own selections so we don't echo them back.
const MARKER_MIME: &str = "application/x-omarchy-rdp";
/// Text types, best first.
const TEXT_MIMES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT"];
const PNG_MIME: &str = "image/png";
/// Id we give the registered "PNG" format in our own format lists.
const PNG_FORMAT_ID: u32 = 0xC0A0;
/// Largest clipboard payload moved in either direction.
const MAX_BYTES: usize = 64 << 20;
/// How long a paste may wait for the other side.
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Text,
    Png,
}

impl Kind {
    fn mimes(self) -> &'static [&'static str] {
        match self {
            Kind::Text => &TEXT_MIMES,
            Kind::Png => &[PNG_MIME],
        }
    }

    fn of_mime(mime: &str) -> Option<Self> {
        if TEXT_MIMES.contains(&mime) {
            Some(Kind::Text)
        } else if mime == PNG_MIME {
            Some(Kind::Png)
        } else {
            None
        }
    }
}

/// How a client-side format is converted to what Wayland apps get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    UnicodeText,
    AnsiText,
    Png,
    Dib,
}

impl Wire {
    fn kind(self) -> Kind {
        match self {
            Wire::UnicodeText | Wire::AnsiText => Kind::Text,
            Wire::Png | Wire::Dib => Kind::Png,
        }
    }

    /// Client data -> Wayland data.
    fn decode(self, data: &[u8]) -> Result<Vec<u8>> {
        Ok(match self {
            Wire::UnicodeText => clipconv::text_from_rdp_unicode(data),
            Wire::AnsiText => clipconv::text_from_rdp_ansi(data),
            Wire::Png => data.to_vec(),
            Wire::Dib => clipconv::dib_to_png(data)?,
        })
    }

    /// Wayland data -> client data.
    fn encode(self, data: &[u8]) -> Result<Vec<u8>> {
        Ok(match self {
            Wire::UnicodeText => clipconv::text_to_rdp(data),
            Wire::AnsiText => {
                let mut v = String::from_utf8_lossy(data).replace('\n', "\r\n").into_bytes();
                v.push(0);
                v
            }
            Wire::Png => data.to_vec(),
            Wire::Dib => clipconv::png_to_dib(data)?,
        })
    }
}

fn is_png_name(f: &ClipboardFormat) -> bool {
    f.name().is_some_and(|n| n.value().eq_ignore_ascii_case("PNG") || n.value() == PNG_MIME)
}

/// What the client's clipboard offers, by kind: the format to request.
fn remote_kinds(formats: &[ClipboardFormat]) -> HashMap<Kind, (ClipboardFormatId, Wire)> {
    let has = |id: ClipboardFormatId| formats.iter().any(|f| f.id() == id);
    let mut out = HashMap::new();
    if has(ClipboardFormatId::CF_UNICODETEXT) {
        out.insert(Kind::Text, (ClipboardFormatId::CF_UNICODETEXT, Wire::UnicodeText));
    } else if has(ClipboardFormatId::CF_TEXT) {
        out.insert(Kind::Text, (ClipboardFormatId::CF_TEXT, Wire::AnsiText));
    }
    if let Some(f) = formats.iter().find(|f| is_png_name(f)) {
        out.insert(Kind::Png, (f.id(), Wire::Png));
    } else if has(ClipboardFormatId::CF_DIB) {
        out.insert(Kind::Png, (ClipboardFormatId::CF_DIB, Wire::Dib));
    } else if has(ClipboardFormatId::CF_DIBV5) {
        out.insert(Kind::Png, (ClipboardFormatId::CF_DIBV5, Wire::Dib));
    }
    out
}

/// Our format list for a Wayland selection offering `mimes`.
fn local_formats(mimes: &[String]) -> Vec<ClipboardFormat> {
    let mut out = Vec::new();
    if mimes.iter().any(|m| Kind::of_mime(m) == Some(Kind::Text)) {
        out.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
    }
    if mimes.iter().any(|m| m == PNG_MIME) {
        out.push(
            ClipboardFormat::new(ClipboardFormatId::new(PNG_FORMAT_ID))
                .with_name(ClipboardFormatName::new_static("PNG")),
        );
        out.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
    }
    out
}

/// What the client asks for, as a Wayland kind plus conversion.
fn requested(format: ClipboardFormatId) -> Option<Wire> {
    match format {
        ClipboardFormatId::CF_UNICODETEXT => Some(Wire::UnicodeText),
        ClipboardFormatId::CF_TEXT | ClipboardFormatId::CF_OEMTEXT => Some(Wire::AnsiText),
        ClipboardFormatId::CF_DIB => Some(Wire::Dib),
        f if f.value() == PNG_FORMAT_ID => Some(Wire::Png),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// RDP side

enum Cmd {
    Attach(u64),
    Detach(u64),
    RemoteFormats(u64, Vec<ClipboardFormat>),
    DataRequest(u64, ClipboardFormatId),
    DataResponse(u64, Option<Vec<u8>>),
}

/// Sends commands to the Wayland thread and wakes it up.
#[derive(Clone)]
struct Waker {
    tx: mpsc::Sender<Cmd>,
    efd: Arc<OwnedFd>,
}

impl Waker {
    fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_ok() {
            let _ = rustix::io::write(&*self.efd, &1u64.to_ne_bytes());
        }
    }
}

type Sender = Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>;

fn send_to_client(sender: &Sender, msg: ClipboardMessage) {
    if let Some(tx) = sender.lock().unwrap().as_ref() {
        let _ = tx.send(ServerEvent::Clipboard(msg));
    }
}

/// Registered with IronRDP; builds one backend per connection.
pub struct Clipboard {
    waker: Waker,
    sender: Sender,
    next_session: Arc<AtomicU64>,
}

impl Clipboard {
    /// Connects to the compositor and starts the clipboard thread. Fails if the
    /// compositor has no `ext-data-control`.
    pub fn start() -> Result<Self> {
        let sender: Sender = Arc::default();
        let (tx, rx) = mpsc::channel();
        let efd = Arc::new(rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC)?);
        let mut worker = Worker::connect(rx, Arc::clone(&efd), Arc::clone(&sender))?;
        std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            if let Err(e) = worker.run() {
                tracing::error!("clipboard stopped: {e:#}");
            }
        })?;
        Ok(Self { waker: Waker { tx, efd }, sender, next_session: Arc::default() })
    }
}

impl ServerEventSender for Clipboard {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap() = Some(sender);
    }
}

impl CliprdrBackendFactory for Clipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let session = self.next_session.fetch_add(1, Ordering::Relaxed) + 1;
        Box::new(Backend { session, waker: self.waker.clone() })
    }
}

impl CliprdrServerFactory for Clipboard {}

#[derive(Debug)]
struct Backend {
    session: u64,
    waker: Waker,
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waker")
    }
}

ironrdp_core::impl_as_any!(Backend);

impl Drop for Backend {
    fn drop(&mut self) {
        self.waker.send(Cmd::Detach(self.session));
    }
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {
        self.waker.send(Cmd::Attach(self.session));
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.waker.send(Cmd::RemoteFormats(self.session, formats.to_vec()));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.waker.send(Cmd::DataRequest(self.session, request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let data = (!response.is_error()).then(|| response.data().to_vec());
        self.waker.send(Cmd::DataResponse(self.session, data));
    }

    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _: LockDataId) {}

    fn on_unlock(&mut self, _: LockDataId) {}
}

// ---------------------------------------------------------------------------
// Wayland side

#[derive(Default)]
struct State {
    /// MIME types announced for offers not yet made the selection.
    offers: HashMap<ObjectId, Vec<String>>,
    /// The current selection, unless it is our own.
    selection: Option<(ExtDataControlOfferV1, Vec<String>)>,
    selection_changed: bool,
    /// Our source, while the client's clipboard is the selection.
    source: Option<ExtDataControlSourceV1>,
    /// Paste requests from Wayland apps for our source.
    sends: Vec<(Kind, OwnedFd)>,
    finished: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

wayland_client::delegate_noop!(State: ignore WlSeat);
wayland_client::delegate_noop!(State: ignore ExtDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                if let Some((old, _)) = state.selection.take() {
                    old.destroy();
                }
                if let Some(offer) = id {
                    let mimes = state.offers.remove(&offer.id()).unwrap_or_default();
                    if mimes.iter().any(|m| m == MARKER_MIME) {
                        offer.destroy(); // our own source
                    } else {
                        state.selection = Some((offer, mimes));
                    }
                }
                state.selection_changed = true;
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                state.offers.remove(&offer.id());
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some(mimes) = state.offers.get_mut(&offer.id())
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => match Kind::of_mime(&mime_type) {
                Some(kind) if state.source.as_ref() == Some(source) => state.sends.push((kind, fd)),
                _ => drop(fd),
            },
            ext_data_control_source_v1::Event::Cancelled => {
                if state.source.as_ref() == Some(source) {
                    state.source = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

/// A paste on the Wayland side waiting for the client's data.
struct Waiting {
    kind: Kind,
    fd: OwnedFd,
    since: Instant,
}

struct Worker {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    rx: mpsc::Receiver<Cmd>,
    efd: Arc<OwnedFd>,
    sender: Sender,
    /// The connected client's session, once its clipboard channel is ready.
    session: Option<u64>,
    /// The client's first format list after attaching is still to come.
    fresh: bool,
    /// What the client's clipboard offers.
    remote: HashMap<Kind, (ClipboardFormatId, Wire)>,
    /// Client data already fetched for the current client clipboard.
    cache: HashMap<Kind, Arc<Vec<u8>>>,
    waiting: Vec<Waiting>,
    /// The request sent to the client (responses carry no format, so one at a time).
    inflight: Option<(Kind, Wire, Instant)>,
}

impl Worker {
    fn connect(rx: mpsc::Receiver<Cmd>, efd: Arc<OwnedFd>, sender: Sender) -> Result<Self> {
        let conn = Connection::connect_to_env().context("connecting to the Wayland compositor")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let manager: ExtDataControlManagerV1 =
            globals.bind(&qh, 1..=1, ()).context("compositor lacks ext-data-control (clipboard)")?;
        let seat: WlSeat = globals.bind(&qh, 1..=1, ()).context("no wl_seat")?;
        let device = manager.get_data_device(&seat, &qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        state.selection_changed = false; // nothing to announce before a client attaches
        Ok(Self {
            conn,
            queue,
            state,
            manager,
            device,
            rx,
            efd,
            sender,
            session: None,
            fresh: false,
            remote: HashMap::new(),
            cache: HashMap::new(),
            waiting: Vec::new(),
            inflight: None,
        })
    }

    fn run(&mut self) -> Result<()> {
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            crate::wayland::would_block_ok(self.queue.flush())?;
            if let Some(guard) = self.queue.prepare_read() {
                let wl = guard.connection_fd();
                let mut fds = [PollFd::new(&wl, PollFlags::IN), PollFd::new(&*self.efd, PollFlags::IN)];
                let ts = rustix::event::Timespec::try_from(Duration::from_secs(1))?;
                match rustix::event::poll(&mut fds, Some(&ts)) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => bail!("poll: {e}"),
                }
                let (wl_ready, wake) = (fds[0].revents(), fds[1].revents());
                if wl_ready.contains(PollFlags::IN) {
                    crate::wayland::would_block_ok(guard.read().map(drop))?;
                } else {
                    drop(guard);
                }
                if wake.contains(PollFlags::IN) {
                    let mut buf = [0u8; 8];
                    let _ = rustix::io::read(&*self.efd, &mut buf);
                }
            }
            self.queue.dispatch_pending(&mut self.state)?;
            if self.state.finished {
                bail!("the compositor ended clipboard access");
            }

            while let Ok(cmd) = self.rx.try_recv() {
                self.command(cmd);
            }
            self.local_changes();
            self.serve_pastes();
            self.expire();
        }
    }

    fn qh(&self) -> QueueHandle<State> {
        self.queue.handle()
    }

    fn current(&self, session: u64) -> bool {
        self.session == Some(session)
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Attach(s) => {
                tracing::info!("clipboard: shared with the client");
                self.session = Some(s);
                self.fresh = true;
                self.forget_remote();
            }
            Cmd::Detach(s) if self.current(s) => {
                self.session = None;
                self.forget_remote();
                self.drop_source();
            }
            Cmd::RemoteFormats(s, formats) if self.current(s) => {
                self.forget_remote();
                self.remote = remote_kinds(&formats);
                tracing::debug!("clipboard: client offers {:?}", self.remote.keys().collect::<Vec<_>>());
                if self.remote.is_empty() {
                    // Nothing we can use. On connect, share ours instead.
                    self.drop_source();
                    if self.fresh {
                        self.announce_local();
                    }
                } else {
                    self.take_selection();
                }
                self.fresh = false;
            }
            Cmd::DataRequest(s, format) if self.current(s) => self.answer_client(format),
            Cmd::DataResponse(s, data) if self.current(s) => self.client_data(data),
            _ => {} // from a session that is gone
        }
    }

    fn forget_remote(&mut self) {
        self.remote.clear();
        self.cache.clear();
        self.waiting.clear(); // closes the fds: those pastes get nothing
        self.inflight = None;
    }

    fn drop_source(&mut self) {
        if let Some(source) = self.state.source.take() {
            source.destroy();
        }
        self.state.sends.clear();
    }

    /// Makes the client's clipboard the Wayland selection.
    fn take_selection(&mut self) {
        let source = self.manager.create_data_source(&self.qh(), ());
        for kind in self.remote.keys() {
            for mime in kind.mimes() {
                source.offer((*mime).to_owned());
            }
        }
        source.offer(MARKER_MIME.to_owned());
        self.device.set_selection(Some(&source));
        self.drop_source();
        self.state.source = Some(source);
    }

    /// Tells the client what the Wayland clipboard holds.
    fn announce_local(&self) {
        let formats = self.state.selection.as_ref().map(|(_, m)| local_formats(m)).unwrap_or_default();
        send_to_client(&self.sender, ClipboardMessage::SendInitiateCopy(formats));
    }

    fn local_changes(&mut self) {
        if !std::mem::take(&mut self.state.selection_changed) || self.session.is_none() {
            return;
        }
        if self.state.selection.is_some() {
            // Someone else on the desktop copied: their data replaces the client's.
            self.drop_source();
            self.forget_remote();
        }
        if self.state.source.is_none() {
            self.announce_local();
        }
    }

    /// The client asks for the Wayland clipboard's data.
    fn answer_client(&mut self, format: ClipboardFormatId) {
        let sender = Arc::clone(&self.sender);
        let fail = move || send_to_client(&sender, ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error()));
        let (Some(wire), Some((offer, mimes))) = (requested(format), self.state.selection.as_ref()) else {
            return fail();
        };
        let Some(mime) = wire.kind().mimes().iter().find(|m| mimes.iter().any(|x| x == *m)) else {
            return fail();
        };
        let (reader, writer) = match std::io::pipe() {
            Ok(p) => p,
            Err(_) => return fail(),
        };
        offer.receive((*mime).to_owned(), writer.as_fd());
        drop(writer);
        let _ = self.conn.flush();
        let sender = Arc::clone(&self.sender);
        std::thread::spawn(move || {
            let reply = match read_all(reader.into()).and_then(|d| wire.encode(&d)) {
                Ok(data) => OwnedFormatDataResponse::new_data(data),
                Err(e) => {
                    tracing::warn!("clipboard: could not read the desktop clipboard: {e:#}");
                    OwnedFormatDataResponse::new_error()
                }
            };
            send_to_client(&sender, ClipboardMessage::SendFormatData(reply));
        });
    }

    /// Wayland apps paste from the client's clipboard.
    fn serve_pastes(&mut self) {
        for (kind, fd) in std::mem::take(&mut self.state.sends) {
            match self.cache.get(&kind) {
                Some(data) => write_all(fd, Arc::clone(data)),
                None if self.remote.contains_key(&kind) => {
                    self.waiting.push(Waiting { kind, fd, since: Instant::now() })
                }
                None => drop(fd),
            }
        }
        self.request_next();
    }

    fn request_next(&mut self) {
        if self.inflight.is_some() {
            return;
        }
        let Some(kind) = self.waiting.first().map(|w| w.kind) else { return };
        let Some(&(format, wire)) = self.remote.get(&kind) else { return };
        self.inflight = Some((kind, wire, Instant::now()));
        send_to_client(&self.sender, ClipboardMessage::SendInitiatePaste(format));
    }

    fn client_data(&mut self, data: Option<Vec<u8>>) {
        let Some((kind, wire, _)) = self.inflight.take() else { return };
        let decoded = data.context("the client sent no data").and_then(|d| wire.decode(&d));
        let (ready, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiting).into_iter().partition(|w| w.kind == kind);
        self.waiting = rest;
        match decoded {
            Ok(data) => {
                let data = Arc::new(data);
                for w in ready {
                    write_all(w.fd, Arc::clone(&data));
                }
                self.cache.insert(kind, data);
            }
            Err(e) => tracing::warn!("clipboard: paste from the client failed: {e:#}"),
        }
        self.request_next();
    }

    fn expire(&mut self) {
        if self.inflight.as_ref().is_some_and(|(_, _, t)| t.elapsed() > TIMEOUT) {
            tracing::warn!("clipboard: the client did not answer a paste request");
            let (kind, _, _) = self.inflight.take().unwrap();
            self.waiting.retain(|w| w.kind != kind);
        }
        self.waiting.retain(|w| w.since.elapsed() <= TIMEOUT);
        self.request_next();
    }
}

/// Reads a pipe to the end, with a size and time limit.
fn read_all(fd: OwnedFd) -> Result<Vec<u8>> {
    let deadline = Instant::now() + TIMEOUT;
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out");
        }
        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&rustix::event::Timespec::try_from(left)?)) {
            Ok(0) => bail!("timed out"),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => bail!("poll: {e}"),
        }
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_BYTES {
                    bail!("clipboard data larger than {} MiB", MAX_BYTES >> 20);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Writes data to a paste request's pipe, off the event loop.
fn write_all(fd: OwnedFd, data: Arc<Vec<u8>>) {
    std::thread::spawn(move || {
        // The reading app may go away midway; that's fine.
        let _ = std::fs::File::from(fd).write_all(&data);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_map_both_ways() {
        let png = ClipboardFormat::new(ClipboardFormatId::new(0xC123)).with_name(ClipboardFormatName::new_static("PNG"));
        let client = [ClipboardFormat::new(ClipboardFormatId::CF_DIB), png, ClipboardFormat::new(ClipboardFormatId::CF_TEXT)];
        let r = remote_kinds(&client);
        assert_eq!(r[&Kind::Text], (ClipboardFormatId::CF_TEXT, Wire::AnsiText));
        assert_eq!(r[&Kind::Png], (ClipboardFormatId::new(0xC123), Wire::Png));

        let ours = local_formats(&["UTF8_STRING".into(), PNG_MIME.into(), "x-special/gnome".into()]);
        let ids: Vec<u32> = ours.iter().map(|f| f.id().value()).collect();
        assert_eq!(ids, [13, PNG_FORMAT_ID, 8]);
        for f in &ours {
            assert!(requested(f.id()).is_some());
        }
        assert!(local_formats(&["x-special/gnome".into()]).is_empty());
    }
}
