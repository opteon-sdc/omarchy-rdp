//! Socket tuning that keeps the stream "live" instead of buffered.
//!
//! Without this, Linux lets a socket's send buffer grow to several MB. When
//! the network is slower than the frame rate, encoded frames pile up in that
//! buffer and the picture (and the mouse, if it's drawn in the picture) drifts
//! seconds behind. TCP_NOTSENT_LOWAT caps the *unsent* backlog, so writes block
//! early; that back-pressure reaches the capture thread, which then simply
//! captures less often and always sends a fresh frame.

use std::os::fd::AsRawFd as _;

use anyhow::Result;
use tokio::net::TcpStream;

/// Unsent bytes allowed to queue in the kernel before writes block.
const NOTSENT_LOWAT: libc::c_int = 128 * 1024;

pub fn tune_for_latency(stream: &TcpStream) -> Result<()> {
    // Small updates (pointer shapes, keyboard LEDs) must not wait for Nagle.
    stream.set_nodelay(true)?;

    let value: libc::c_int = NOTSENT_LOWAT;
    // SAFETY: valid socket fd for the lifetime of `stream`, correctly sized option value.
    let rc = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
