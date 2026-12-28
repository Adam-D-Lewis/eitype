//! Keeping a connected [`EiType`] in step with the EI server.
//!
//! While connecting, events go through reis's high-level converter
//! ([`SetupEvents`]). Once the keyboard is ready the converter is dropped (it is
//! not `Send`, so keeping it would stop `EiType` from being `Send + Sync`), and
//! later messages are handled directly by [`EiType::dispatch_events`]. That
//! answers pings, tracks the serial to send back, follows the active layout
//! group, notices when the keyboard is paused or resumed, moves to the new
//! keyboard if the server replaces it between two texts, and turns its removal
//! or a disconnect into an error.
//!
//! Connecting handles everything that arrived during setup. After that, only
//! streamed input ([`EiType::type_stream`]), [`EiType::execute_action_serviced`]
//! and the Python bindings handle events; the other typing methods send their
//! events without looking at the server.
//!
//! reis reads all the socket has into its own buffer, and the socket doesn't
//! show as readable for messages waiting there, so every wait on the socket
//! first handles what has already been read.

use crate::keystroke::{tap_with, KeySender, Keystroke, Tap};
use crate::{Action, EiType, EiTypeError};
use log::{debug, info, trace, warn};
use reis::ei::{self, handshake::ContextType, keyboard::KeyState};
use reis::event::{EiEvent, EiEventConverter, Keymap};
use reis::PendingRequestResult;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

/// How long to wait for another keyboard after the server removed the one in use.
/// GNOME replaces it when the list of layouts changes, and announces both at once.
const REPLACEMENT_WAIT: Duration = Duration::from_secs(1);

/// How long the desktop's answer about the active layout is used within a text
/// before asking again. Asking runs another program, which takes a few milliseconds.
const LAYOUT_ANSWER_AGE: Duration = Duration::from_millis(100);

/// Where `EiType::layout_index` comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutSource {
    /// Set explicitly in the config; never changed.
    Explicit,
    /// Reported by the server in a modifiers event; later reports are followed.
    Server,
    /// The server reported nothing at first, so the desktop was asked. Every text
    /// asks it again, and long ones repeatedly, until the server reports one.
    Desktop,
    /// Nothing reported a group; 0 is used until the server reports one.
    Default,
    /// Still to be found out for this keyboard, by `find_layout_group`.
    Unknown,
}

/// Whether the keyboard device accepts events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceState {
    /// Resumed, and `start_emulating` has been sent.
    Emulating,
    /// Resumed, but emulation must be (re)started before sending events.
    Resumed,
    /// Paused by the server, which discards events until it resumes the device.
    Paused,
    /// Removed by the server.
    Removed,
}

/// A device the server added after connecting, as far as it has described it.
pub(crate) struct AddedDevice {
    device: ei::Device,
    keyboard: Option<ei::Keyboard>,
    keymap: Option<Keymap>,
    layout_group: Option<u32>,
    state: DeviceState,
    /// Whether the server has finished describing it.
    complete: bool,
}

/// Events while connecting, converted by reis.
///
/// Messages are fed to the converter one at a time, and only when it has none
/// left to hand out. So once setup stops asking for events the converter holds
/// nothing back: everything that arrived later is still unparsed in the socket
/// buffer, where [`EiType::dispatch_events`] picks it up.
pub(crate) struct SetupEvents {
    context: ei::Context,
    converter: EiEventConverter,
}

impl SetupEvents {
    /// Perform the EI handshake as a sender client.
    pub(crate) fn handshake(context: &ei::Context, name: &str) -> Result<Self, EiTypeError> {
        let response = reis::handshake::ei_handshake_blocking(context, name, ContextType::Sender)
            .map_err(|e| EiTypeError::Connection(format!("Handshake failed: {}", e)))?;
        Ok(Self {
            context: context.clone(),
            converter: EiEventConverter::new(context, response),
        })
    }

    pub(crate) fn connection(&self) -> &reis::event::Connection {
        self.converter.connection()
    }

