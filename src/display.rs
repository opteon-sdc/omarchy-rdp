//! IronRDP display handler: hands each connection a stream of captured frames.

use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use ironrdp_server::{DesktopSize, DisplayUpdate, RdpServerDisplay, RdpServerDisplayUpdates};
use tokio::sync::mpsc;

use crate::input::Input;
use crate::wayland::Command;

pub struct Display {
    pub size: Arc<Mutex<(u16, u16)>>,
    pub commands: std_mpsc::Sender<Command>,
    pub input: Input,
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        let (width, height) = *self.size.lock().unwrap();
        DesktopSize { width, height }
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        // A small bound gives back-pressure: the capture thread only grabs a new
        // frame once the encoder has taken the previous one.
        let (tx, rx) = mpsc::channel(2);
        self.commands.send(Command::Start(tx)).map_err(|_| anyhow!("capture thread is gone"))?;
        Ok(Box::new(Updates { rx, input: self.input.clone() }))
    }
}

struct Updates {
    rx: mpsc::Receiver<DisplayUpdate>,
    input: Input,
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
    }
}
