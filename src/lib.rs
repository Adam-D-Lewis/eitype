//! eitype - A library for typing text using Emulated Input (EI) on Wayland
//!
//! This library provides a simple interface to connect to an EI server and emulate
//! keyboard input. It supports both portal-based connections (with user authorization)
//! and direct socket connections.
//!
//! # Example
//!
//! ```no_run
//! use eitype::{EiType, EiTypeConfig};
//!
//! // Connect via portal (will prompt for authorization on first use)
//! let mut typer = EiType::connect_portal(EiTypeConfig::default()).unwrap();
//!
//! // Type some text
//! typer.type_text("Hello, world!").unwrap();
//!
//! // Press special keys
//! typer.press_key("Return").unwrap();
//! ```
//!
//! # Thread safety
//!
//! [`EiType`] is [`Send`] **and** [`Sync`]: it is safe to create it on one thread
//! and use it from another (for example, a worker in a thread pool). Access to the
//! underlying xkbcommon objects is serialized with an internal lock, so sharing an
//! instance across threads is memory-safe and works the same on GIL-enabled and
//! free-threaded interpreters.
//!
//! Note that the keystroke *stream* is not transactional: if two threads type on the
//! same instance simultaneously their key events will interleave. Serialize at a
//! higher level if you need coherent output.

use log::{debug, error, info, trace, warn};
use reis::ei::{self, keyboard::KeyState};
use reis::event::{DeviceCapability, EiEvent};
use reis::PendingRequestResult;
use rustix::event::{PollFd, PollFlags};
use std::collections::HashMap;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
#[cfg(feature = "python")]
use std::{
    collections::VecDeque,
    sync::{Condvar, MutexGuard},
    thread::ThreadId,
};
use thiserror::Error;
use xkbcommon::xkb;

#[cfg(feature = "python")]
use pyo3::prelude::*;

mod keystroke;
mod session;
mod stream;

use keystroke::{tap_with, Direct, Keystroke, Tap};
use session::{
    poll_until, report_device_ready, AddedDevice, DeviceState, LayoutSource, SetupEvents,
};

/// Global tokio runtime for portal connections.
/// Using a single runtime avoids issues with zbus/DBus connection state
/// being left in a bad state when a runtime is dropped.
static TOKIO_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn get_tokio_runtime() -> &'static tokio::runtime::Runtime {
    TOKIO_RUNTIME.get_or_init(|| {
        debug!("Creating global tokio runtime for portal connections");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("Failed to create tokio runtime")
    })
}

// ============================================================================
// Error Types
// ============================================================================

/// Errors that can occur when using eitype
///
/// New variants may be added in minor releases, so match it with a wildcard arm.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum EiTypeError {
    /// Failed to connect to EI server
    #[error("Connection error: {0}")]
    Connection(String),

    /// Failed to load or parse keymap
    #[error("Keymap error: {0}")]
    Keymap(String),

    /// Unknown key name
    #[error("Unknown key: {0}")]
    UnknownKey(String),

    /// Error during typing operation
    #[error("Typing error: {0}")]
    Typing(String),

    /// No keyboard device found
    #[error("No keyboard device found")]
    NoKeyboard,

    /// Character not found in keymap
    #[error("Character not found in keymap: {0}")]
    CharNotFound(char),

    /// Failed to read or decode streamed input (see [`EiType::type_stream`])
    #[error("Input error: {0}")]
    Input(String),
}

// ============================================================================
// Configuration Types
// ============================================================================

/// Configuration for keyboard layout and typing behavior.
///
/// The EI server (the compositor) interprets every key that eitype sends with its
/// own keymap, and the EI protocol gives clients no way to replace that keymap.
/// So whenever the server provides a keymap, eitype uses it to turn characters
/// into keys, and `layout`, `variant`, `model` and `options` are ignored (with a
/// logged warning). Those four settings are only a fallback for servers that
/// provide no keymap; if none of them is set either, the system default XKB
/// keymap is used. `layout_index` picks among the layouts of whichever keymap is
/// in use, including the server's.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "python", pyclass(from_py_object))]
pub struct EiTypeConfig {
    /// XKB keyboard layout (e.g., "us", "de", "fr").
    /// Only used when the EI server provides no keymap.
    pub layout: Option<String>,
    /// XKB keyboard variant (e.g., "dvorak", "colemak").
    /// Only used when the EI server provides no keymap, and only together with `layout`.
    pub variant: Option<String>,
    /// XKB keyboard model (e.g., "pc104", "pc105").
    /// Only used when the EI server provides no keymap.
    pub model: Option<String>,
    /// XKB keyboard options (e.g., "ctrl:nocaps").
    /// Only used when the EI server provides no keymap.
    pub options: Option<String>,
    /// Layout index to use when multiple layouts are available.
    /// `None` = auto-detect from EI protocol, `Some(n)` = explicit override.
    pub layout_index: Option<u32>,
    /// Delay between key events in milliseconds (default: 0)
    pub delay_ms: u64,
}

#[cfg(feature = "python")]
#[pymethods]
impl EiTypeConfig {
    #[new]
    #[pyo3(signature = (layout=None, variant=None, model=None, options=None, layout_index=None, delay_ms=0))]
    fn py_new(
        layout: Option<String>,
        variant: Option<String>,
        model: Option<String>,
        options: Option<String>,
        layout_index: Option<u32>,
        delay_ms: u64,
    ) -> Self {
        Self {
            layout,
            variant,
            model,
            options,
            layout_index,
            delay_ms,
        }
    }
}

impl EiTypeConfig {
    /// Create config from the `XKB_DEFAULT_*` environment variables.
    ///
    /// Like the fields they fill in, these only take effect when the EI server
    /// provides no keymap.
    pub fn from_env() -> Self {
        Self {
            layout: std::env::var("XKB_DEFAULT_LAYOUT").ok(),
            variant: std::env::var("XKB_DEFAULT_VARIANT").ok(),
            model: std::env::var("XKB_DEFAULT_MODEL").ok(),
            options: std::env::var("XKB_DEFAULT_OPTIONS").ok(),
            layout_index: None,
            delay_ms: 0,
        }
    }

    /// The XKB keymap settings by name, whether set or not.
    fn xkb_settings(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("layout", self.layout.as_deref()),
            ("variant", self.variant.as_deref()),
            ("model", self.model.as_deref()),
            ("options", self.options.as_deref()),
        ]
    }

    /// Check if any XKB configuration is specified
    fn is_specified(&self) -> bool {
        self.xkb_settings().iter().any(|(_, value)| value.is_some())
    }

    /// The XKB keymap settings that are set, for log messages,
    /// e.g. `layout="de", variant="nodeadkeys"`.
    fn describe_xkb_settings(&self) -> String {
        self.xkb_settings()
            .iter()
            .filter_map(|(name, value)| value.map(|value| format!("{name}={value:?}")))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Actions that can be performed
#[derive(Debug, Clone)]
pub enum Action {
    /// Type a string of text
    Type(String),
    /// Press and release a special key (e.g., "Return", "Tab")
    Key(String),
    /// Hold a modifier key (will be released at the end)
    ModifierHold(String),
    /// Press and release a modifier key
    ModifierPress(String),
}

// ============================================================================
// Internal Utilities
// ============================================================================

/// Build a map of key names to keycodes (evdev codes)
fn build_key_to_keycode_map() -> HashMap<String, u32> {
    let mut map = HashMap::new();

    // Modifiers
    map.insert("shift".to_string(), 42);
    map.insert("lshift".to_string(), 42);
    map.insert("rshift".to_string(), 54);
    map.insert("ctrl".to_string(), 29);
    map.insert("control".to_string(), 29);
    map.insert("lctrl".to_string(), 29);
    map.insert("rctrl".to_string(), 97);
    map.insert("alt".to_string(), 56);
    map.insert("lalt".to_string(), 56);
    map.insert("ralt".to_string(), 100);
    map.insert("altgr".to_string(), 100);
    map.insert("super".to_string(), 125);
    map.insert("meta".to_string(), 125);
    map.insert("win".to_string(), 125);
    map.insert("lsuper".to_string(), 125);
    map.insert("rsuper".to_string(), 126);

    // Special keys
    map.insert("escape".to_string(), 1);
    map.insert("esc".to_string(), 1);
    map.insert("return".to_string(), 28);
    map.insert("enter".to_string(), 28);
    map.insert("tab".to_string(), 15);
    map.insert("backspace".to_string(), 14);
    map.insert("delete".to_string(), 111);
    map.insert("insert".to_string(), 110);
    map.insert("home".to_string(), 102);
    map.insert("end".to_string(), 107);
    map.insert("pageup".to_string(), 104);
    map.insert("pagedown".to_string(), 109);
    map.insert("space".to_string(), 57);
    map.insert("capslock".to_string(), 58);
    map.insert("numlock".to_string(), 69);
    map.insert("scrolllock".to_string(), 70);
    map.insert("print".to_string(), 99);
    map.insert("printscreen".to_string(), 99);
    map.insert("pause".to_string(), 119);
    map.insert("menu".to_string(), 127);

    // Arrow keys
    map.insert("up".to_string(), 103);
    map.insert("down".to_string(), 108);
    map.insert("left".to_string(), 105);
    map.insert("right".to_string(), 106);

    // Function keys
    for i in 1..=12 {
        map.insert(format!("f{}", i), 58 + i);
    }

    // Number keys (top row)
    map.insert("1".to_string(), 2);
    map.insert("2".to_string(), 3);
    map.insert("3".to_string(), 4);
    map.insert("4".to_string(), 5);
    map.insert("5".to_string(), 6);
    map.insert("6".to_string(), 7);
    map.insert("7".to_string(), 8);
    map.insert("8".to_string(), 9);
    map.insert("9".to_string(), 10);
    map.insert("0".to_string(), 11);

    // Letter keys
    let letters = "abcdefghijklmnopqrstuvwxyz";
    let letter_codes = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    for (ch, code) in letters.chars().zip(letter_codes.iter()) {
        map.insert(ch.to_string(), *code);
    }

    map
}

/// Result of locating a character in the keymap.
///
/// Encodes everything `type_char` needs: which physical key to tap (`evdev_keycode`),
/// and where in the keymap the keysym lives (`layout` + `level`) so we can ask
/// libxkbcommon which modifier keys to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyMatch {
    evdev_keycode: u32,
    layout: u32,
    level: u32,
}

/// Find the keycode for a character, plus the layout/level it was found at.
///
/// Uses a two-pass approach:
/// 1. First pass: search only keys that explicitly define the requested layout (exact match)
/// 2. Second pass: fall back to layout 0 for keys that don't define the requested layout
///    (layout-independent keys like space, enter, tab)
///
/// This ensures keys at the requested layout take priority, while layout-independent
/// keys are still found via fallback.
fn find_keycode_for_char(
    ch: char,
    keymap: &xkb::Keymap,
    layout_index: u32,
) -> Result<KeyMatch, EiTypeError> {
    let min_keycode: u32 = keymap.min_keycode().into();
    let max_keycode: u32 = keymap.max_keycode().into();

    // Pass 1: search keys that have the requested layout
    for keycode_raw in min_keycode..=max_keycode {
        let keycode = xkb::Keycode::new(keycode_raw);
        let num_layouts = keymap.num_layouts_for_key(keycode);

        if layout_index < num_layouts {
            if let Some(result) =
                search_key_for_char(ch, keymap, keycode, keycode_raw, layout_index)
            {
                return Ok(result);
            }
        }
    }

    // Pass 2: fall back to layout 0 for keys that don't define the requested layout
    if layout_index != 0 {
        for keycode_raw in min_keycode..=max_keycode {
            let keycode = xkb::Keycode::new(keycode_raw);
            let num_layouts = keymap.num_layouts_for_key(keycode);

            if layout_index >= num_layouts && num_layouts > 0 {
                if let Some(result) = search_key_for_char(ch, keymap, keycode, keycode_raw, 0) {
                    return Ok(result);
                }
            }
        }
    }

    Err(EiTypeError::CharNotFound(ch))
}