    /// The next event, waiting for one if needed. `None` once the server closes
    /// the connection.
    pub(crate) fn next_event(&mut self) -> Result<Option<EiEvent>, EiTypeError> {
        loop {
            if let Some(event) = self.converter.next_event() {
                return Ok(Some(event));
            }
            match self.context.pending_event() {
                Some(PendingRequestResult::Request(message)) => {
                    self.converter.handle_event(message).map_err(setup_error)?
                }
                Some(PendingRequestResult::ParseError(e)) => return Err(setup_error(e)),
                Some(PendingRequestResult::InvalidObject(id)) => {
                    trace!("Ignoring message for unknown object {}", id);
                }
                None => {
                    // Nothing complete is buffered, so the socket shows new data.
                    wait_readable(&self.context)?;
                    match self.context.read() {
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                        Err(e) => return Err(setup_error(e)),
                    }
                }
            }
        }
    }
}

fn setup_error(e: impl std::fmt::Display) -> EiTypeError {
    EiTypeError::Connection(format!("Error processing event: {}", e))
}

/// What ended a wait in [`EiType::service_until`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// The condition being waited for became true.
    Done,
    /// The input became readable (or hung up).
    Input,
    /// The deadline passed.
    Timeout,
}

/// Tell the server that a device's setup is complete. Version 3 of
/// `ei_device` requires this in response to `ei_device.done`, and the server
/// may not resume the device before it. Earlier versions have no such request.
pub(crate) fn report_device_ready(device: &ei::Device) {
    if device.version() >= 3 {
        device.ready();
    }
}

fn removed_error() -> EiTypeError {
    EiTypeError::Connection("The EI server removed the keyboard device".to_string())
}

