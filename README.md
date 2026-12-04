# omarchy-rdp

An open source remote desktop server for [Omarchy](https://omarchy.org) (Hyprland). Connect from macOS, Windows or Linux with any standard RDP client.

It is a single Rust binary, built on [IronRDP](https://github.com/Devolutions/IronRDP). It captures the screen through Hyprland directly, so there is no portal dialog, X11 or PipeWire involved. TLS and NLA are always on.

## Install

You need Rust (`mise use -g rust`). Installing `nasm` as well (`sudo pacman -S nasm`) makes H.264 encoding several times faster.

```bash
./install.sh                              # binary, systemd user unit and bar widget
omarchy-rdp set-password                  # the RDP login (min. 12 characters, separate from your Linux password)
systemctl --user enable --now omarchy-rdp
omarchy-rdp info                          # address and certificate fingerprint
```

Allow the port in `ufw`, for example on Tailscale only:

```bash
sudo ufw allow in on tailscale0 to any port 3389 proto tcp
```

The server shares your running desktop, so you have to be logged in.

## Bar widget

`install.sh` adds a **Remote desktop** icon to the Omarchy bar. From it you can:

- turn the server on or off, and have it start with the desktop
- see who is connected and disconnect them
- copy the address and the certificate fingerprint
- change the password and the settings

You also get a notification when someone logs in or leaves. For keybindings, use `omarchy-shell rdp toggle` (panel) and `omarchy-shell rdp togglePower` (server). To skip the widget, install with `NO_BAR_WIDGET=1 ./install.sh`.

## Connecting

| From    | Client |
|---------|--------|
| Windows | *Remote Desktop Connection* (`mstsc`) or FreeRDP |
| macOS   | *Windows App* or FreeRDP (`brew install freerdp`) |
| Linux   | `xfreerdp3`, `sdl-freerdp3` or Remmina |

On your first connection, check that the fingerprint your client shows matches the one from `omarchy-rdp info`.

**Over the internet**, use Tailscale or WireGuard, and set `bind_address` to that IP. Don't expose port 3389 publicly.

## Configuration

Settings live in `~/.config/omarchy-rdp/config.toml`. You can change them in the bar widget or with `omarchy-rdp config <key> <value>`. Run `omarchy-rdp status` to see the current state as JSON.

| Key | Default | |
|-----|---------|---|
| `port` | `3389` | |
| `bind_address` | `0.0.0.0` | your Tailscale/WireGuard IP to restrict access |
| `output` | first | monitor to share (`omarchy-rdp outputs`) |
| `fps` | `30` | |
| `h264` / `h264_bitrate` | `true` / `8000` | H.264 for large changes, in kbit/s |
| `overlay_cursor` | `false` | real cursor shape in the video (lags) |
| `clipboard` | `true` | text and images, both ways |
| `audio` | `true` | sound plays on the client |
| `audio_play_locally` | `false` | keep playing here too |
| `audio_lossless` | `false` | ~1.5 Mbit/s instead of ~400 kbit/s |
| `[keyboard]` | Hyprland's | `layout`, `variant`, `options` |

Restart the server after editing the file by hand. The bar widget restarts it for you.

## Features

- H.264 (AVC420) for large changes, with lossless ClearCodec for the rest. The picture becomes pixel-exact once the screen is still. Clients without the graphics pipeline get RemoteFX or NSCodec.
- Latency stays low on slow links, and smaller clients get a scaled-down picture.
- Mouse, keyboard (your Hyprland layout), clipboard and audio.

**Not yet:** multiple monitors, cursor shapes (Hyprland 0.56 returns blank images), middle click and horizontal scroll from Windows clients, hardware encoding, file copy, microphone.

## Development

```bash
RUST_LOG=debug cargo run -- serve
```

The server code is in `src/`. The bar widget (QML) is in `shell-plugin/`.

## License

MIT