/// Search a single key at a given layout for a character match.
fn search_key_for_char(
    ch: char,
    keymap: &xkb::Keymap,
    keycode: xkb::Keycode,
    keycode_raw: u32,
    layout: u32,
) -> Option<KeyMatch> {
    let num_levels = keymap.num_levels_for_key(keycode, layout);

    for level in 0..num_levels {
        let syms = keymap.key_get_syms_by_level(keycode, layout, level);

        for sym in syms {
            let sym_raw: u32 = (*sym).into();
            if let Some(sym_char) = keysym_to_char(sym_raw) {
                if sym_char == ch {
                    return Some(KeyMatch {
                        evdev_keycode: keycode_raw - 8,
                        layout,
                        level,
                    });
                }
            }
        }
    }

    None
}

/// Translate a `KeyMatch` into the modifier keycodes that must be held to reach
/// its level.
///
/// Asks libxkbcommon (`xkb_keymap_key_get_mods_for_level`) for the modifier-mask
/// candidates that produce the requested level on this specific key, then picks
/// the simplest mask that resolves entirely to modifier keys we know how to press
/// (Shift / Control / Mod1=Alt / Mod4=Super / Mod5=AltGr).
///
/// Masks containing Lock (caps lock), Mod2 (typically NumLock), or Mod3 are
/// rejected so we never toggle locking state to type a single character.
///
/// `keymap_mod_keycodes` maps an xkb real-modifier name (e.g. "Mod5") to the
/// evdev keycode of a key that produces that modifier *in this specific keymap* —
/// see `build_keymap_modifier_map`. This is what makes the function correct under
/// xkb-options like `lv3:ralt_alt` that move ISO_Level3_Shift off Right Alt.
fn modifier_keycodes_for_match(
    keymap: &xkb::Keymap,
    m: &KeyMatch,
    keymap_mod_keycodes: &HashMap<String, u32>,
) -> Vec<u32> {
    if m.level == 0 {
        return Vec::new();
    }

    let xkb_keycode = xkb::Keycode::new(m.evdev_keycode + 8);
    let mut masks = [xkb::ModMask::default(); 8];
    let n = keymap.key_get_mods_for_level(xkb_keycode, m.layout, m.level, &mut masks);
    if n == 0 {
        return Vec::new();
    }

    // Among acceptable masks, prefer the one with the fewest modifier keys.
    let mut best: Option<Vec<u32>> = None;
    for &mask in &masks[..n] {
        if let Some(keycodes) = mask_to_modifier_keycodes(mask, keymap, keymap_mod_keycodes) {
            match &best {
                Some(b) if b.len() <= keycodes.len() => {}
                _ => best = Some(keycodes),
            }
        }
    }
    best.unwrap_or_default()
}

/// Convert one xkb modifier mask into the list of evdev keycodes we'd press to
/// produce it. Returns `None` if the mask contains a modifier we don't support
/// (Lock, Mod2, Mod3, or any unmapped name) so the caller can try a different mask.
///
/// Looks up keycodes via `keymap_mod_keycodes`, which was built from this exact
/// keymap, so e.g. with `lv3:ralt_alt` set we'll resolve Mod5 to the Menu key
/// rather than the hardcoded Right Alt.
fn mask_to_modifier_keycodes(
    mask: xkb::ModMask,
    keymap: &xkb::Keymap,
    keymap_mod_keycodes: &HashMap<String, u32>,
) -> Option<Vec<u32>> {
    let num_mods = keymap.num_mods();
    let mut keycodes = Vec::new();
    for idx in 0..num_mods {
        if mask & (1 << idx) == 0 {
            continue;
        }
        let mod_name = keymap.mod_get_name(idx);
        match mod_name {
            "Shift" | "Control" | "Mod1" | "Mod4" | "Mod5" => {}
            _ => return None,
        }
        let kc = keymap_mod_keycodes.get(mod_name).copied()?;
        keycodes.push(kc);
    }
    Some(keycodes)
}

/// Find the evdev keycode of a key that, when pressed, produces the given
/// real-modifier index in this keymap.
///
/// Walks the keycode range and uses `xkb_state` to simulate a press, then checks
/// whether the requested modifier bit became active. This honors the keymap's
/// modmap (including remappings from xkb-options), so the result is always valid
/// for the actual keymap in use — not a hardcoded assumption like "AltGr is RAlt".
///
/// Two heuristics are needed to pick the *right* keycode when several produce
/// the same modifier:
///
/// 1. xkb's standard `evdev` keycodes file aliases low-numbered phantom keycodes
///    (e.g. evdev 84 for ISO_Level3_Shift) alongside the real physical keys
///    (e.g. RAlt=100, Menu=127). The phantoms share the modifier-keysym name but
///    aren't reachable on physical hardware, so we group hits by their level-0
///    keysym name and keep only the highest keycode per group — that filters
///    phantoms.
/// 2. Among distinct physical modifier keys (e.g. `Shift_L`=42 vs `Shift_R`=54),
///    we pick the lowest keycode — Left variants are conventionally lower-numbered
///    and are the more common choice for synthesized input.
fn find_keycode_for_modifier(keymap: &xkb::Keymap, mod_idx: xkb::ModIndex) -> Option<u32> {
    if mod_idx == xkb::MOD_INVALID {
        return None;
    }
    let target_bit = 1u32 << mod_idx;
    let min: u32 = keymap.min_keycode().into();
    let max: u32 = keymap.max_keycode().into();

    // Per keysym name, track the highest keycode that produces this modifier.
    // Highest wins because xkb's phantom aliases are low-numbered.
    let mut by_keysym: HashMap<String, u32> = HashMap::new();
    for kc_raw in min..=max {
        let kc = xkb::Keycode::new(kc_raw);
        let mut state = xkb::State::new(keymap);
        state.update_key(kc, xkb::KeyDirection::Down);
        let mods = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        if mods & target_bit == 0 {
            continue;
        }
        let level0_syms = keymap.key_get_syms_by_level(kc, 0, 0);
        let sym_name = level0_syms
            .first()
            .map(|s| xkb::keysym_get_name(*s))
            .unwrap_or_default();
        let evdev = kc_raw - 8;
        by_keysym
            .entry(sym_name)
            .and_modify(|e| {
                if evdev > *e {
                    *e = evdev;
                }
            })
            .or_insert(evdev);
    }

    // Lowest among distinct physical keys → typically the Left variant.
    by_keysym.values().copied().min()
}

/// Resolve the set of real modifiers we care about (Shift, Control, Mod1, Mod4,
/// Mod5) to evdev keycodes for *this specific keymap*.
///
/// Modifiers that aren't bound to any key in the keymap are simply omitted —
/// `mask_to_modifier_keycodes` will then reject any mask requiring them.
fn build_keymap_modifier_map(keymap: &xkb::Keymap) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for name in ["Shift", "Control", "Mod1", "Mod4", "Mod5"] {
        let idx = keymap.mod_get_index(name);
        if let Some(kc) = find_keycode_for_modifier(keymap, idx) {
            map.insert(name.to_string(), kc);
        }
    }
    map
}

/// Convert an XKB keysym to a character
fn keysym_to_char(keysym: u32) -> Option<char> {
    // Map XK_Return to '\n' so callers can pass "\n" to press Enter.
    // xkb_keysym_to_utf32 returns '\r' (U+000D) for this keysym.
    if keysym == 0xff0d {
        return Some('\n');
    }
    let codepoint = xkb::keysym_to_utf32(xkb::Keysym::new(keysym));
    if codepoint == 0 {
        None
    } else {
        char::from_u32(codepoint)
    }
}

/// How long to wait after the keyboard resumes for the server's modifiers event,
/// which carries the active layout group. In practice it arrives within a few
/// milliseconds; if it doesn't arrive, eitype falls back to asking the desktop.
const LAYOUT_GROUP_WAIT: Duration = Duration::from_millis(100);

/// How long connecting waits for the keyboard to resume if the server pauses
/// it again after first resuming it. Connecting must not hang: whoever called
/// it may type as soon as it returns, maybe long after the user has moved on.
/// The public connect functions' docs and the README state this value.
const CONNECT_RESUME_TIMEOUT: Duration = Duration::from_secs(3);

/// How long to wait for a program that asks the desktop for the active layout.
const LAYOUT_QUERY_TIMEOUT: Duration = Duration::from_secs(1);

/// Like [`Command::output`](std::process::Command::output), but give up after
/// [`LAYOUT_QUERY_TIMEOUT`], so that a desktop that hangs doesn't hold up typing.
fn output_in_time(command: &mut std::process::Command) -> io::Result<std::process::Output> {
    let deadline = Instant::now() + LAYOUT_QUERY_TIMEOUT;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut finish = || {
        let stdout = read_in_time(child.stdout.take().expect("piped"), deadline)?;
        let stderr = read_in_time(child.stderr.take().expect("piped"), deadline)?;
        // It normally ends right after closing them.
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    };
    let result = finish();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Read until the other end is closed, or fail at `deadline`.
fn read_in_time(mut pipe: impl Read + AsFd, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let _ = poll_until(&mut [PollFd::new(&pipe, PollFlags::IN)], Some(deadline));
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match pipe.read(&mut buffer)? {
            0 => return Ok(data),
            count => data.extend_from_slice(&buffer[..count]),
        }
    }
}

/// Detect the active keyboard layout index using compositor-specific methods.
/// Dispatches based on `$XDG_CURRENT_DESKTOP` and `$SWAYSOCK` environment variables.
fn detect_active_layout_index() -> Option<u32> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();

    if desktop.contains("GNOME") || desktop.contains("Unity") {
        let result = detect_gnome_layout_index();
        if result.is_some() {
            return result;
        }
    } else if desktop.contains("KDE") {
        let result = detect_kde_layout_index();
        if result.is_some() {
            return result;
        }
    }

    if std::env::var("SWAYSOCK").is_ok() {
        let result = detect_sway_layout_index();
        if result.is_some() {
            return result;
        }
    }

    // If desktop wasn't recognized, try GNOME then KDE as generic fallbacks
    if !desktop.contains("GNOME") && !desktop.contains("Unity") && !desktop.contains("KDE") {
        if let Some(idx) = detect_gnome_layout_index() {
            return Some(idx);
        }
        if let Some(idx) = detect_kde_layout_index() {
            return Some(idx);
        }
    }

    None
}