impl EiType {
    /// Handle every EI message that has already arrived, without blocking.
    ///
    /// If the server removed the keyboard, this moves to another one it has added.
    /// Fails if there still is none after [`REPLACEMENT_WAIT`], if the keyboard was
    /// removed while in use, if the server disconnected, or if the socket failed.
    pub(crate) fn dispatch_events(&mut self) -> Result<(), EiTypeError> {
        let read = self.context.read();
        // Handle what arrived before reporting a failed read, so that a
        // `disconnected` event sent just before the socket closed explains it.
        while let Some(message) = self.context.pending_event() {
            match message {
                PendingRequestResult::Request(event) => self.handle_event(event)?,
                PendingRequestResult::ParseError(e) => {
                    return Err(EiTypeError::Connection(format!(
                        "Invalid message from EI server: {}",
                        e
                    )));
                }
                PendingRequestResult::InvalidObject(id) => {
                    trace!("Ignoring EI message for unknown object {}", id);
                }
            }
        }
        match read {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(EiTypeError::Connection(
                    "The EI server closed the connection".to_string(),
                ))
            }
            Err(e) => {
                return Err(EiTypeError::Connection(format!(
                    "Failed to read from EI server: {}",
                    e
                )))
            }
        }
        if self.device_state == DeviceState::Removed {
            self.replace_keyboard()?;
        }
        Ok(())
    }

    /// Move to a keyboard the server has added in place of the one it removed.
    /// Without one, fail once it has been missing for [`REPLACEMENT_WAIT`].
    ///
    /// Always fail if the old one was in use. Keys may have got lost then, and GNOME
    /// (seen in 50) never releases a key that was down: until the connection closes,
    /// it ignores that key on the new keyboard too.
    fn replace_keyboard(&mut self) -> Result<(), EiTypeError> {
        if self.removed_in_use {
            return Err(removed_error());
        }
        let usable = |added: &AddedDevice| added.complete && added.keyboard.is_some();
        let Some(index) = self.added_devices.iter().position(usable) else {
            let removed_at = *self.removed_at.get_or_insert_with(Instant::now);
            if removed_at.elapsed() >= REPLACEMENT_WAIT {
                return Err(removed_error());
            }
            return Ok(());
        };
        let added = self.added_devices.remove(index);
        info!("The EI server replaced the keyboard; using the new one");
        self.device = added.device;
        self.keyboard = added.keyboard.expect("checked above");
        self.device_state = added.state;
        self.removed_at = None;
        if self.layout_source != LayoutSource::Explicit {
            // The old group means nothing in the new keymap.
            (self.layout_index, self.layout_source) = match added.layout_group {
                Some(group) => (group, LayoutSource::Server),
                None => (0, LayoutSource::Unknown),
            };
        }
        self.setup_keymap(added.keymap.as_ref())
    }

    fn handle_event(&mut self, event: ei::Event) -> Result<(), EiTypeError> {
        match event {
            ei::Event::Connection(_, ei::connection::Event::Ping { ping }) => {
                trace!("Answering ping from EI server");
                ping.done(0);
                self.flush_with_retry()?;
            }
            ei::Event::Connection(
                _,
                ei::connection::Event::Disconnected {
                    reason,
                    explanation,
                    ..
                },
            ) => {
                let mut message = format!("The EI server ended the session (reason: {:?})", reason);
                if let Some(explanation) = explanation.filter(|e| !e.is_empty()) {
                    message.push_str(": ");
                    message.push_str(&explanation);
                }
                return Err(EiTypeError::Connection(message));
            }
            ei::Event::Keyboard(keyboard, ei::keyboard::Event::Modifiers { serial, group, .. }) => {
                self.serial = serial;
                if keyboard == self.keyboard {
                    self.follow_server_layout_group(group);
                } else if let Some(added) = self.added_keyboard(&keyboard) {
                    added.layout_group = Some(group);
                }
            }
            ei::Event::Keyboard(
                keyboard,
                ei::keyboard::Event::Keymap {
                    keymap_type,
                    size,
                    keymap,
                },
            ) => {
                if let Some(added) = self.added_keyboard(&keyboard) {
                    added.keymap = Some(Keymap {
                        fd: keymap,
                        size,
                        type_: keymap_type,
                    });
                }
            }
            ei::Event::Keyboard(keyboard, ei::keyboard::Event::Destroyed { serial }) => {
                self.serial = serial;
                if keyboard == self.keyboard {
                    self.set_device_state(DeviceState::Removed);
                } else if let Some(added) = self.added_keyboard(&keyboard) {
                    added.keyboard = None;
                }
            }
            ei::Event::Seat(_, ei::seat::Event::Device { device }) => {
                self.added_devices.push(AddedDevice {
                    device,
                    keyboard: None,
                    keymap: None,
                    layout_group: None,
                    state: DeviceState::Paused,
                    complete: false,
                });
            }
            ei::Event::Device(device, event) => {
                let added = self.added_devices.iter().position(|a| a.device == device);
                let (serial, state) = match event {
                    ei::device::Event::Paused { serial } => (serial, DeviceState::Paused),
                    ei::device::Event::Resumed { serial } => (serial, DeviceState::Resumed),
                    ei::device::Event::Destroyed { serial } => (serial, DeviceState::Removed),
                    ei::device::Event::Interface { object } => {
                        if let (Some(index), Some(keyboard)) = (added, object.downcast()) {
                            self.added_devices[index].keyboard = Some(keyboard);
                        }
                        return Ok(());
                    }
                    ei::device::Event::Done => {
                        if let Some(index) = added {
                            self.added_devices[index].complete = true;
                        }
                        // The server expects this even if the device is never used.
                        report_device_ready(&device);
                        return self.flush_with_retry();
                    }
                    other => {
                        trace!("Ignoring EI device event: {:?}", other);
                        return Ok(());
                    }
                };
                self.serial = serial;
                if device == self.device {
                    self.set_device_state(state);
                } else if let Some(index) = added {
                    if state == DeviceState::Removed {
                        self.added_devices.remove(index);
                    } else {
                        self.added_devices[index].state = state;
                    }
                }
            }
            ei::Event::Seat(_, ei::seat::Event::Destroyed { serial }) => self.serial = serial,
            other => trace!("Ignoring EI event: {:?}", other),
        }
        Ok(())
    }

    /// The device added after connecting that `keyboard` belongs to.
    fn added_keyboard(&mut self, keyboard: &ei::Keyboard) -> Option<&mut AddedDevice> {
        self.added_devices
            .iter_mut()
            .find(|added| added.keyboard.as_ref() == Some(keyboard))
    }

    /// Record a pause, resume or removal of the keyboard device.
    fn set_device_state(&mut self, state: DeviceState) {
        let state = match (self.device_state, state) {
            // Removal is final for this device.
            (DeviceState::Removed, _) => return,
            // Already resumed and emulating; restarting would be a protocol error.
            (DeviceState::Emulating, DeviceState::Resumed) => return,
            (_, state) => state,
        };
        if state == DeviceState::Removed {
            self.removed_in_use = self.typing || !self.held_modifiers.is_empty();
        }
        if state != self.device_state {
            debug!("Keyboard device: {:?} -> {:?}", self.device_state, state);
            self.device_state = state;
        }
    }

    /// Use a layout group reported by the server, unless one was set explicitly.
    fn follow_server_layout_group(&mut self, group: u32) {
        match self.layout_source {
            LayoutSource::Explicit => {
                trace!("Ignoring server layout group {} (set explicitly)", group);
            }
            LayoutSource::Server => {
                if group != self.layout_index {
                    info!(
                        "Active layout group changed: {} -> {}",
                        self.layout_index, group
                    );
                    self.layout_index = group;
                }
            }
            LayoutSource::Desktop | LayoutSource::Default | LayoutSource::Unknown => {
                info!("Auto-detected active layout group: {}", group);
                self.layout_index = group;
                self.layout_source = LayoutSource::Server;
            }
        }
    }

    /// Handle EI events until `done` returns true, `input` (if given) becomes
    /// readable, or `deadline` (if given) passes.
    fn service_until(
        &mut self,
        input: Option<BorrowedFd<'_>>,
        deadline: Option<Instant>,
        done: impl Fn(&Self) -> bool,
    ) -> Result<Wake, EiTypeError> {
        loop {
            // Messages reis has already read don't make the socket readable,
            // so handle them before waiting on it.
            self.dispatch_events()?;
            if done(self) {
                return Ok(Wake::Done);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(Wake::Timeout);
            }
            // Look again when a removed keyboard has been missing for too long.
            let give_up = self.removed_at.map(|at| at + REPLACEMENT_WAIT);
            let wake_at = [deadline, give_up].into_iter().flatten().min();
            let input_ready = {
                let mut fds = vec![PollFd::new(&self.context, PollFlags::IN)];
                if let Some(input) = input {
                    fds.push(PollFd::from_borrowed_fd(input, PollFlags::IN));
                }
                poll_until(&mut fds, wake_at)?;
                // Any returned event (data, hang-up, error) means a read will
                // make progress or report what went wrong.
                fds.get(1).is_some_and(|fd| !fd.revents().is_empty())
            };
            if input_ready {
                // Whatever the server sent meanwhile comes first, so that a
                // removal or disconnect isn't missed at the end of the input.
                self.dispatch_events()?;
                return Ok(Wake::Input);
            }
        }
    }

    /// Find out the active layout group, unless it is known. The server should
    /// report it in a modifiers event right after resuming the keyboard; if it
    /// doesn't, ask the desktop.
    pub(crate) fn find_layout_group(&mut self) -> Result<(), EiTypeError> {
        if self.layout_source == LayoutSource::Unknown
            && !self.wait_for_server_layout_group(crate::LAYOUT_GROUP_WAIT)?
        {
            info!("No layout group from EI protocol, trying compositor-specific detection");
            self.layout_source = match self.ask_desktop() {
                Some(index) => {
                    self.layout_index = index;
                    LayoutSource::Desktop
                }
                None => LayoutSource::Default,
            };
        }
        info!("Using layout index: {}", self.layout_index);
        Ok(())
    }

    /// Wait up to `timeout` for the server to report the active layout group,
    /// handling other events meanwhile. Returns whether it did.
    fn wait_for_server_layout_group(&mut self, timeout: Duration) -> Result<bool, EiTypeError> {
        let deadline = Instant::now() + timeout;
        let wake = self.service_until(None, Some(deadline), |typer| {
            typer.layout_source == LayoutSource::Server
        })?;
        if wake != Wake::Done {
            debug!("No modifiers event received within {:?}", timeout);
        }
        Ok(wake == Wake::Done)
    }

    /// Whether the desktop should be asked for the active layout group before the next
    /// character: if that's where it comes from, and the last answer is too old. Some
    /// servers (KWin) never report it over EI, so asking is the only way to notice a
    /// switch.
    pub(crate) fn should_ask_desktop(&self) -> bool {
        self.layout_source == LayoutSource::Desktop
            && (self.desktop_answer_until).is_none_or(|until| Instant::now() >= until)
    }

    /// Don't use the desktop's last answer any more. Called before each text, as the
    /// user may have switched layouts since the last one, however short ago that was.
    pub(crate) fn forget_desktop_answer(&mut self) {
        self.desktop_answer_until = None;
    }

    /// Ask the desktop for the active layout group again. This takes up to
    /// [`LAYOUT_QUERY_TIMEOUT`](crate::LAYOUT_QUERY_TIMEOUT) if the desktop hangs.
    pub(crate) fn refresh_desktop_layout_group(&mut self) {
        if let Some(index) = self.ask_desktop() {
            if index != self.layout_index {
                info!(
                    "Active layout group changed: {} -> {}",
                    self.layout_index, index
                );
                self.layout_index = index;
            }
        }
    }

    fn ask_desktop(&mut self) -> Option<u32> {
        let start = Instant::now();
        let answer = crate::detect_active_layout_index();
        // If the desktop is slow to answer, don't spend most of a text asking.
        let age = LAYOUT_ANSWER_AGE.max(start.elapsed() * 10);
        self.desktop_answer_until = Some(Instant::now() + age);
        answer
    }

    /// Block until `input` is readable (or hung up), handling EI events
    /// meanwhile so the connection stays healthy however long the wait. Fails
    /// if the server ends the session, or removes the keyboard without adding
    /// another.
    pub(crate) fn wait_for_input(&mut self, input: BorrowedFd<'_>) -> Result<(), EiTypeError> {
        self.service_until(Some(input), None, |_| false)?;
        Ok(())
    }

    /// Wait for `duration`, handling EI events meanwhile.
    fn service_for(&mut self, duration: Duration) -> Result<(), EiTypeError> {
        if !duration.is_zero() {
            let deadline = Instant::now() + duration;
            self.service_until(None, Some(deadline), |_| false)?;
        }
        Ok(())
    }

    /// Handle every event that has arrived, and fail if there is no keyboard any
    /// more.
    pub(crate) fn check_keyboard(&mut self) -> Result<(), EiTypeError> {
        self.service_until(None, None, |typer| {
            typer.device_state != DeviceState::Removed
        })?;
        Ok(())
    }

    /// Make sure the keyboard can take events: wait out a pause (handling
    /// events meanwhile), start emulation after a resume, and fail if the
    /// server removed the device without adding another. Sending while paused
    /// would be discarded.
    ///
    /// Gives up waiting for a resume at `deadline` (if given). Returns whether the
    /// keyboard is ready.
    pub(crate) fn wait_until_ready(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<bool, EiTypeError> {
        loop {
            match self.device_state {
                DeviceState::Emulating => return Ok(true),
                DeviceState::Resumed if self.layout_source == LayoutSource::Unknown => {
                    // May find that the keyboard has been paused or removed again.
                    self.find_layout_group()?;
                }
                DeviceState::Resumed => {
                    debug!("Starting emulation");
                    self.start_emulating()?;
                    // A pause releases every key, including held modifiers.
                    for &keycode in &self.held_modifiers {
                        self.press_key_internal(keycode)?;
                    }
                    return Ok(true);
                }
                DeviceState::Paused => {
                    warn!("The EI server paused the keyboard; waiting for it to resume");
                    let wake = self.service_until(None, deadline, |typer| {
                        typer.device_state != DeviceState::Paused
                    })?;
                    if wake == Wake::Timeout {
                        return Ok(false);
                    }
                    info!("The EI server resumed the keyboard");
                }
                DeviceState::Removed => self.check_keyboard()?,
            }
        }
    }

    /// Handle every event that has arrived. Returns whether the keyboard can take
    /// events now; if not, [`wait_for_keyboard`](Self::wait_for_keyboard) may take long.
    #[cfg(feature = "python")]
    pub(crate) fn is_ready(&mut self) -> Result<bool, EiTypeError> {
        self.dispatch_events()?;
        Ok(self.device_state == DeviceState::Emulating)
    }

    /// Handle every event that has arrived, and wait until the keyboard can take
    /// events. Fails if the server keeps it paused for longer than `patience` (if
    /// given).
    pub(crate) fn wait_for_keyboard(
        &mut self,
        patience: Option<Duration>,
    ) -> Result<(), EiTypeError> {
        self.dispatch_events()?;
        let deadline = patience.map(|patience| Instant::now() + patience);
        if !self.wait_until_ready(deadline)? {
            return Err(EiTypeError::Typing(
                "The EI server has paused the keyboard".to_string(),
            ));
        }
        Ok(())
    }

    /// Execute a single action like [`execute_action`](Self::execute_action),
    /// but keeping up with the EI server as [`type_stream`](Self::type_stream)
    /// does.
    ///
    /// Events from the server are handled before every key event and during
    /// the delay between them. While the server has the keyboard paused
    /// nothing is sent: this waits for it to resume, restarts emulation and
    /// presses held modifiers again, as the pause released them.
    ///
    /// If the server has replaced the keyboard since the last action, as GNOME does
    /// when the list of layouts changes, this uses the new one. If that happens
    /// during the action or while a modifier is held, or if the server removes the
    /// keyboard or ends the session, this returns [`EiTypeError::Connection`], and
    /// so does every later call: connect again.
    ///
    /// Use it on a connection that stays open, where the layout can change between
    /// two texts, and for actions that follow [`type_stream`](Self::type_stream),
    /// which can return with the keyboard paused.
    pub fn execute_action_serviced(&mut self, action: &Action) -> Result<(), EiTypeError> {
        self.forget_desktop_answer();
        self.run_serviced(action, None)
    }

    /// [`execute_action_serviced`](Self::execute_action_serviced), but fail if the
    /// keyboard stays paused for longer than `patience` (if given). Before a new text,
    /// call [`forget_desktop_answer`](Self::forget_desktop_answer).
    pub(crate) fn run_serviced(
        &mut self,
        action: &Action,
        patience: Option<Duration>,
    ) -> Result<(), EiTypeError> {
        match action {
            Action::Type(text) => {
                debug!("Typing text: {:?}", text);
                let mut keys = Serviced::new(self, patience);
                for ch in text.chars() {
                    tap_with(&mut keys, Tap::Char(ch))?;
                }
                Ok(())
            }
            Action::Key(name) | Action::ModifierPress(name) => {
                let keycode = self.keycode_for(name)?;
                debug!("Pressing key: {} (keycode {})", name, keycode);
                tap_with(&mut Serviced::new(self, patience), Tap::Key(keycode))
            }
            Action::ModifierHold(name) => {
                let keycode = self.keycode_for(name)?;
                debug!("Holding modifier: {} (keycode {})", name, keycode);
                let mut keys = Serviced::new(self, patience);
                loop {
                    keys.prepare()?;
                    if keys.send(keycode, true)? {
                        break;
                    }
                }
                keys.typer.held_modifiers.push(keycode);
                Ok(())
            }
        }
    }
}

