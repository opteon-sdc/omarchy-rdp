# omarchy-rdp

A fully open source remote desktop server for [Omarchy](https://omarchy.org) (Hyprland).
Connect from macOS or Windows with any standard RDP client.

It is written in Rust and is a single binary:

- **Protocol:** [IronRDP](https://github.com/Devolutions/IronRDP) (MIT/Apache-2.0), a pure-Rust RDP implementation.
- **Screen capture:** Hyprland's `wlr-screencopy` protocol. No portal dialog, and no X11 or PipeWire needed.
- **Input:** Wayland virtual pointer and virtual keyboard. Your Hyprland keyboard layout is picked up automatically.
- **Security:** TLS plus NLA (CredSSP) is always required. Legacy RDP security and plain TLS logins are refused.

```
 Mac / Windows RDP client ──TLS + NLA──▶ omarchy-rdp ──screencopy──▶ Hyprland
                                          (IronRDP)  ◀──virtual input──
```

## Install

Requires Rust (`mise use -g rust` or `pacman -S rust`) and `libxkbcommon`, which is already on Omarchy. The H.264 encoder (OpenH264) is compiled from source during the build. Installing `nasm` first (`sudo pacman -S nasm`) lets it use its hand-written assembly, which makes encoding several times faster.

```bash
./install.sh                      # builds and installs to ~/.local/bin, plus a systemd user unit
omarchy-rdp set-password          # the login RDP clients will use (min. 12 characters)
systemctl --user enable --now omarchy-rdp
omarchy-rdp info                  # shows the address and the certificate fingerprint
```

`install.sh` also adds a **Remote desktop** widget to the Omarchy bar (skip it with `NO_BAR_WIDGET=1 ./install.sh`). From there you can turn the server on and off, set it to start with the desktop, see who is connected (and disconnect them), copy the address and certificate fingerprint, change the password, and change the settings below. A notification appears when a client logs in or leaves. Settings changed while nobody is connected restart the server by themselves; during a session the panel asks first. For keybindings: `omarchy-shell rdp toggle` (panel), `omarchy-shell rdp togglePower` (server).

The service starts with your Hyprland session (`graphical-session.target`). You need to be logged in, because it shares the running desktop, not a login screen.

Omarchy enables `ufw`, so allow the port on the interface you'll connect through. For example, Tailscale only:

```bash
sudo ufw allow in on tailscale0 to any port 3389 proto tcp
```

## Connecting

| From    | Client                                                                 |
|---------|------------------------------------------------------------------------|
| Windows | Built-in *Remote Desktop Connection* (`mstsc`), or [FreeRDP](https://www.freerdp.com) |
| macOS   | Microsoft *Windows App*, or FreeRDP (`brew install freerdp`, then run `sdl-freerdp3`) |
| Linux   | `xfreerdp3` / `sdl-freerdp3`, Remmina                                   |

On first connect the client warns about a self-signed certificate. Compare the fingerprint it shows with the one from `omarchy-rdp info` before accepting.

## Using it over the internet

RDP on a public port gets scanned and brute-forced constantly. Recommended setup:

1. Put the machine on **Tailscale** or **WireGuard**, and set `bind_address` to that interface's IP (for example `100.x.y.z`) so the server isn't reachable any other way.
2. Use a long, unique password (`omarchy-rdp set-password`).
3. Verify the certificate fingerprint on each new client.

If you really must port-forward, change `port`, keep NLA on (it can't be turned off), and watch `journalctl --user -u omarchy-rdp` for failed logins.

## Configuration

`~/.config/omarchy-rdp/config.toml` is created on first run. Edit it, use the bar widget, or `omarchy-rdp config <key> <value>` (for example `omarchy-rdp config audio false`); `omarchy-rdp status` prints the server's state as JSON.

```toml
port = 3389
bind_address = "0.0.0.0"   # use your Tailscale/WireGuard IP to restrict access
output = ""                # monitor to share, e.g. "DP-2" (see: omarchy-rdp outputs)
fps = 30
overlay_cursor = false     # true = draw the real cursor into the video (shows its shape, but lags)
h264 = true                # H.264 for large changes, for clients that support it (much less bandwidth)
h264_bitrate = 8000        # H.264 target bitrate, kbit/s
clipboard = true           # share the clipboard (text and images) with the client
audio = true               # play desktop sound on the client
audio_play_locally = false # true = keep playing on this machine's speakers too
audio_lossless = false     # true = uncompressed audio (~1.5 Mbit/s instead of ~400 kbit/s)

[keyboard]                 # empty = use Hyprland's input:kb_layout / kb_variant / kb_options
layout = ""
variant = ""
options = ""
```

Files in the same directory:

- `credentials.toml` (mode 0600): the RDP login. NLA needs the server to know the password itself, not just a hash, so it's stored in a file only you can read. It's a separate password from your Linux account.
- `tls/cert.pem`, `tls/key.pem`: the self-signed certificate, generated on first start. Delete both to rotate it.

## Status

Working and tested locally:

- NLA login (wrong passwords rejected), TLS.
- Live screen streaming, sending only changed regions, with output resolution changes.
- Clients that support the graphics pipeline (EGFX: Microsoft's clients, FreeRDP) get framed, acknowledged updates:
  - **Large changes** (scrolling, switching windows, video) as **H.264** (AVC420, OpenH264), if the client can decode it. A full-screen change is typically 60–160 KB instead of 2–3 MB.
  - **Small changes** (typing, a blinking cursor) losslessly, with ClearCodec.
  - Once the screen is still, areas last sent as H.264 are re-sent losslessly, a few tiles per frame, so text ends up pixel-exact without a burst that would delay input.
- Clients without the graphics pipeline get the classic path: RemoteFX (FreeRDP, Windows) or NSCodec (older macOS clients).
- Latency stays bounded on slow links: the socket backlog is capped (`TCP_NOTSENT_LOWAT`, `TCP_NODELAY`) and a frame is only captured once the previous one has been sent. On a simulated 4 Mbit/s link, the queued backlog dropped from about 2.9 MB (≈6 s behind) to about 160 KB (≈0.3 s).
- Clients with a smaller desktop than the shared monitor (for example the macOS Windows App, which always uses its window size) get the picture scaled down to fit, with black bars if the aspect ratio differs. Mouse positions are mapped back. Clients the same size or larger get it 1:1.
- Mouse (absolute, relative, wheel, side buttons) and keyboard input.
- Clipboard, both ways: text (Unicode, line endings converted) and images (PNG, or bitmaps for clients that only take those). It goes through the Wayland clipboard directly (`ext-data-control`) and never sends keystrokes, so Omarchy's Super+C / Super+V work as usual: copy on the Mac, Super+V on the desktop, and the other way round. Data only moves when something is pasted.
- Audio: while a client is connected, a "Remote desktop" output appears in PipeWire and becomes the default, so sound plays on the client instead of this machine's speakers (as with Windows' own RDP). Your previous default output comes back when the client disconnects. Sound is sent as IMA ADPCM (about 400 kbit/s), or as PCM to clients without it. Nothing is sent during silence. Uses `pw-record`, which comes with PipeWire.
- Stuck keys: all keys are released when a client disconnects, and when it regains focus (so a Cmd/Super held while switching away on the Mac can't stay down and turn later keys into Super shortcuts).

Tested with FreeRDP and IronRDP clients on Linux and with the Microsoft Windows App on macOS. Not yet tested with `mstsc` on Windows.

Known limitations / roadmap:

- **One monitor per session.** Pick it with `output`. Spanning all monitors is planned.
- **Cursor shape:** the client draws its own cursor, so it moves with no lag, but it is always the default arrow. Shape capture via `ext-image-copy-capture` is already implemented and switches on automatically. On Hyprland 0.56, though, the copied cursor images are blank, so the server detects this and falls back to the arrow. `overlay_cursor = true` shows the real shape inside the video instead, at the cost of one network round-trip of lag.
- **Middle click and horizontal wheel** from Windows-style clients are not passed through yet. `ironrdp-server` 0.13 drops them; this needs a small upstream fix.
- **H.264 encoding is in software** (about 30 ms for a full-screen change at 1470×923 without `nasm`, faster with it). Hardware encoding (NVENC / VA-API) and AVC444 (full-colour text in the video) are possible next steps.
- Copying files through the clipboard, microphone input, and an Arch package.

## Development

```bash
cargo run -- outputs
RUST_LOG=debug cargo run -- serve
```

Code map:

- `src/wayland.rs`: compositor connection, screen capture, and the virtual input objects.
- `src/input.rs`: maps RDP scancodes to evdev codes, plus the XKB keymap and modifier state.
- `src/gfx.rs`: the graphics pipeline (EGFX) output: codec choice per frame, lossless refinement.
- `src/h264.rs`: the H.264 encoder.
- `src/audio.rs`, `src/adpcm.rs`: sound capture and encoding.
- `src/clipboard.rs`, `src/clipconv.rs`: clipboard sharing and its format conversions.
- `src/display.rs`: feeds captured frames to IronRDP, and tracks the client's desktop size.
- `src/view.rs`, `src/scale.rs`: fitting the monitor into a smaller client desktop.
- `src/tls.rs`, `src/config.rs`: certificate, config and credentials.
- `src/status.rs`: live state for `omarchy-rdp status` (connected client, running config).
- `shell-plugin/`: the Omarchy bar widget (Quickshell/QML), installed to `~/.config/omarchy/plugins/`.

## License

MIT. See [LICENSE](LICENSE).