/// Detect active layout index on GNOME by comparing `mru-sources` against `sources`.
///
/// The first entry in `mru-sources` is the currently active input source. We find its
/// position in the `sources` list, counting only `xkb` type sources (IBus sources don't
/// get their own XKB group).
fn detect_gnome_layout_index() -> Option<u32> {
    use std::process::Command;

    let mru_output = output_in_time(Command::new("gsettings").args([
        "get",
        "org.gnome.desktop.input-sources",
        "mru-sources",
    ]));

    let mru_output = match mru_output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => {
            warn!(
                "gsettings mru-sources failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return None;
        }
        Err(e) => {
            warn!("Failed to run gsettings: {}", e);
            return None;
        }
    };

    // mru-sources can be empty (@a(ss) []) if never switched
    if mru_output.starts_with("@") || mru_output == "[]" {
        debug!("mru-sources is empty, assuming layout index 0");
        return Some(0);
    }

    let sources_output = output_in_time(Command::new("gsettings").args([
        "get",
        "org.gnome.desktop.input-sources",
        "sources",
    ]));

    let sources_output = match sources_output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => {
            warn!(
                "gsettings sources failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return None;
        }
        Err(e) => {
            warn!("Failed to run gsettings for sources: {}", e);
            return None;
        }
    };

    let mru_entries = parse_gnome_input_sources(&mru_output);
    let source_entries = parse_gnome_input_sources(&sources_output);

    if mru_entries.is_empty() || source_entries.is_empty() {
        warn!(
            "Failed to parse GNOME input sources: mru={:?}, sources={:?}",
            mru_output, sources_output
        );
        return None;
    }

    let active = &mru_entries[0];

    // Find the position of the active source in the sources list,
    // counting only xkb sources (IBus engines don't get their own XKB group).
    let mut xkb_index = 0u32;
    for entry in &source_entries {
        if entry.0 == "xkb" {
            if entry == active {
                info!(
                    "GNOME: detected active layout '{}' at XKB group index {}",
                    active.1, xkb_index
                );
                return Some(xkb_index);
            }
            xkb_index += 1;
        } else if entry == active {
            // Active source is an IBus engine, not an XKB layout — use group 0
            info!(
                "GNOME: active source '{}' is IBus, using XKB group index 0",
                active.1
            );
            return Some(0);
        }
    }

    warn!(
        "GNOME: active source {:?} not found in sources list {:?}",
        active, source_entries
    );
    None
}

/// Parse GNOME GVariant input source list format.
/// Input: `[('xkb', 'us+dvp'), ('xkb', 'us')]`
/// Output: `vec![("xkb", "us+dvp"), ("xkb", "us")]`
fn parse_gnome_input_sources(input: &str) -> Vec<(String, String)> {
    let trimmed = input.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut results = Vec::new();
    // Split on "), (" to separate entries, handling the surrounding parens/quotes
    for entry in trimmed.split("), (") {
        let entry = entry.trim().trim_start_matches('(').trim_end_matches(')');
        // entry is now: 'type', 'id'
        let parts: Vec<&str> = entry.splitn(2, ", ").collect();
        if parts.len() == 2 {
            let source_type = parts[0].trim().trim_matches('\'');
            let source_id = parts[1].trim().trim_matches('\'');
            results.push((source_type.to_string(), source_id.to_string()));
        }
    }
    results
}

/// Detect active layout index on KDE Plasma via D-Bus.
fn detect_kde_layout_index() -> Option<u32> {
    use std::process::Command;

    // Try qdbus6 first (Plasma 6 / Qt6), then qdbus (Plasma 5 / Qt5)
    for cmd in &["qdbus6", "qdbus"] {
        let output = output_in_time(Command::new(cmd).args([
            "org.kde.keyboard",
            "/Layouts",
            "org.kde.KeyboardLayouts.getLayout",
        ]));

        // The other programs would wait for the same answer.
        if matches!(&output, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
            warn!("KDE didn't say which layout is active");
            return None;
        }
        if let Ok(o) = output {
            if o.status.success() {
                let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if let Ok(idx) = text.parse::<u32>() {
                    info!("KDE: detected active layout index {} via {}", idx, cmd);
                    return Some(idx);
                }
            }
        }
    }

    // Fall back to dbus-send (no Qt dependency)
    let output = output_in_time(Command::new("dbus-send").args([
        "--session",
        "--print-reply",
        "--dest=org.kde.keyboard",
        "/Layouts",
        "org.kde.KeyboardLayouts.getLayout",
    ]));

    match output {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            // dbus-send output format: "   int32 1\n"
            for line in text.lines() {
                let line = line.trim();
                if let Some(val) = line
                    .strip_prefix("int32 ")
                    .or_else(|| line.strip_prefix("uint32 "))
                {
                    if let Ok(idx) = val.trim().parse::<u32>() {
                        info!("KDE: detected active layout index {} via dbus-send", idx);
                        return Some(idx);
                    }
                }
            }
            warn!("KDE: could not parse dbus-send output: {}", text.trim());
            None
        }
        Ok(_) => {
            debug!("KDE keyboard D-Bus service not available");
            None
        }
        Err(e) => {
            warn!("Failed to run dbus-send: {}", e);
            None
        }
    }
}

/// Detect active layout index on Sway via `swaymsg -t get_inputs`.
fn detect_sway_layout_index() -> Option<u32> {
    use std::process::Command;

    let output = output_in_time(Command::new("swaymsg").args(["-t", "get_inputs", "--raw"]));

    let output = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        Ok(o) => {
            warn!(
                "swaymsg failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return None;
        }
        Err(e) => {
            warn!("Failed to run swaymsg: {}", e);
            return None;
        }
    };

    // Parse JSON without adding serde_json dependency.
    // Look for keyboard devices and extract xkb_active_layout_index.
    // We find the first keyboard device's layout index.
    parse_sway_layout_index(&output)
}

/// Extract `xkb_active_layout_index` from swaymsg JSON output.
/// Uses simple string matching to avoid adding serde_json as a dependency.
fn parse_sway_layout_index(json: &str) -> Option<u32> {
    // Strategy: find blocks containing `"type": "keyboard"` and extract
    // `xkb_active_layout_index` from the same object.
    //
    // We look for xkb_active_layout_index near a keyboard type indicator.
    // Since swaymsg returns a flat array of input devices, we scan for
    // the pattern in order.
    let mut in_keyboard = false;

    for line in json.lines() {
        let trimmed = line.trim();

        if trimmed.contains("\"type\"") && trimmed.contains("\"keyboard\"") {
            in_keyboard = true;
        } else if in_keyboard && trimmed.contains("\"type\"") {
            // Moved past the keyboard device into another device type
            in_keyboard = false;
        }

        if in_keyboard {
            if let Some(idx_str) = trimmed.strip_prefix("\"xkb_active_layout_index\":") {
                let idx_str = idx_str.trim().trim_end_matches(',');
                if let Ok(idx) = idx_str.trim().parse::<u32>() {
                    info!("Sway: detected active layout index {}", idx);
                    return Some(idx);
                }
            }
        }
    }

    warn!("Sway: no keyboard device with xkb_active_layout_index found");
    None
}

/// Get current timestamp in microseconds
fn get_timestamp() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_micros() as u64
}

// ============================================================================
// Connection Functions
// ============================================================================

/// Connect to EI via the XDG RemoteDesktop portal.
/// Returns the stream and optionally a new restore token for future sessions.
fn connect_via_portal(
    restore_token: Option<&str>,
) -> Result<(UnixStream, Option<String>), EiTypeError> {
    use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
    use ashpd::desktop::PersistMode;

    info!("Connecting via XDG RemoteDesktop portal...");
    if restore_token.is_some() {
        info!("Using saved restore token for session persistence");
    }

    // Use global runtime to avoid DBus connection issues when runtime is dropped.
    // Creating a new runtime per connection causes zbus to leave stale state
    // that blocks subsequent connections.
    let rt = get_tokio_runtime();

    rt.block_on(async {
        let proxy = RemoteDesktop::new().await.map_err(|e| {
            EiTypeError::Connection(format!("Failed to create RemoteDesktop proxy: {}", e))
        })?;

        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(|e| EiTypeError::Connection(format!("Failed to create session: {}", e)))?;

        proxy
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD)
                    .set_restore_token(restore_token)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked),
            )
            .await
            .map_err(|e| EiTypeError::Connection(format!("Failed to select devices: {}", e)))?;

        let response = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(|e| EiTypeError::Connection(format!("Failed to start session: {}", e)))?
            .response()
            .map_err(|e| {
                EiTypeError::Connection(format!("Failed to get session response: {}", e))
            })?;

        let new_token = response.restore_token().map(|s| s.to_string());
        if new_token.is_some() {
            debug!("Received new restore token from portal");
        }

        let fd = proxy
            .connect_to_eis(&session, Default::default())
            .await
            .map_err(|e| EiTypeError::Connection(format!("Failed to connect to EIS: {}", e)))?;

        let stream = UnixStream::from(fd);
        stream
            .set_nonblocking(true)
            .map_err(|e| EiTypeError::Connection(format!("Failed to set non-blocking: {}", e)))?;

        Ok((stream, new_token))
    })
}

/// Connect to EI via socket
fn connect_via_socket(path: &Path) -> Result<UnixStream, EiTypeError> {
    info!("Connecting to socket: {:?}", path);

    let stream = UnixStream::connect(path).map_err(|e| {
        EiTypeError::Connection(format!("Failed to connect to socket {:?}: {}", path, e))
    })?;

    stream
        .set_nonblocking(true)
        .map_err(|e| EiTypeError::Connection(format!("Failed to set non-blocking: {}", e)))?;

    Ok(stream)
}

// ============================================================================
// Keymap Selection
// ============================================================================

/// Where the keymap that turns characters into keycodes comes from.
///
/// `S` is the server's keymap (`&reis::event::Keymap` in practice). It is generic
/// so the precedence can be unit-tested without an EI connection.
#[derive(Debug, PartialEq, Eq)]
enum KeymapSource<S> {
    /// The keymap the EI server provided for the keyboard device.
    Server(S),
    /// A keymap compiled from the XKB settings in [`EiTypeConfig`].
    Config,
    /// The system default XKB keymap.
    SystemDefault,
}

/// Decide which keymap to use, plus the warning to log when that means ignoring
/// XKB settings from the config.
///
/// EI is server-keymap-authoritative: the server interprets every keycode with its
/// own keymap, and a sender client has no way to upload a different one. A keymap
/// built from the config can therefore only match the server's, or make eitype
/// send keys that type the wrong characters. So the server keymap always wins, and
/// the config is only a fallback for servers that provide no keymap.
fn choose_keymap_source<S>(
    server_keymap: Option<S>,
    config: &EiTypeConfig,
) -> (KeymapSource<S>, Option<String>) {
    match server_keymap {
        Some(keymap) => {
            let warning = config.is_specified().then(|| {
                format!(
                    "Ignoring XKB settings {}: the EI server provided a keymap, and the \
                     compositor interprets every key with it, so these settings only apply \
                     when the server provides none. To choose among the server keymap's \
                     layouts, use --layout-index (EiTypeConfig.layout_index).",
                    config.describe_xkb_settings()
                )
            });
            (KeymapSource::Server(keymap), warning)
        }
        None if config.is_specified() => (KeymapSource::Config, None),
        None => (KeymapSource::SystemDefault, None),
    }
}

/// Compile the keymap the EI server provided for the keyboard device.
fn compile_server_keymap(
    xkb_context: &xkb::Context,
    keymap_info: &reis::event::Keymap,
) -> Result<xkb::Keymap, EiTypeError> {
    use std::os::fd::AsFd;
    let keymap = compile_keymap_from_fd(xkb_context, keymap_info.fd.as_fd(), keymap_info.size)?;

    let num_layouts = keymap.num_layouts();
    if num_layouts > 0 {
        let layout_name = keymap.layout_get_name(0);
        info!(
            "Keymap loaded from EI server: layout=\"{}\" ({} layout(s) available)",
            layout_name, num_layouts
        );
        for i in 0..num_layouts {
            debug!("  Layout {}: \"{}\"", i, keymap.layout_get_name(i));
        }
    } else {
        info!("Keymap loaded from EI server (no layout name available)");
    }

    Ok(keymap)
}