/// Sends key events while keeping up with the server: it handles events
/// before every key event and during delays, sends nothing while the keyboard
/// is paused, and waits for it to resume before typing the next character.
pub(crate) struct Serviced<'a> {
    typer: &'a mut EiType,
    /// How long to wait for a paused keyboard; forever if `None`.
    patience: Option<Duration>,
}

impl<'a> Serviced<'a> {
    pub(crate) fn new(typer: &'a mut EiType, patience: Option<Duration>) -> Self {
        Self { typer, patience }
    }
}

impl Drop for Serviced<'_> {
    fn drop(&mut self) {
        self.typer.typing = false;
    }
}

impl KeySender for Serviced<'_> {
    fn prepare(&mut self) -> Result<(), EiTypeError> {
        self.typer.wait_for_keyboard(self.patience)
    }

    fn resolve(&mut self, ch: char) -> Result<Keystroke, EiTypeError> {
        if self.typer.should_ask_desktop() {
            self.typer.refresh_desktop_layout_group();
        }
        self.typer.resolve_char(ch)
    }

    fn send(&mut self, keycode: u32, pressed: bool) -> Result<bool, EiTypeError> {
        let typer = &mut *self.typer;
        typer.dispatch_events()?;
        if typer.device_state != DeviceState::Emulating {
            debug!("Keyboard not ready; not sending key {}", keycode);
            return Ok(false);
        }
        trace!(
            "{} key: {}",
            if pressed { "Pressing" } else { "Releasing" },
            keycode
        );
        let state = if pressed {
            KeyState::Press
        } else {
            KeyState::Released
        };
        typer.typing = true;
        typer.keyboard.key(keycode, state);
        if let Err(e) = typer.send_frame() {
            // A failed write usually means the server went away; the reason it
            // gave, if any, says more than the write error.
            return Err(typer.dispatch_events().err().unwrap_or(e));
        }
        Ok(true)
    }

    fn delay(&mut self) -> Result<(), EiTypeError> {
        let delay = self.typer.delay;
        self.typer.service_for(delay)
    }
}

