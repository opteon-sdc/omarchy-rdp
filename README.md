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

Requires Rust (`mise use -g rust` or `pacman -S rust`) and `libxkbcommon`, which is already on Omarchy.

```bash
./install.sh                      # builds and installs to ~/.local/bin, plus a systemd user unit
omarchy-rdp set-password          # the login RDP clients will use (min. 12 characters)
systemctl --user enable --now omarchy-rdp
omarchy-rdp info                  # shows the address and the certificate fingerprint
```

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

`~/.config/omarchy-rdp/config.toml` is created on first run:

```toml
port = 3389
bind_address = "0.0.0.0"   # use your Tailscale/WireGuard IP to restrict access
output = ""                # monitor to share, e.g. "DP-2" (see: omarchy-rdp outputs)
fps = 30
overlay_cursor = true      # cursor is drawn into the stream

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
- Live screen streaming (RemoteFX, sending only changed regions), with output resolution changes.
- Mouse (absolute, relative, wheel, side buttons) and keyboard input.
- Releasing all keys and buttons when a client disconnects.

Tested so far with FreeRDP and IronRDP clients on Linux, but not yet with the Microsoft clients on Windows or macOS.

Known limitations / roadmap:

- **One monitor per session.** Pick it with `output`. Spanning all monitors is planned.
- **Cursor** is drawn into the video, so it lags by one round-trip. Planned fix: send the cursor shape so the client renders it locally (`ext-image-copy-capture` cursor sessions).
- **Middle click and horizontal wheel** from Windows-style clients are not passed through yet. `ironrdp-server` 0.13 drops them; this needs a small upstream fix.
- **H.264 / NVENC** through the graphics pipeline (EGFX), for lower bandwidth over the internet.
- Clipboard (`ext-data-control`), audio (PipeWire → RDPSND), a settings app, and an Arch package.

## Development

```bash
cargo run -- outputs
RUST_LOG=debug cargo run -- serve
```

Code map:

- `src/wayland.rs`: compositor connection, screen capture, and the virtual input objects.
- `src/input.rs`: maps RDP scancodes to evdev codes, plus the XKB keymap and modifier state.
- `src/display.rs`: feeds captured frames to IronRDP.
- `src/tls.rs`, `src/config.rs`: certificate, config and credentials.

## License

MIT. See [LICENSE](LICENSE).