/// Compile an XKB (text v1) keymap of `size` bytes shared through `fd`, which is
/// how the EI server sends its keymap. `fd` is duplicated, so the caller keeps it.
fn compile_keymap_from_fd(
    xkb_context: &xkb::Context,
    fd: std::os::fd::BorrowedFd<'_>,
    size: u32,
) -> Result<xkb::Keymap, EiTypeError> {
    use std::os::fd::FromRawFd;
    use std::os::fd::IntoRawFd;
    let fd_dup = rustix::io::dup(fd)
        .map_err(|e| EiTypeError::Keymap(format!("Failed to duplicate keymap fd: {}", e)))?;
    let owned_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd_dup.into_raw_fd()) };

    unsafe {
        xkb::Keymap::new_from_fd(
            xkb_context,
            owned_fd,
            size as usize,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
    }
    .map_err(|e| EiTypeError::Keymap(format!("Failed to read keymap from fd: {}", e)))?
    .ok_or_else(|| EiTypeError::Keymap("Failed to compile keymap".to_string()))
}

/// Compile a keymap from the XKB settings in `config`.
fn compile_config_keymap(
    xkb_context: &xkb::Context,
    config: &EiTypeConfig,
) -> Result<xkb::Keymap, EiTypeError> {
    info!(
        "EI server provided no keymap; loading keymap from configuration: {}",
        config.describe_xkb_settings()
    );

    xkb::Keymap::new_from_names(
        xkb_context,
        "",
        config.model.as_deref().unwrap_or(""),
        config.layout.as_deref().unwrap_or(""),
        config.variant.as_deref().unwrap_or(""),
        config.options.clone(),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| EiTypeError::Keymap("Failed to load keymap from configuration".to_string()))
}

/// Compile the system default XKB keymap.
fn compile_default_keymap(xkb_context: &xkb::Context) -> Result<xkb::Keymap, EiTypeError> {
    info!("EI server provided no keymap; loading system default keymap");

    xkb::Keymap::new_from_names(
        xkb_context,
        "",
        "",
        "",
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| EiTypeError::Keymap("Failed to load system default keymap".to_string()))
}

// ============================================================================
// Main EiType Struct
// ============================================================================

/// How long [`EiType::close`] waits for the EI server to process the last keys.
/// It normally answers within a few milliseconds; the limit only keeps a server
/// that is stuck from blocking the caller forever.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Main interface for typing text via EI protocol.
///
/// # Thread safety
///
/// `EiType` is `Send + Sync`: safe to create on one thread and use from another
/// (e.g. a thread pool). The non-thread-safe xkbcommon objects are held behind an
/// internal lock, so access is serialized automatically. See the crate-level docs
/// for the one caveat (concurrent typing interleaves keystrokes).
pub struct EiType {
    connection: reis::event::Connection,
    /// The EI socket, read after setup to keep up with server events (see the
    /// `session` module), and when closing to wait for the server.
    context: ei::Context,
    device: ei::Device,
    keyboard: ei::Keyboard,
    /// Devices the server added after connecting. One of them takes over if the
    /// server removes `device`, unless `removed_in_use`.
    added_devices: Vec<AddedDevice>,
    /// When `device` was found to be removed, until another one takes over.
    removed_at: Option<Instant>,
    /// Whether a `Serviced` has sent keys and isn't finished yet.
    typing: bool,
    /// Whether the server removed `device` while keys were being sent or held.
    removed_in_use: bool,
    config: EiTypeConfig,
    /// xkb keymap + state, behind a lock so `EiType` can be `Send + Sync`
    /// despite xkbcommon's non-atomic refcounting. See [`KeymapState`].
    keymap: Mutex<KeymapState>,
    key_to_keycode: HashMap<String, u32>,
    /// Real-modifier name (e.g. "Mod5") -> evdev keycode that produces it,
    /// derived from the active keymap's modmap. Populated by `install_keymap`.
    keymap_mod_keycodes: HashMap<String, u32>,
    delay: Duration,
    held_modifiers: Vec<u32>,
    sequence: u32,
    /// Serial of the most recent server event, sent back with requests.
    serial: u32,
    layout_index: u32,
    /// Where `layout_index` came from, and so whether server events may change it.
    layout_source: LayoutSource,
    /// Until when the desktop's last answer about the active layout is used.
    desktop_answer_until: Option<Instant>,
    /// Whether the keyboard device currently accepts events.
    device_state: DeviceState,
    /// Track whether close() has been called to avoid double-close
    closed: bool,
}

/// The xkb keymap and state, which wrap xkbcommon C objects.
///
/// These are stored together behind an `EiType`-owned `Mutex` so that the rest of
/// `EiType` can be `Send + Sync`. xkbcommon uses non-atomic reference counting, so
/// the objects are not thread-safe on their own; keeping every access behind the
/// lock guarantees they are never touched from two threads at once.
#[derive(Default)]
struct KeymapState {
    keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
}

// SAFETY: `KeymapState` holds `xkb::Keymap`/`xkb::State`, which are `!Send` because
// xkbcommon refcounts its C objects non-atomically. They are only ever reached
// through `EiType::keymap` (a `Mutex`), so all access — including the final `Drop`
// of these objects — is serialized and never concurrent. Under that invariant it is
// sound to move them between threads, which is what `Send` asserts. We do not need
// (or claim) `Sync` for `KeymapState`: `Mutex<KeymapState>` is `Sync` purely from
// `KeymapState: Send`, and the lock is what provides the actual synchronization.
unsafe impl Send for KeymapState {}

// Compile-time guarantee that `EiType` is `Send + Sync`. PyO3 requires a (non-
// `unsendable`) `#[pyclass]` to be `Send + Sync`; this is what lets the typer be
// handed to a different thread (e.g. a `ThreadPoolExecutor` worker) instead of
// panicking with "unsendable, but sent to another thread". If a future field
// reintroduces `!Send`/`!Sync`-ness, this assertion fails to build.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EiType>();
};

impl EiType {
    /// Connect via the XDG RemoteDesktop portal (simple version, no token management)
    ///
    /// Fails if the server pauses the keyboard while connecting and doesn't
    /// resume it within 3 seconds.
    pub fn connect_portal(config: EiTypeConfig) -> Result<Self, EiTypeError> {
        let (eitype, _token) = Self::connect_portal_with_token(config, None)?;
        Ok(eitype)
    }

    /// Connect via the XDG RemoteDesktop portal with token support.
    ///
    /// If `restore_token` is provided and valid, the portal will skip the authorization dialog.
    /// Returns the EiType instance and optionally a new restore token to save for future use.
    ///
    /// Fails if the server pauses the keyboard while connecting and doesn't
    /// resume it within 3 seconds.
    pub fn connect_portal_with_token(
        config: EiTypeConfig,
        restore_token: Option<&str>,
    ) -> Result<(Self, Option<String>), EiTypeError> {
        let (stream, new_token) = connect_via_portal(restore_token)?;
        let eitype = Self::from_stream(stream, config)?;
        Ok((eitype, new_token))
    }

    /// Connect via a Unix socket (for testing or direct EIS connections)
    ///
    /// Fails if the server pauses the keyboard while connecting and doesn't
    /// resume it within 3 seconds.
    pub fn connect_socket(path: &Path, config: EiTypeConfig) -> Result<Self, EiTypeError> {
        let stream = connect_via_socket(path)?;
        Self::from_stream(stream, config)
    }

    /// Internal: create EiType from an already-connected stream
    fn from_stream(stream: UnixStream, config: EiTypeConfig) -> Result<Self, EiTypeError> {
        let context = ei::Context::new(stream)
            .map_err(|e| EiTypeError::Connection(format!("Failed to create EI context: {}", e)))?;

        info!("Performing handshake...");
        let mut events = SetupEvents::handshake(&context, "eitype")?;
        let connection = events.connection().clone();

        info!("Connected! Waiting for devices...");

        // Process events until we get a keyboard device
        let mut result: Option<(reis::event::Device, ei::Keyboard)> = None;
        // The active layout group, if the server reports it before resuming the keyboard
        let mut reported_group: Option<(reis::event::Device, u32)> = None;

        while let Some(event) = events.next_event()? {
            trace!("Received event: {:?}", event);

            match event {
                EiEvent::Disconnected(disconnected) => {
                    let reason = disconnected.reason;
                    let explanation = disconnected.explanation.as_deref().unwrap_or_default();
                    error!("Disconnected: {:?} - {}", reason, explanation);
                    return Err(EiTypeError::Connection(
                        "Disconnected from EI server".to_string(),
                    ));
                }

                EiEvent::SeatAdded(seat_added) => {
                    let seat = &seat_added.seat;
                    debug!("Seat added: {:?}", seat.name());
                    seat.bind_capabilities(DeviceCapability::Keyboard.into());
                    connection
                        .flush()
                        .map_err(|e| EiTypeError::Connection(e.to_string()))?;
                }

                EiEvent::DeviceAdded(device_added) => {
                    let device = &device_added.device;
                    debug!("Device added: {:?}", device.name());
                    report_device_ready(device.device());
                    connection
                        .flush()
                        .map_err(|e| EiTypeError::Connection(e.to_string()))?;
                }

                EiEvent::DeviceResumed(device_resumed) => {
                    let device = device_resumed.device.clone();
                    debug!("Device resumed: {:?}", device.name());

                    if let Some(keyboard) = device.interface::<ei::Keyboard>() {
                        info!("Keyboard device available: {:?}", device.name());
                        result = Some((device, keyboard));
                        break;
                    }
                }

                EiEvent::DevicePaused(paused) => {
                    debug!("Device paused: {:?}", paused.device.name());
                }

                EiEvent::KeyboardModifiers(modifiers) => {
                    debug!(
                        "Layout group {} reported for {:?}",
                        modifiers.group,
                        modifiers.device.name()
                    );
                    reported_group = Some((modifiers.device, modifiers.group));
                }

                EiEvent::DeviceRemoved(removed) => {
                    debug!("Device removed: {:?}", removed.device.name());
                }

                _ => {
                    trace!("Other event");
                }
            }
        }

        let (device, keyboard) = result.ok_or(EiTypeError::NoKeyboard)?;
        // `events` has handed over everything it converted; messages after the
        // keyboard's resume are handled by `dispatch_events` from here on.
        drop(events);
        let serial = connection.serial();

        let reported_group = reported_group
            .filter(|(reported, _)| *reported == device)
            .map(|(_, group)| group);
        let (layout_index, layout_source) = match (config.layout_index, reported_group) {
            (Some(index), _) => (index, LayoutSource::Explicit),
            (None, Some(group)) => {
                info!("Auto-detected active layout group: {}", group);
                (group, LayoutSource::Server)
            }
            (None, None) => (0, LayoutSource::Unknown),
        };

        let mut eitype = Self {
            connection,
            context,
            device: device.device().clone(),
            keyboard,
            added_devices: Vec::new(),
            removed_at: None,
            typing: false,
            removed_in_use: false,
            keymap: Mutex::new(KeymapState::default()),
            key_to_keycode: build_key_to_keycode_map(),
            keymap_mod_keycodes: HashMap::new(),
            delay: Duration::from_millis(config.delay_ms),
            config,
            held_modifiers: Vec::new(),
            sequence: 1,
            serial,
            layout_index,
            layout_source,
            desktop_answer_until: None,
            device_state: DeviceState::Resumed,
            closed: false,
        };

        // Before handling more events, as they may bring another keyboard with
        // its own keymap.
        eitype.setup_keymap(device.keymap())?;

        // Setup stopped at the keyboard's resume, but the same read may have
        // brought more (a ping, the layout group, a pause): handle it now, as the
        // socket won't show it as readable again.
        eitype.dispatch_events()?;

        eitype.find_layout_group()?;

        // Start emulating, once the keyboard resumes if the server paused it again
        if !eitype.wait_until_ready(Some(Instant::now() + CONNECT_RESUME_TIMEOUT))? {
            return Err(EiTypeError::Connection(format!(
                "The EI server paused the keyboard while connecting and didn't resume it within {}s",
                CONNECT_RESUME_TIMEOUT.as_secs()
            )));
        }

        Ok(eitype)
    }

