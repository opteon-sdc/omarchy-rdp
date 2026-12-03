//! RDP input → Wayland virtual pointer / virtual keyboard.

use std::collections::{HashMap, HashSet};
use std::os::fd::AsFd as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result};
use ironrdp_server::{KeyboardEvent, MouseEvent, RdpServerInputHandler};
use wayland_client::Connection;
use wayland_client::protocol::wl_pointer;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

use crate::config::KeyboardConfig;
use crate::view::View;
use crate::wayland::WaylandHandle;

// Linux input event codes (linux/input-event-codes.h).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Maps an RDP (PC/AT set 1) scancode to a Linux evdev keycode.
///
/// For non-extended keys the two numbering schemes coincide for the whole main
/// block (0x01..=0x58); extended (0xE0-prefixed) keys need a table.
pub fn scancode_to_evdev(code: u8, extended: bool) -> Option<u32> {
    let code = u32::from(code);
    if !extended {
        return match code {
            0x01..=0x58 => Some(code),
            0x70 => Some(93),  // KEY_KATAKANAHIRAGANA
            0x73 => Some(89),  // KEY_RO
            0x79 => Some(92),  // KEY_HENKAN
            0x7B => Some(94),  // KEY_MUHENKAN
            0x7D => Some(124), // KEY_YEN
            _ => None,
        };
    }
    Some(match code {
        0x1C => 96,  // KEY_KPENTER
        0x1D => 97,  // KEY_RIGHTCTRL
        0x35 => 98,  // KEY_KPSLASH
        0x37 => 99,  // KEY_SYSRQ (Print Screen)
        0x38 => 100, // KEY_RIGHTALT
        0x46 => 119, // KEY_PAUSE (Ctrl+Break)
        0x47 => 102, // KEY_HOME
        0x48 => 103, // KEY_UP
        0x49 => 104, // KEY_PAGEUP
        0x4B => 105, // KEY_LEFT
        0x4D => 106, // KEY_RIGHT
        0x4F => 107, // KEY_END
        0x50 => 108, // KEY_DOWN
        0x51 => 109, // KEY_PAGEDOWN
        0x52 => 110, // KEY_INSERT
        0x53 => 111, // KEY_DELETE
        0x5B => 125, // KEY_LEFTMETA (Windows / Cmd)
        0x5C => 126, // KEY_RIGHTMETA
        0x5D => 127, // KEY_COMPOSE (Menu)
        0x5E => 116, // KEY_POWER
        0x5F => 142, // KEY_SLEEP
        0x20 => 113, // KEY_MUTE
        0x2E => 114, // KEY_VOLUMEDOWN
        0x30 => 115, // KEY_VOLUMEUP
        0x22 => 164, // KEY_PLAYPAUSE
        0x24 => 166, // KEY_STOPCD
        0x10 => 165, // KEY_PREVIOUSSONG
        0x19 => 163, // KEY_NEXTSONG
        _ => return None,
    })
}

/// Resolves the XKB layout to use: config first, otherwise Hyprland's settings.
fn resolve_layout(cfg: &KeyboardConfig) -> (String, String, String) {
    if !cfg.layout.is_empty() {
        return (cfg.layout.clone(), cfg.variant.clone(), cfg.options.clone());
    }
    let get = |opt: &str| -> String {
        std::process::Command::new("hyprctl")
            .args(["getoption", opt, "-j"])
            .output()
            .ok()
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
            .and_then(|v| v.get("str").and_then(|s| s.as_str()).map(str::to_owned))
            .map(|s| if s == "[[EMPTY]]" { String::new() } else { s.trim().to_owned() })
            .unwrap_or_default()
    };
    let layout = get("input:kb_layout");
    (
        if layout.is_empty() { "us".into() } else { layout },
        get("input:kb_variant"),
        get("input:kb_options"),
    )
}

/// xkb::State wraps a raw pointer and is therefore !Send. We only ever touch it
/// behind `Input`'s mutex, and libxkbcommon objects are safe to move between
/// threads as long as they are not used concurrently.
struct XkbState(xkb::State);
// SAFETY: see above; all access is serialized by the Mutex in `Input`.
unsafe impl Send for XkbState {}

impl std::ops::Deref for XkbState {
    type Target = xkb::State;
    fn deref(&self) -> &xkb::State {
        &self.0
    }
}
impl std::ops::DerefMut for XkbState {
    fn deref_mut(&mut self) -> &mut xkb::State {
        &mut self.0
    }
}

struct Keyboard {
    proxy: ZwpVirtualKeyboardV1,
    state: XkbState,
    pressed: HashSet<u32>,
    /// keysym → (evdev keycode, modifier mask) for typing Unicode characters.
    reverse: HashMap<u32, (u32, xkb::ModMask)>,
    caps_idx: xkb::ModIndex,
    num_idx: xkb::ModIndex,
    /// Super, Ctrl and Alt: modifiers that make a key press a shortcut.
    shortcut_mods: u32,
}