/// Wait until `fd` is readable (or hung up).
fn wait_readable(fd: impl AsFd) -> Result<(), EiTypeError> {
    poll_until(&mut [PollFd::new(&fd, PollFlags::IN)], None)
}

/// Wait until one of `fds` has an event or `deadline` (if given) passes. A
/// signal doesn't postpone the deadline: the time left is worked out again
/// after each interruption.
pub(crate) fn poll_until(
    fds: &mut [PollFd<'_>],
    deadline: Option<Instant>,
) -> Result<(), EiTypeError> {
    loop {
        // A time left too long for a timespec is as good as no deadline.
        let timeout = deadline.and_then(|deadline| {
            Timespec::try_from(deadline.saturating_duration_since(Instant::now())).ok()
        });
        match poll(fds, timeout.as_ref()) {
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(e) => {
                return Err(EiTypeError::Connection(format!(
                    "Failed to wait for events: {}",
                    e
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    extern "C" fn ignore_signal(_: libc::c_int) {}

    #[test]
    fn signals_do_not_postpone_a_poll_deadline() {
        // With a handler installed, SIGUSR1 interrupts poll() (EINTR) instead
        // of ending the process. The previous disposition is restored below.
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(libc::sigaction(libc::SIGUSR1, &action, &mut previous), 0);
        }
        let (socket, _peer) = UnixStream::pair().unwrap(); // never readable
        let this_thread = unsafe { libc::pthread_self() };
        let stop = Arc::new(AtomicBool::new(false));
        let interrupter = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                // Interrupt far more often than the deadline, but only for a
                // while, so that a poll restarting its timeout after every
                // interruption fails this test rather than hanging it.
                let give_up = Instant::now() + Duration::from_secs(3);
                while !stop.load(Ordering::Relaxed) && Instant::now() < give_up {
                    unsafe { libc::pthread_kill(this_thread, libc::SIGUSR1) };
                    thread::sleep(Duration::from_millis(10));
                }
            })
        };

        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        let result = poll_until(&mut [PollFd::new(&socket, PollFlags::IN)], Some(deadline));
        let elapsed = start.elapsed();
        stop.store(true, Ordering::Relaxed);
        interrupter.join().unwrap();
        // The interrupter sleeps after every signal before it can exit, so its
        // last signal has been handled by now and none is on its way.
        unsafe {
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &previous, std::ptr::null_mut()),
                0
            );
        }

        result.unwrap();
        assert!(elapsed >= Duration::from_millis(200), "{:?}", elapsed);
        assert!(
            elapsed < Duration::from_secs(2),
            "signals postponed the deadline: {:?}",
            elapsed
        );
    }
}