    /// Install a freshly-loaded keymap and recompute the modifier-keycode lookup.
    /// Centralizes the bookkeeping so every load path stays in sync.
    fn install_keymap(&mut self, keymap: xkb::Keymap, state: xkb::State) {
        self.keymap_mod_keycodes = build_keymap_modifier_map(&keymap);
        debug!(
            "Resolved modifier keycodes from keymap: {:?}",
            self.keymap_mod_keycodes
        );
        let ks = self.keymap.get_mut().unwrap_or_else(|e| e.into_inner());
        ks.keymap = Some(keymap);
        ks.xkb_state = Some(state);
    }

    /// Load the keymap used to turn characters into keycodes: the EI server's
    /// keymap if it provided one, else one built from the config, else the system
    /// default (see `choose_keymap_source`).
    fn setup_keymap(
        &mut self,
        server_keymap: Option<&reis::event::Keymap>,
    ) -> Result<(), EiTypeError> {
        let xkb_context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);

        let (source, warning) = choose_keymap_source(server_keymap, &self.config);
        if let Some(warning) = warning {
            warn!("{}", warning);
        }

        let keymap = match source {
            KeymapSource::Server(keymap_info) => compile_server_keymap(&xkb_context, keymap_info)?,
            KeymapSource::Config => compile_config_keymap(&xkb_context, &self.config)?,
            KeymapSource::SystemDefault => compile_default_keymap(&xkb_context)?,
        };

        let state = xkb::State::new(&keymap);
        self.install_keymap(keymap, state);
        Ok(())
    }

    fn start_emulating(&mut self) -> Result<(), EiTypeError> {
        self.device.start_emulating(self.serial, self.sequence);
        self.sequence += 1;
        self.flush_with_retry()?;
        if self.device_state == DeviceState::Resumed {
            self.device_state = DeviceState::Emulating;
        }
        Ok(())
    }

    fn send_frame(&self) -> Result<(), EiTypeError> {
        let timestamp = get_timestamp();
        self.device.frame(self.serial, timestamp);
        self.flush_with_retry()
    }

    /// Flush the connection with retry logic for EAGAIN (WouldBlock) errors.
    ///
    /// When the socket buffer is full (common with long text input), flush()
    /// returns EAGAIN. Instead of failing immediately, we wait for the buffer
    /// to drain and retry.
    fn flush_with_retry(&self) -> Result<(), EiTypeError> {
        const MAX_RETRIES: u32 = 50;
        const INITIAL_DELAY_MS: u64 = 1;
        const MAX_DELAY_MS: u64 = 100;

        let mut retries = 0;
        let mut delay_ms = INITIAL_DELAY_MS;

        loop {
            match self.connection.flush() {
                Ok(()) => return Ok(()),
                Err(e) => {
                    // EWOULDBLOCK (the same errno as EAGAIN on Linux) means
                    // the socket buffer is full.
                    if e != rustix::io::Errno::WOULDBLOCK {
                        // Not a recoverable error, fail immediately
                        return Err(EiTypeError::Typing(e.to_string()));
                    }

                    retries += 1;
                    if retries > MAX_RETRIES {
                        return Err(EiTypeError::Typing(format!(
                            "Socket buffer full after {} retries: {}",
                            MAX_RETRIES, e
                        )));
                    }

                    trace!(
                        "Socket buffer full (EAGAIN), waiting {}ms before retry {}/{}",
                        delay_ms,
                        retries,
                        MAX_RETRIES
                    );

                    std::thread::sleep(Duration::from_millis(delay_ms));

                    // Exponential backoff with cap
                    delay_ms = (delay_ms * 2).min(MAX_DELAY_MS);
                }
            }
        }
    }

    fn press_key_internal(&self, keycode: u32) -> Result<(), EiTypeError> {
        trace!("Pressing key: {}", keycode);
        self.keyboard.key(keycode, KeyState::Press);
        self.send_frame()?;
        Ok(())
    }

    fn release_key_internal(&self, keycode: u32) -> Result<(), EiTypeError> {
        trace!("Releasing key: {}", keycode);
        self.keyboard.key(keycode, KeyState::Released);
        self.send_frame()?;
        Ok(())
    }

    fn type_char(&self, ch: char) -> Result<(), EiTypeError> {
        trace!("Typing character: {:?}", ch);
        tap_with(&mut Direct(self), Tap::Char(ch))
    }

    /// The keycode of a named key or modifier (e.g. "Return", "ctrl").
    fn keycode_for(&self, name: &str) -> Result<u32, EiTypeError> {
        self.key_to_keycode
            .get(&name.to_lowercase())
            .copied()
            .ok_or_else(|| EiTypeError::UnknownKey(name.to_string()))
    }

    /// Work out which key, and which modifiers, type `ch` on the active layout.
    fn resolve_char(&self, ch: char) -> Result<Keystroke, EiTypeError> {
        // Resolve the character to keycodes while holding the keymap lock, and
        // release it before any events are sent: sending never needs the
        // keymap, so the lock scope stays as small as possible.
        {
            let ks = self.keymap.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(keymap) = &ks.keymap {
                let key_match = find_keycode_for_char(ch, keymap, self.layout_index)?;
                let modifiers =
                    modifier_keycodes_for_match(keymap, &key_match, &self.keymap_mod_keycodes);
                return Ok(Keystroke {
                    modifiers,
                    keycode: key_match.evdev_keycode,
                });
            }
        }

        // Fallback when no keymap: use hardcoded QWERTY map
        let ch_lower = ch.to_ascii_lowercase();
        if let Some(&keycode) = self.key_to_keycode.get(&ch_lower.to_string()) {
            let modifiers = if ch.is_ascii_uppercase() {
                vec![self.key_to_keycode.get("shift").copied().unwrap_or(42)]
            } else {
                Vec::new()
            };
            Ok(Keystroke { modifiers, keycode })
        } else {
            warn!("Could not find keycode for character: {:?}", ch);
            Err(EiTypeError::CharNotFound(ch))
        }
    }

    /// Type a string of text
    ///
    /// This doesn't notice if the keyboard layout has changed since connecting, and
    /// then types the wrong characters or nothing. On a connection that stays open,
    /// use [`execute_action_serviced`](Self::execute_action_serviced) instead.
    pub fn type_text(&self, text: &str) -> Result<(), EiTypeError> {
        debug!("Typing text: {:?}", text);
        for ch in text.chars() {
            self.type_char(ch)?;
        }
        Ok(())
    }

    /// Press and release a special key (e.g., "Return", "Tab", "Escape")
    pub fn press_key(&self, key_name: &str) -> Result<(), EiTypeError> {
        let keycode = self.keycode_for(key_name)?;
        debug!("Pressing special key: {} (keycode {})", key_name, keycode);
        tap_with(&mut Direct(self), Tap::Key(keycode))
    }

    /// Hold a modifier key (will be released when release_modifiers is called)
    pub fn hold_modifier(&mut self, mod_name: &str) -> Result<(), EiTypeError> {
        let keycode = self.keycode_for(mod_name)?;
        debug!("Holding modifier: {} (keycode {})", mod_name, keycode);
        self.press_key_internal(keycode)?;
        self.held_modifiers.push(keycode);
        Ok(())
    }

    /// Press and release a modifier key (like a regular key press)
    pub fn press_modifier(&self, mod_name: &str) -> Result<(), EiTypeError> {
        let keycode = self.keycode_for(mod_name)?;
        debug!("Pressing modifier: {} (keycode {})", mod_name, keycode);
        tap_with(&mut Direct(self), Tap::Key(keycode))
    }

    /// Release all held modifiers
    ///
    /// If the server has paused or removed the keyboard since (which only
    /// [`type_stream`](Self::type_stream) and
    /// [`execute_action_serviced`](Self::execute_action_serviced) notice), the
    /// server has already released them, so nothing is sent.
    pub fn release_modifiers(&mut self) -> Result<(), EiTypeError> {
        if self.device_state != DeviceState::Emulating {
            debug!("Keyboard not emulating; held modifiers were released by the server");
            self.held_modifiers.clear();
            return Ok(());
        }
        for keycode in self.held_modifiers.drain(..).rev().collect::<Vec<_>>() {
            debug!("Releasing held modifier keycode {}", keycode);
            self.release_key_internal(keycode)?;
        }
        Ok(())
    }

    /// Execute a single action.
    ///
    /// Modifiers held with [`Action::ModifierHold`] stay down until
    /// [`release_modifiers`](Self::release_modifiers) is called.
    pub fn execute_action(&mut self, action: &Action) -> Result<(), EiTypeError> {
        match action {
            Action::Type(text) => self.type_text(text),
            Action::Key(key_name) => self.press_key(key_name),
            Action::ModifierHold(mod_name) => self.hold_modifier(mod_name),
            Action::ModifierPress(mod_name) => self.press_modifier(mod_name),
        }
    }

    /// Execute a sequence of actions
    pub fn execute_actions(&mut self, actions: &[Action]) -> Result<(), EiTypeError> {
        info!("Executing {} actions", actions.len());

        for action in actions {
            self.execute_action(action)?;
        }

        // Release any held modifiers
        self.release_modifiers()?;

        Ok(())
    }

    /// Send everything still queued, then wait until the EI server has processed
    /// it, until `deadline` at the latest.
    ///
    /// `ei_connection.sync` asks the server for a callback, which it sends only
    /// after handling every earlier request.
    fn wait_for_server(&self, deadline: Instant) -> Result<(), EiTypeError> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        use rustix::io::Errno;

        let callback = self.connection.connection().sync(1);
        loop {
            // reis buffers all it reads, and the socket doesn't show as readable
            // for messages waiting there, so handle those before polling.
            while let Some(message) = self.context.pending_event() {
                match message {
                    PendingRequestResult::Request(ei::Event::Callback(
                        done,
                        ei::callback::Event::Done { .. },
                    )) if done == callback => return Ok(()),
                    PendingRequestResult::Request(ei::Event::Connection(
                        _,
                        ei::connection::Event::Ping { ping },
                    )) => ping.done(0), // Sent by the flush below.
                    PendingRequestResult::Request(ei::Event::Connection(
                        _,
                        ei::connection::Event::Disconnected { reason, .. },
                    )) => {
                        return Err(EiTypeError::Connection(format!(
                            "the EI server ended the session ({:?})",
                            reason
                        )));
                    }
                    PendingRequestResult::ParseError(e) => {
                        return Err(EiTypeError::Connection(e.to_string()))
                    }
                    other => trace!("Ignoring while closing: {:?}", other),
                }
            }

            // Not flush_with_retry(): its own waiting would ignore the deadline.
            // What doesn't fit in the socket yet stays queued for the next round.
            let interest = match self.connection.flush() {
                Ok(()) => PollFlags::IN,
                Err(e) if e.raw_os_error() == Errno::AGAIN.raw_os_error() => {
                    PollFlags::IN | PollFlags::OUT
                }
                Err(e) => return Err(EiTypeError::Connection(e.to_string())),
            };

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(EiTypeError::Connection(
                    "the EI server didn't answer in time".to_string(),
                ));
            }
            let remaining = Timespec {
                tv_sec: remaining.as_secs() as _,
                tv_nsec: remaining.subsec_nanos() as _,
            };
            match poll(
                &mut [PollFd::new(&self.context, interest)],
                Some(&remaining),
            ) {
                Ok(0) | Err(Errno::INTR) => continue,
                Ok(_) => {}
                Err(e) => return Err(EiTypeError::Connection(e.to_string())),
            }
            // Reads nothing, without an error, if the socket is only writable.
            self.context
                .read()
                .map_err(|e| EiTypeError::Connection(e.to_string()))?;
        }
    }

    /// Explicitly close the connection and release all resources.
    ///
    /// This method should be called when you're done with the EiType instance,
    /// especially before attempting to create a new connection. While the Drop
    /// implementation will clean up automatically, calling close() explicitly
    /// ensures proper cleanup and avoids potential issues with reconnection.
    ///
    /// It first waits until the EI server has processed every key sent, normally
    /// a few milliseconds and at most 5 seconds. Without that, a program that
    /// exits right after typing can lose the end of the text.
    ///
    /// After calling close(), this instance should not be used anymore.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;

        debug!("Closing EiType connection");

        // Release any held modifiers and stop emulating. These are only queued
        // here: wait_for_server sends them, so that one deadline covers it all.
        // If the server paused or removed the keyboard, it has done both itself.
        let held = std::mem::take(&mut self.held_modifiers);
        if self.device_state == DeviceState::Emulating {
            for keycode in held.into_iter().rev() {
                debug!("Releasing held modifier keycode {}", keycode);
                self.keyboard.key(keycode, KeyState::Released);
                self.device.frame(self.serial, get_timestamp());
            }
            self.device.stop_emulating(self.serial);
        }

        // Wait for the server to catch up: GNOME drops the keys it hasn't
        // processed yet when the process exits (#28).
        if let Err(e) = self.wait_for_server(Instant::now() + CLOSE_TIMEOUT) {
            warn!("The end of the typed text may be missing: {}", e);
        }

        // Send disconnect request to the EI server
        // This tells the server we're intentionally disconnecting
        self.connection.connection().disconnect();

        // Flush to ensure the disconnect message is sent
        let _ = self.connection.flush();

        debug!("EiType connection closed");
    }
}

