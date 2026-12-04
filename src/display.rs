//! IronRDP display handler: hands each connection a stream of captured frames.

use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_server::{DesktopSize, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates};
use tokio::sync::mpsc;

use crate::input::Input;
use crate::view::View;
use crate::wayland::Command;

pub struct Display {
    pub view: Arc<Mutex<View>>,
    pub commands: std_mpsc::Sender<Command>,
    pub input: Input,
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        let (width, height) = self.view.lock().unwrap().desktop();
        DesktopSize { width, height }
    }

    /// Called with the size the client confirmed, on connect and after every
    /// resize. Clients smaller than the output get a scaled-down picture.
    async fn request_initial_size(&mut self, client: DesktopSize) -> DesktopSize {
        let mut view = self.view.lock().unwrap();
        view.client = Some((client.width, client.height));
        crate::status::client_size(client.width, client.height);
        let (width, height) = view.desktop();
        if !view.is_identity() {
            let (ow, oh) = view.output;
            tracing::info!(
                "client desktop is {}x{}: scaling the {ow}x{oh} output to fit",
                client.width,
                client.height
            );
        }
        DesktopSize { width, height }
    }

    /// The client's window changed size (Display Control channel). The capture
    /// thread notices the new desktop size and renegotiates the session.
    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        let monitors = layout.monitors();
        let Some(m) = monitors.iter().find(|m| m.is_primary()).or(monitors.first()) else {
            return;
        };
        let (Ok(w), Ok(h)) = (u16::try_from(m.dimensions().0), u16::try_from(m.dimensions().1)) else {
            return;
        };
        tracing::debug!("client requested a {w}x{h} desktop");
        self.view.lock().unwrap().client = Some((w, h));
        crate::status::client_size(w, h);
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        // Capacity 1 is the back-pressure point: the capture thread only grabs a
        // new frame once the encoder (which blocks on the socket) took the last.
        let (tx, rx) = mpsc::channel(1);
        self.commands.send(Command::Start(tx)).map_err(|_| anyhow!("capture thread is gone"))?;
        // Only a logged-in client gets this far.
        crate::status::activated();
        Ok(Box::new(Updates { rx, input: self.input.clone(), view: self.view.clone() }))
    }
}

struct Updates {
    rx: mpsc::Receiver<DisplayUpdate>,
    input: Input,
    view: Arc<Mutex<View>>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        Ok(self.rx.recv().await)
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        // Connection ended: never leave keys or buttons stuck down on the desktop.
        self.input.release_all();
        // The next client (or this one, after a resize) confirms its own size.
        self.view.lock().unwrap().client = None;
    }
}