impl Keyboard {
    fn new(proxy: ZwpVirtualKeyboardV1, cfg: &KeyboardConfig) -> Result<Self> {
        let (layout, variant, options) = resolve_layout(cfg);
        tracing::info!(%layout, %variant, %options, "keyboard layout");
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &ctx,
            "",
            "",
            &layout,
            &variant,
            (!options.is_empty()).then_some(options),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("compiling XKB keymap")?;

        // Upload the keymap to the compositor via a sealed memfd.
        let mut text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).into_bytes();
        text.push(0);
        let fd = rustix::fs::memfd_create("omarchy-rdp-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::io::write(&fd, &text)?;
        proxy.keymap(xkb::KEYMAP_FORMAT_TEXT_V1, fd.as_fd(), u32::try_from(text.len())?);

        let mut reverse = HashMap::new();
        let (min, max) = (keymap.min_keycode().raw(), keymap.max_keycode().raw());
        for kc in min..=max {
            let key = xkb::Keycode::new(kc);
            for level in 0..keymap.num_levels_for_key(key, 0) {
                let syms = keymap.key_get_syms_by_level(key, 0, level);
                let [sym] = syms else { continue };
                let mut masks = [0; 4];
                if keymap.key_get_mods_for_level(key, 0, level, &mut masks) == 0 {
                    continue;
                }
                reverse.entry(sym.raw()).or_insert((kc - 8, masks[0]));
            }
        }

        let caps_idx = keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let num_idx = keymap.mod_get_index(xkb::MOD_NAME_NUM);
        let shortcut_mods = [xkb::MOD_NAME_LOGO, xkb::MOD_NAME_CTRL, xkb::MOD_NAME_ALT]
            .into_iter()
            .map(|name| keymap.mod_get_index(name))
            .filter(|&i| i != xkb::MOD_INVALID)
            .fold(0, |m, i| m | (1 << i));
        Ok(Self {
            proxy,
            state: XkbState(xkb::State::new(&keymap)),
            pressed: HashSet::new(),
            reverse,
            caps_idx,
            num_idx,
            shortcut_mods,
        })
    }

    fn send_modifiers(&self) {
        self.proxy.modifiers(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
    }

    fn key(&mut self, time: u32, evdev: u32, down: bool) {
        if down {
            self.pressed.insert(evdev);
        } else if !self.pressed.remove(&evdev) {
            return; // release without press (e.g. after a reconnect)
        }
        self.proxy.key(time, evdev, u32::from(down));
        let dir = if down { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up };
        if self.state.update_key(xkb::Keycode::new(evdev + 8), dir) != 0 {
            self.send_modifiers();
        }
    }

    fn release_all(&mut self, time: u32) {
        for evdev in self.pressed.clone() {
            self.key(time, evdev, false);
        }
    }

    /// Applies the client's Caps/Num lock state.
    fn sync_locks(&mut self, caps: bool, num: bool) {
        let mut locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        for (idx, on) in [(self.caps_idx, caps), (self.num_idx, num)] {
            if idx == xkb::MOD_INVALID {
                continue;
            }
            if on { locked |= 1 << idx } else { locked &= !(1 << idx) }
        }
        let depressed = self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        let latched = self.state.serialize_mods(xkb::STATE_MODS_LATCHED);
        let group = self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        self.state.update_mask(depressed, latched, locked, 0, 0, group);
        self.send_modifiers();
    }

    /// Types one Unicode character by finding a key that produces it.
    fn type_unicode(&mut self, time: u32, ch: u32) {
        let sym = xkb::utf32_to_keysym(ch);
        let Some(&(evdev, mask)) = self.reverse.get(&sym.raw()) else {
            tracing::debug!("no key produces U+{ch:04X}, ignoring");
            return;
        };
        let depressed = self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        let latched = self.state.serialize_mods(xkb::STATE_MODS_LATCHED);
        let locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let group = self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        // The character already accounts for Shift and the level modifiers, so
        // use exactly the ones the key needs for those; but keep held Super,
        // Ctrl and Alt, so Super+letter shortcuts still work from clients that
        // send letters as characters.
        let held = depressed & self.shortcut_mods;
        self.proxy.modifiers(held | mask, 0, locked & !mask, group);
        self.proxy.key(time, evdev, 1);
        self.proxy.key(time, evdev, 0);
        self.proxy.modifiers(depressed, latched, locked, group);
    }
}

struct Inner {
    conn: Connection,
    pointer: ZwlrVirtualPointerV1,
    keyboard: Keyboard,
    view: Arc<Mutex<View>>,
    buttons: HashSet<u32>,
    epoch: Instant,
}

impl Inner {
    fn now(&self) -> u32 {
        // Wrapping millisecond timestamp, as Wayland expects.
        (self.epoch.elapsed().as_millis() & 0xFFFF_FFFF) as u32
    }