impl Drop for EiType {
    fn drop(&mut self) {
        // Don't release or take the GIL here, unlike in PyEiType::close(): this may
        // run on a Rust thread that doesn't hold it, while whoever does waits for
        // this thread. So when Python drops the last reference without close(), its
        // other threads wait too.
        // Use close() which handles all cleanup including EI disconnect
        self.close();
    }
}

// ============================================================================
// Python Bindings
// ============================================================================

/// How long a thread that waits for its turn lets another one hold a modifier. The
/// limit only matters if release_modifiers() never comes.
#[cfg(feature = "python")]
const HOLD_PATIENCE: Duration = Duration::from_secs(2);

/// How long a call waits while the server has the keyboard paused, before it raises
/// an error. The docs in python/eitype and the README state this value.
#[cfg(feature = "python")]
const PAUSE_PATIENCE: Duration = Duration::from_secs(3);

/// A connection to an EI server, for typing text and pressing keys.
///
/// Several threads can use it. Each call waits for its turn, so texts don't get
/// mixed, and other Python threads run while one is in type_text() or close().
#[cfg(feature = "python")]
#[pyclass(name = "EiType", frozen)]
struct PyEiType {
    /// Only locked during a [`Turn`].
    typer: Mutex<EiType>,
    line: Mutex<Line>,
    line_moved: Condvar,
}

/// Who may use the connection.
///
/// Calls that belong together should stay together, as far as that's possible without
/// knowing which ones do. So a thread that waited only starts its turn once it has the
/// GIL, which the last one may keep for its next call, and once no modifier is held.
#[cfg(feature = "python")]
#[derive(Default)]
struct Line {
    /// Whether it's a thread's turn now.
    busy: bool,
    /// Whether a modifier was held when the last turn ended.
    holding: bool,
    /// Whether the thread whose turn it is closes the connection.
    closing: bool,
    /// The threads waiting for their turn, the next one first. Without an order, a
    /// thread that types in a loop could overtake the others many times.
    waiting: VecDeque<ThreadId>,
}

/// The right to use the connection, until this is dropped.
#[cfg(feature = "python")]
struct Turn<'a> {
    typer: MutexGuard<'a, EiType>,
    connection: &'a PyEiType,
}

#[cfg(feature = "python")]
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut line = self.connection.line();
        line.busy = false;
        line.holding = !self.typer.held_modifiers.is_empty();
        drop(line);
        self.connection.line_moved.notify_all();
    }
}

#[cfg(feature = "python")]
impl PyEiType {
    fn new(typer: EiType) -> Self {
        Self {
            typer: Mutex::new(typer),
            line: Mutex::default(),
            line_moved: Condvar::new(),
        }
    }

    /// Never wait for the GIL while holding this lock: the thread that has the GIL
    /// may be waiting for the lock.
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start_turn(&self, mut line: MutexGuard<'_, Line>) -> Turn<'_> {
        line.busy = true;
        drop(line);
        Turn {
            typer: self.typer.lock().unwrap_or_else(|e| e.into_inner()),
            connection: self,
        }
    }

    /// Get in line, and let other Python threads run until it's this one's turn. If a
    /// modifier is held then, give its thread up to `patience` to release it.
    fn wait_in_line(&self, py: Python<'_>, mut patience: Duration) -> Turn<'_> {
        let me = std::thread::current().id();
        self.line().waiting.push_back(me);
        loop {
            py.detach(|| {
                let line = self
                    .line_moved
                    .wait_while(self.line(), |line| {
                        line.busy || line.waiting.front() != Some(&me)
                    })
                    .unwrap_or_else(|e| e.into_inner());
                let start = Instant::now();
                let _ = self
                    .line_moved
                    .wait_timeout_while(line, patience, |line| line.holding);
                patience = patience.saturating_sub(start.elapsed());
            });
            // Until this thread had the GIL again, another one may have used the
            // connection.
            let mut line = self.line();
            if !line.busy && (!line.holding || patience.is_zero()) {
                line.waiting.pop_front();
                return self.start_turn(line);
            }
        }
    }

    /// Start a turn, now if possible. Raises an error if another thread is closing
    /// the connection, or does so before it's this thread's turn.
    ///
    /// With `overtake`, or while a modifier is held, a free connection is taken even
    /// if others are waiting. Such calls keep the GIL, so they can't shut the others
    /// out for long.
    fn turn(&self, py: Python<'_>, overtake: bool) -> PyResult<Turn<'_>> {
        let closing = || {
            pyo3::exceptions::PyRuntimeError::new_err("another thread is closing this connection")
        };
        let line = self.line();
        if line.closing {
            return Err(closing());
        }
        if !line.busy && (overtake || line.holding || line.waiting.is_empty()) {
            return Ok(self.start_turn(line));
        }
        drop(line);
        let turn = self.wait_in_line(py, HOLD_PATIENCE);
        if turn.typer.closed {
            return Err(closing());
        }
        Ok(turn)
    }

    /// Type, press a key or hold a modifier, without letting other Python threads run
    /// in between. They only do while this waits for a paused keyboard or asks the
    /// desktop for the active layout, which can both take long.
    fn run_with_gil(py: Python<'_>, typer: &mut EiType, action: &Action) -> PyResult<()> {
        if !typer.is_ready().map_err(to_py_error)? {
            py.detach(|| typer.wait_for_keyboard(Some(PAUSE_PATIENCE)))
                .map_err(to_py_error)?;
        }
        if matches!(action, Action::Type(_)) && typer.should_ask_desktop() {
            py.detach(|| typer.refresh_desktop_layout_group());
        }
        typer
            .run_serviced(action, Some(PAUSE_PATIENCE))
            .map_err(to_py_error)
    }

    /// Close the connection while other Python threads run. If one of them is
    /// closing it already, wait until it has.
    fn close_without_gil(&self, py: Python<'_>) {
        let mut turn = self.wait_in_line(py, Duration::ZERO);
        if !turn.typer.closed {
            self.line().closing = true;
            let typer = &mut *turn.typer;
            py.detach(|| typer.close());
            self.line().closing = false;
        }
    }
}

#[cfg(feature = "python")]
fn to_py_error(e: EiTypeError) -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(e.to_string())
}

#[cfg(feature = "python")]
#[pymethods]
impl PyEiType {
    /// Connect via the XDG RemoteDesktop portal (simple version)
    ///
    /// Other Python threads run meanwhile, also while the user is asked for permission.
    #[staticmethod]
    #[pyo3(signature = (config=None))]
    fn py_connect_portal(py: Python<'_>, config: Option<EiTypeConfig>) -> PyResult<Self> {
        let config = config.unwrap_or_default();
        py.detach(|| EiType::connect_portal(config))
            .map(Self::new)
            .map_err(to_py_error)
    }

    /// Connect via the XDG RemoteDesktop portal with token support
    #[staticmethod]
    #[pyo3(signature = (restore_token=None, config=None))]
    fn py_connect_portal_with_token(
        py: Python<'_>,
        restore_token: Option<&str>,
        config: Option<EiTypeConfig>,
    ) -> PyResult<(Self, Option<String>)> {
        let config = config.unwrap_or_default();
        py.detach(|| EiType::connect_portal_with_token(config, restore_token))
            .map(|(typer, token)| (Self::new(typer), token))
            .map_err(to_py_error)
    }

    /// Connect via a Unix socket
    #[staticmethod]
    #[pyo3(signature = (path, config=None))]
    fn py_connect_socket(
        py: Python<'_>,
        path: &str,
        config: Option<EiTypeConfig>,
    ) -> PyResult<Self> {
        let config = config.unwrap_or_default();
        py.detach(|| EiType::connect_socket(Path::new(path), config))
            .map(Self::new)
            .map_err(to_py_error)
    }

    /// Type a string of text.
    ///
    /// Other Python threads run meanwhile, except while a modifier is held: another
    /// thread's text must not get in before release_modifiers().
    fn type_text(&self, py: Python<'_>, text: &str) -> PyResult<()> {
        let mut turn = self.turn(py, false)?;
        let typer = &mut *turn.typer;
        typer.forget_desktop_answer();
        if typer.held_modifiers.is_empty() {
            let action = Action::Type(text.to_string());
            py.detach(|| typer.run_serviced(&action, Some(PAUSE_PATIENCE)))
                .map_err(to_py_error)
        } else {
            // One at a time, as the keyboard can also be paused in between.
            text.chars()
                .try_for_each(|ch| Self::run_with_gil(py, typer, &Action::Type(ch.to_string())))
        }
    }

    /// Press and release a special key
    fn press_key(&self, py: Python<'_>, key_name: &str) -> PyResult<()> {
        let action = Action::Key(key_name.to_string());
        Self::run_with_gil(py, &mut self.turn(py, true)?.typer, &action)
    }

    /// Hold a modifier key
    fn hold_modifier(&self, py: Python<'_>, mod_name: &str) -> PyResult<()> {
        let action = Action::ModifierHold(mod_name.to_string());
        Self::run_with_gil(py, &mut self.turn(py, true)?.typer, &action)
    }

    /// Press and release a modifier key
    fn press_modifier(&self, py: Python<'_>, mod_name: &str) -> PyResult<()> {
        let action = Action::ModifierPress(mod_name.to_string());
        Self::run_with_gil(py, &mut self.turn(py, true)?.typer, &action)
    }

    /// Release all held modifiers
    fn release_modifiers(&self, py: Python<'_>) -> PyResult<()> {
        let mut turn = self.turn(py, true)?;
        turn.typer.release_modifiers().map_err(to_py_error)
    }

    /// Close the connection and release all resources.
    ///
    /// This method should be called when you're done with the EiType instance,
    /// especially before attempting to create a new connection. While the
    /// destructor will clean up automatically, calling close() explicitly
    /// ensures proper cleanup and avoids potential issues with reconnection.
    ///
    /// It first waits until the EI server has processed every key sent, normally
    /// a few milliseconds and at most 5 seconds. Other Python threads keep
    /// running meanwhile, which they don't if the object is only deleted. If one
    /// of them also calls close(), that call returns once the connection is
    /// closed. The other methods raise a RuntimeError during the wait.
    ///
    /// If another thread is typing, close() lets it finish its text first.
    ///
    /// After calling close(), this instance should not be used anymore.
    fn close(&self, py: Python<'_>) {
        self.close_without_gil(py);
    }

    /// Context manager entry - returns self for use with `with` statement.
    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Context manager exit - closes the connection.
    ///
    /// This ensures proper cleanup when used with `with` statements:
    /// ```python
    /// with EiType.connect_portal() as typer:
    ///     typer.type_text("Hello!")
    /// # Connection is automatically closed here
    /// ```
    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close_without_gil(py);
        false // Don't suppress exceptions
    }
}

#[cfg(feature = "python")]
// Free-threaded Python turns the GIL back on for this module. Between hold_modifier()
// and release_modifiers(), it keeps out most texts from other threads.
#[pymodule(gil_used = true)]
fn eitype(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyEiType>()?;
    m.add_class::<EiTypeConfig>()?;
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_the_desktop_has_a_time_limit() {
        let sh = |script| output_in_time(std::process::Command::new("sh").args(["-c", script]));
        let answered = sh("echo 1; echo problem >&2; exit 3").unwrap();
        assert_eq!(answered.stdout, b"1\n");
        assert_eq!(answered.stderr, b"problem\n");
        assert_eq!(answered.status.code(), Some(3));

        // One that hangs, and one that also closes its output first.
        for script in ["exec sleep 30", "exec sleep 30 >&- 2>&-"] {
            let start = Instant::now();
            let error = sh(script).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(10));
        }
    }

    #[test]
    fn test_build_key_to_keycode_map_modifiers() {
        let map = build_key_to_keycode_map();
        assert_eq!(map.get("shift"), Some(&42));
        assert_eq!(map.get("ctrl"), Some(&29));
        assert_eq!(map.get("alt"), Some(&56));
        assert_eq!(map.get("super"), Some(&125));
    }

    #[test]
    fn test_build_key_to_keycode_map_special_keys() {
        let map = build_key_to_keycode_map();
        assert_eq!(map.get("escape"), Some(&1));
        assert_eq!(map.get("return"), Some(&28));
        assert_eq!(map.get("tab"), Some(&15));
        assert_eq!(map.get("space"), Some(&57));
    }

    #[test]
    fn test_build_key_to_keycode_map_letters() {
        let map = build_key_to_keycode_map();
        assert_eq!(map.get("a"), Some(&30));
        assert_eq!(map.get("z"), Some(&44));
    }

    #[test]
    fn test_keysym_to_char_ascii() {
        assert_eq!(keysym_to_char(0x20), Some(' '));
        assert_eq!(keysym_to_char(0x41), Some('A'));
        assert_eq!(keysym_to_char(0x61), Some('a'));
    }

    #[test]
    fn test_keysym_to_char_unicode() {
        assert_eq!(keysym_to_char(0x1000000 + 0x00e9), Some('é'));
    }

    #[test]
    fn test_keysym_to_char_cyrillic() {
        // Cyrillic_PE / Cyrillic_pe — regression test for issue #8
        assert_eq!(keysym_to_char(0x06f0), Some('П'));
        assert_eq!(keysym_to_char(0x06d0), Some('п'));
    }

    #[test]
    fn test_keysym_to_char_greek() {
        // Greek_alpha → α, Greek_ALPHA → Α
        assert_eq!(keysym_to_char(0x07e1), Some('α'));
        assert_eq!(keysym_to_char(0x07c1), Some('Α'));
    }

    #[test]
    fn test_keysym_to_char_special() {
        assert_eq!(keysym_to_char(0xff0d), Some('\n')); // XK_Return → '\n'
        assert_eq!(keysym_to_char(0xff09), Some('\t')); // XK_Tab
    }

    #[test]
    fn test_keysym_to_char_unmapped() {
        assert_eq!(keysym_to_char(0xffe1), None); // XK_Shift_L has no Unicode mapping
    }

    #[test]
    fn test_config_default() {
        let config = EiTypeConfig::default();
        assert!(config.layout.is_none());
        assert!(!config.is_specified());
    }

    #[test]
    fn test_config_is_specified() {
        let mut config = EiTypeConfig::default();
        assert!(!config.is_specified());

        config.layout = Some("us".to_string());
        assert!(config.is_specified());
    }

    #[test]
    fn test_config_is_specified_by_each_xkb_setting() {
        let configs = [
            EiTypeConfig {
                layout: Some("de".to_string()),
                ..Default::default()
            },
            EiTypeConfig {
                variant: Some("nodeadkeys".to_string()),
                ..Default::default()
            },
            EiTypeConfig {
                model: Some("pc105".to_string()),
                ..Default::default()
            },
            EiTypeConfig {
                options: Some("ctrl:nocaps".to_string()),
                ..Default::default()
            },
        ];
        for config in configs {
            assert!(config.is_specified(), "{:?}", config);
        }

        // layout_index and delay_ms are not XKB keymap settings.
        let config = EiTypeConfig {
            layout_index: Some(1),
            delay_ms: 10,
            ..Default::default()
        };
        assert!(!config.is_specified());
    }

    /// Stand-in for the EI server's keymap in `choose_keymap_source` tests.
    const SERVER_KEYMAP: &str = "server keymap";