    fn button(&mut self, button: u32, down: bool) {
        let t = self.now();
        if down {
            self.buttons.insert(button);
        } else if !self.buttons.remove(&button) {
            return;
        }
        let state = if down { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
        self.pointer.button(t, button, state);
        self.pointer.frame();
    }

    fn scroll(&mut self, axis: wl_pointer::Axis, rdp_units: i32) {
        // RDP: 120 units per wheel notch, positive = up/right-away.
        // Wayland: positive = down/right, ~15 px per notch.
        if rdp_units == 0 {
            return;
        }
        let t = self.now();
        let notches = -f64::from(rdp_units) / 120.0;
        let value = if axis == wl_pointer::Axis::HorizontalScroll { -notches } else { notches } * 15.0;
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        let discrete = notches.round() as i32;
        if discrete != 0 {
            self.pointer.axis_discrete(t, axis, value, discrete);
        } else {
            self.pointer.axis(t, axis, value);
        }
        self.pointer.frame();
    }

    fn release_all(&mut self) {
        let t = self.now();
        self.keyboard.release_all(t);
        for b in self.buttons.clone() {
            self.button(b, false);
        }
        let _ = self.conn.flush();
    }
}

/// Shared handle; the display side uses it to release stuck keys on disconnect.
#[derive(Clone)]
pub struct Input(Arc<Mutex<Inner>>);

impl Input {
    pub fn new(wl: &WaylandHandle, cfg: &KeyboardConfig) -> Result<Self> {
        let keyboard = Keyboard::new(wl.keyboard.clone(), cfg)?;
        wl.conn.flush()?;
        Ok(Self(Arc::new(Mutex::new(Inner {
            conn: wl.conn.clone(),
            pointer: wl.pointer.clone(),
            keyboard,
            view: Arc::clone(&wl.view),
            buttons: HashSet::new(),
            epoch: Instant::now(),
        }))))
    }

    pub fn release_all(&self) {
        self.0.lock().unwrap().release_all();
    }
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let mut inner = self.0.lock().unwrap();
        let t = inner.now();
        match event {
            KeyboardEvent::Pressed { code, extended } | KeyboardEvent::Released { code, extended } => {
                let down = matches!(event, KeyboardEvent::Pressed { .. });
                tracing::debug!("key {code:#04x} extended={extended} down={down}");
                match scancode_to_evdev(code, extended) {
                    Some(evdev) => inner.keyboard.key(t, evdev, down),
                    None => tracing::debug!("unmapped scancode {code:#04x} (extended={extended})"),
                }
            }
            KeyboardEvent::UnicodePressed(ch) => {
                tracing::debug!("unicode key U+{ch:04X}");
                inner.keyboard.type_unicode(t, u32::from(ch));
            }
            KeyboardEvent::UnicodeReleased(_) => {}
            KeyboardEvent::Synchronize(flags) => {
                tracing::debug!("keyboard sync {flags:?}");
                // Sent when the client (re)gains focus: per MS-RDPBCGR it resets
                // every key to up, and the client then re-sends the ones still
                // held. Without this, a key down when focus left (Cmd/Super
                // while Cmd-Tabbing away on a Mac) stays stuck and turns every
                // later key into a Super shortcut.
                inner.keyboard.release_all(t);
                let bits = flags.bits();
                inner.keyboard.sync_locks(bits & 0x4 != 0, bits & 0x2 != 0);
            }
        }
        let _ = inner.conn.flush();
    }

    fn mouse(&mut self, event: MouseEvent) {
        let mut inner = self.0.lock().unwrap();
        match event {
            MouseEvent::Move { x, y } => {
                // Desktop coordinates -> the (possibly scaled) output picture.
                // The virtual pointer maps that extent onto the output itself.
                let p = inner.view.lock().unwrap().placement();
                let x = x.saturating_sub(p.x).min(p.w.saturating_sub(1));
                let y = y.saturating_sub(p.y).min(p.h.saturating_sub(1));
                let t = inner.now();
                inner.pointer.motion_absolute(t, u32::from(x), u32::from(y), u32::from(p.w), u32::from(p.h));
                inner.pointer.frame();
            }
            MouseEvent::RelMove { x, y } => {
                let t = inner.now();
                inner.pointer.motion(t, f64::from(x), f64::from(y));
                inner.pointer.frame();
            }
            MouseEvent::LeftPressed => inner.button(BTN_LEFT, true),
            MouseEvent::LeftReleased => inner.button(BTN_LEFT, false),
            MouseEvent::RightPressed => inner.button(BTN_RIGHT, true),
            MouseEvent::RightReleased => inner.button(BTN_RIGHT, false),
            MouseEvent::MiddlePressed => inner.button(BTN_MIDDLE, true),
            MouseEvent::MiddleReleased => inner.button(BTN_MIDDLE, false),
            MouseEvent::Button4Pressed => inner.button(BTN_SIDE, true),
            MouseEvent::Button4Released => inner.button(BTN_SIDE, false),
            MouseEvent::Button5Pressed => inner.button(BTN_EXTRA, true),
            MouseEvent::Button5Released => inner.button(BTN_EXTRA, false),
            MouseEvent::VerticalScroll { value } => inner.scroll(wl_pointer::Axis::VerticalScroll, i32::from(value)),
            MouseEvent::Scroll { x, y } => {
                inner.scroll(wl_pointer::Axis::VerticalScroll, y);
                inner.scroll(wl_pointer::Axis::HorizontalScroll, x);
            }
        }
        let _ = inner.conn.flush();
    }
}