    fn german_config() -> EiTypeConfig {
        EiTypeConfig {
            layout: Some("de".to_string()),
            variant: Some("nodeadkeys".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_keymap_source_server_keymap_overrides_config() {
        // Regression for issue #17: the server interprets keycodes with its own
        // keymap, so a keymap built from the config must not replace it...
        let (source, warning) = choose_keymap_source(Some(SERVER_KEYMAP), &german_config());
        assert_eq!(source, KeymapSource::Server(SERVER_KEYMAP));

        // ...and the ignored settings are named in a warning.
        let warning = warning.expect("ignored XKB settings should produce a warning");
        assert!(
            warning.contains(r#"layout="de", variant="nodeadkeys""#),
            "{}",
            warning
        );
        assert!(warning.contains("--layout-index"), "{}", warning);
    }

    #[test]
    fn test_keymap_source_config_without_server_keymap() {
        assert_eq!(
            choose_keymap_source(None::<&str>, &german_config()),
            (KeymapSource::Config, None)
        );
    }

    #[test]
    fn test_keymap_source_system_default_without_server_keymap_or_config() {
        assert_eq!(
            choose_keymap_source(None::<&str>, &EiTypeConfig::default()),
            (KeymapSource::SystemDefault, None)
        );
    }

    #[test]
    fn test_keymap_source_server_keymap_without_config() {
        assert_eq!(
            choose_keymap_source(Some(SERVER_KEYMAP), &EiTypeConfig::default()),
            (KeymapSource::Server(SERVER_KEYMAP), None)
        );
    }

    #[test]
    fn test_keymap_source_ignores_layout_index() {
        // layout_index applies to whichever keymap is chosen, including the
        // server's, so it neither selects the config keymap nor triggers the warning.
        let config = EiTypeConfig {
            layout_index: Some(1),
            ..Default::default()
        };
        assert_eq!(
            choose_keymap_source(Some(SERVER_KEYMAP), &config),
            (KeymapSource::Server(SERVER_KEYMAP), None)
        );
        assert_eq!(
            choose_keymap_source(None::<&str>, &config),
            (KeymapSource::SystemDefault, None)
        );
    }

    #[test]
    fn test_keymap_source_warning_names_every_ignored_setting() {
        let config = EiTypeConfig {
            layout: Some("us".to_string()),
            variant: Some("intl".to_string()),
            model: Some("pc105".to_string()),
            options: Some("ctrl:nocaps".to_string()),
            ..Default::default()
        };
        let (_, warning) = choose_keymap_source(Some(SERVER_KEYMAP), &config);
        let warning = warning.expect("ignored XKB settings should produce a warning");
        for setting in [
            r#"layout="us""#,
            r#"variant="intl""#,
            r#"model="pc105""#,
            r#"options="ctrl:nocaps""#,
        ] {
            assert!(
                warning.contains(setting),
                "missing {}: {}",
                setting,
                warning
            );
        }
    }

    #[test]
    fn test_compile_config_keymap_uses_layout_and_variant() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = compile_config_keymap(&context, &german_config())
            .expect("system xkb data required for this test (install xkeyboard-config)");
        assert_eq!(keymap.layout_get_name(0), "German (no dead keys)");
    }

    /// Put `contents` in an in-memory file, the way a compositor shares its keymap
    /// over EI, and return the file with its size.
    fn shared_keymap(contents: &[u8]) -> (std::fs::File, u32) {
        use std::io::Write;
        let fd = rustix::fs::memfd_create("eitype-test-keymap", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create failed");
        let mut file = std::fs::File::from(fd);
        file.write_all(contents).expect("failed to write keymap");
        let size = u32::try_from(contents.len()).expect("keymap too large");
        (file, size)
    }

    #[test]
    fn test_compile_keymap_from_fd_types_with_the_shared_keymap() {
        use std::os::fd::AsFd;
        // Share a serialized German keymap through an fd, NUL-terminated as
        // compositors send it, then resolve characters the way `type_char` does.
        let german = system_keymap("de", "");
        let text = german.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1) + "\0";
        let (file, size) = shared_keymap(text.as_bytes());
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = compile_keymap_from_fd(&context, file.as_fd(), size)
            .expect("a serialized keymap should compile");
        assert_eq!(keymap.layout_get_name(0), "German");
        let mod_keycodes = build_keymap_modifier_map(&keymap);

        // QWERTZ: 'z' is on the key US layouts label Y (evdev 21), with no modifiers.
        let z = find_keycode_for_char('z', &keymap, 0).expect("z should be found");
        assert_eq!((z.evdev_keycode, z.level), (21, 0));
        assert!(modifier_keycodes_for_match(&keymap, &z, &mod_keycodes).is_empty());

        // '@' is AltGr+Q: the Q key (evdev 16) at level 2, holding AltGr (evdev 100).
        let at = find_keycode_for_char('@', &keymap, 0).expect("@ should be found");
        assert_eq!((at.evdev_keycode, at.level), (16, 2));
        assert_eq!(
            modifier_keycodes_for_match(&keymap, &at, &mod_keycodes),
            vec![100]
        );
    }

    #[test]
    fn test_compile_keymap_from_fd_rejects_malformed_keymap() {
        use std::os::fd::AsFd;
        let mut context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        // The parse errors are expected; keep libxkbcommon from printing them.
        context.set_log_level(xkb::LogLevel::Critical);

        let malformed: [&[u8]; 3] = [b"xkb_keymap { not a keymap\0", b"\0", b""];
        for contents in malformed {
            let (file, size) = shared_keymap(contents);
            let result = compile_keymap_from_fd(&context, file.as_fd(), size);
            assert!(
                matches!(result, Err(EiTypeError::Keymap(_))),
                "{:?} should fail to compile",
                String::from_utf8_lossy(contents)
            );
        }
    }

    #[test]
    fn test_get_timestamp_monotonic() {
        let t1 = get_timestamp();
        std::thread::sleep(std::time::Duration::from_millis(1));
        let t2 = get_timestamp();
        assert!(t2 >= t1);
    }

    #[test]
    fn test_exponential_backoff_calculation() {
        // Verify the backoff formula used in flush_with_retry():
        // delay_ms = (delay_ms * 2).min(MAX_DELAY_MS)
        let max_delay_ms: u64 = 100;
        let mut delay_ms: u64 = 1;

        // Should double each time until capped at 100ms
        let expected_delays = [2, 4, 8, 16, 32, 64, 100, 100];
        for expected in expected_delays {
            delay_ms = (delay_ms * 2).min(max_delay_ms);
            assert_eq!(delay_ms, expected);
        }
    }

    #[test]
    fn test_would_block_is_eagain() {
        // flush_with_retry() retries on EWOULDBLOCK, which also covers EAGAIN
        // because Linux uses one errno for both.
        assert_eq!(rustix::io::Errno::WOULDBLOCK, rustix::io::Errno::AGAIN);
    }

    /// Create a minimal two-layout XKB keymap where SPCE only defines one group.
    /// This reproduces the real-world scenario where layout-independent keys
    /// like space have fewer groups than the global keymap layout count.
    fn make_two_layout_keymap_with_single_group_space() -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
        let keymap_str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8;
        maximum = 255;
        <SPCE> = 65;
        <AC01> = 38;
        <AD01> = 24;
    };
    xkb_types "test" {
        virtual_modifiers NumLock;
        type "ONE_LEVEL" {
            modifiers = none;
            level_name[Level1] = "Any";
        };
        type "TWO_LEVEL" {
            modifiers = Shift;
            map[Shift] = Level2;
            level_name[Level1] = "Base";
            level_name[Level2] = "Shift";
        };
    };
    xkb_compatibility "test" {
        interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
    };
    xkb_symbols "test" {
        name[group1] = "English (US)";
        name[group2] = "English (Programmer Dvorak)";

        // Space: only ONE group (layout-independent) — triggers the bug
        key <SPCE> { [ space ] };

        // Letter keys: two groups (different in each layout)
        key <AC01> {
            symbols[Group1] = [ a, A ],
            symbols[Group2] = [ a, A ]
        };
        key <AD01> {
            symbols[Group1] = [ q, Q ],
            symbols[Group2] = [ semicolon, colon ]
        };
    };
};
"#;
        xkb::Keymap::new_from_string(
            &context,
            keymap_str.to_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("Failed to create test keymap")
    }

    #[test]
    fn test_find_keycode_for_char_space_at_layout_1() {
        let keymap = make_two_layout_keymap_with_single_group_space();
        // Space should be findable regardless of layout index.
        // This reproduces the bug: with layout_index=1, keys that only
        // define 1 layout (like space) are skipped, causing CharNotFound.
        let result = find_keycode_for_char(' ', &keymap, 1);
        assert!(
            result.is_ok(),
            "Space should be found at layout_index=1, got: {:?}",
            result
        );
        let m = result.unwrap();
        // evdev keycode for space is 57 (XKB 65 - 8)
        assert_eq!(m.evdev_keycode, 57, "Space should map to evdev keycode 57");
    }

    #[test]
    fn test_find_keycode_for_char_space_at_layout_0() {
        let keymap = make_two_layout_keymap_with_single_group_space();
        // Baseline: space at layout 0 should always work
        let result = find_keycode_for_char(' ', &keymap, 0);
        assert!(result.is_ok(), "Space should be found at layout_index=0");
        let m = result.unwrap();
        assert_eq!(m.evdev_keycode, 57);
    }

    #[test]
    fn test_find_keycode_for_char_letter_at_layout_1() {
        let keymap = make_two_layout_keymap_with_single_group_space();
        // Letters should be findable at layout_index=1 (dvp layout)
        let result = find_keycode_for_char('a', &keymap, 1);
        assert!(
            result.is_ok(),
            "'a' should be found at layout_index=1, got: {:?}",
            result
        );
    }

    /// Build a keymap from system xkb data. Used by AltGr tests to exercise the
    /// real key types (FOUR_LEVEL_ALPHABETIC, ISO_Level3_Shift -> Mod5, etc.)
    /// rather than approximating them by hand.
    fn system_keymap(layout: &str, variant: &str) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("system xkb data required for this test (install xkeyboard-config)")
    }

    #[test]
    fn test_find_keycode_for_char_altgr_us_intl() {
        // Regression for issue #15: ä lives on the Q key at level 2 (AltGr) on
        // us-intl. The lookup must report level 2, not flatten it to "no modifier".
        let keymap = system_keymap("us", "intl");
        let m = find_keycode_for_char('ä', &keymap, 0).expect("ä should be found");
        assert_eq!(m.evdev_keycode, 16, "ä is on the Q key");
        assert_eq!(m.level, 2, "ä is at level 2 (AltGr) on us-intl");
    }

    #[test]
    fn test_modifier_keycodes_for_match_altgr_level2() {
        // Level 2 -> AltGr. Default us-intl modmap binds Mod5 to RAlt (evdev 100).
        let keymap = system_keymap("us", "intl");
        let m = find_keycode_for_char('ä', &keymap, 0).unwrap();
        let mods = modifier_keycodes_for_match(&keymap, &m, &build_keymap_modifier_map(&keymap));
        assert_eq!(mods, vec![100], "ä on us-intl needs AltGr (evdev 100)");
    }

    #[test]
    fn test_modifier_keycodes_for_match_altgr_shift_level3() {
        // Ä on us-intl is at level 3: AltGr + Shift.
        let keymap = system_keymap("us", "intl");
        let m = find_keycode_for_char('Ä', &keymap, 0).unwrap();
        assert_eq!(m.level, 3, "Ä is at level 3 (AltGr+Shift) on us-intl");
        let mods = modifier_keycodes_for_match(&keymap, &m, &build_keymap_modifier_map(&keymap));
        // Order isn't fixed; just assert set membership and count.
        assert_eq!(mods.len(), 2);
        assert!(mods.contains(&42), "Ä needs Shift (evdev 42)");
        assert!(mods.contains(&100), "Ä needs AltGr (evdev 100)");
    }

    #[test]
    fn test_modifier_keycodes_for_match_level0_no_mods() {
        let keymap = system_keymap("us", "");
        let m = find_keycode_for_char('a', &keymap, 0).unwrap();
        let mods = modifier_keycodes_for_match(&keymap, &m, &build_keymap_modifier_map(&keymap));
        assert!(mods.is_empty(), "level 0 needs no modifiers");
    }

    #[test]
    fn test_modifier_keycodes_for_match_level1_shift() {
        let keymap = system_keymap("us", "");
        let m = find_keycode_for_char('A', &keymap, 0).unwrap();
        let mods = modifier_keycodes_for_match(&keymap, &m, &build_keymap_modifier_map(&keymap));
        assert_eq!(mods, vec![42], "level 1 needs Shift only");
    }

    #[test]
    fn test_keymap_modifier_map_default_us_intl() {
        // Sanity: on the default us-intl modmap, the canonical bindings hold.
        let keymap = system_keymap("us", "intl");
        let map = build_keymap_modifier_map(&keymap);
        assert_eq!(map.get("Shift").copied(), Some(42), "Shift -> LShift");
        assert_eq!(map.get("Mod5").copied(), Some(100), "Mod5 -> RAlt (AltGr)");
    }

    #[test]
    fn test_keymap_modifier_map_honors_lv3_ralt_alt() {
        // Regression: with `lv3:ralt_alt`, RAlt is Alt (Mod1), not AltGr (Mod5).
        // The Menu key (evdev 127) should pick up Mod5 via `lv3:menu_switch`.
        // This is the configuration that broke PR #16's hardcoded AltGr=100.
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "us",
            "intl",
            Some("lv3:ralt_alt,lv3:menu_switch".to_string()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("system xkb data required (install xkeyboard-config)");
        let map = build_keymap_modifier_map(&keymap);
        assert_eq!(
            map.get("Mod5").copied(),
            Some(127),
            "with lv3:menu_switch, Mod5 should resolve to the Menu key (evdev 127), \
             not the hardcoded RAlt=100"
        );
        // RAlt is now Mod1 under lv3:ralt_alt — Mod1 should resolve to it (or LAlt;
        // either is fine, both produce Mod1).
        let mod1 = map.get("Mod1").copied();
        assert!(
            mod1 == Some(56) || mod1 == Some(100),
            "Mod1 should be LAlt (56) or RAlt (100); got {:?}",
            mod1
        );
    }

    #[test]
    fn test_parse_gnome_input_sources_typical() {
        let input = "[('xkb', 'us+dvp'), ('xkb', 'us')]";
        let result = parse_gnome_input_sources(input);
        assert_eq!(
            result,
            vec![
                ("xkb".to_string(), "us+dvp".to_string()),
                ("xkb".to_string(), "us".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_gnome_input_sources_single() {
        let input = "[('xkb', 'us')]";
        let result = parse_gnome_input_sources(input);
        assert_eq!(result, vec![("xkb".to_string(), "us".to_string())]);
    }

    #[test]
    fn test_parse_gnome_input_sources_with_ibus() {
        let input = "[('xkb', 'us'), ('ibus', 'anthy')]";
        let result = parse_gnome_input_sources(input);
        assert_eq!(
            result,
            vec![
                ("xkb".to_string(), "us".to_string()),
                ("ibus".to_string(), "anthy".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_gnome_input_sources_empty() {
        assert!(parse_gnome_input_sources("[]").is_empty());
        assert!(parse_gnome_input_sources("").is_empty());
    }

    #[test]
    fn test_parse_sway_layout_index_typical() {
        let json = r#"[
  {
    "identifier": "1:1:AT_Translated_Set_2_keyboard",
    "name": "AT Translated Set 2 keyboard",
    "type": "keyboard",
    "xkb_active_layout_index": 1,
    "xkb_active_layout_name": "English (US)"
  },
  {
    "identifier": "2:2:Mouse",
    "name": "Mouse",
    "type": "pointer"
  }
]"#;
        assert_eq!(parse_sway_layout_index(json), Some(1));
    }

    #[test]
    fn test_parse_sway_layout_index_zero() {
        let json = r#"[
  {
    "type": "keyboard",
    "xkb_active_layout_index": 0,
    "xkb_active_layout_name": "English (US)"
  }
]"#;
        assert_eq!(parse_sway_layout_index(json), Some(0));
    }

    #[test]
    fn test_parse_sway_layout_index_no_keyboard() {
        let json = r#"[
  {
    "type": "pointer",
    "name": "Mouse"
  }
]"#;
        assert_eq!(parse_sway_layout_index(json), None);
    }
}
