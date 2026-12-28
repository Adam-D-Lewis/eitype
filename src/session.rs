//! Keeping a connected [`EiType`] in step with the EI server.
//!
//! While connecting, events go through reis's high-level converter
//! ([`SetupEvents`]). Once the keyboard is ready the converter is dropped (it is
//! not `Send`, so keeping it would stop `EiType` from being `Send + Sync`), and
//! later messages are handled directly by [`EiType::dispatch_events`]. That
//! answers pings, tracks the serial to send back, follows the active layout
//! group, notices when the keyboard is paused or resumed, and turns the
//! keyboard's removal or a disconnect into an error.
//!
//! Connecting handles everything that arrived during setup. After that, only
//! streamed input ([`EiType::type_stream`]) handles events; the other typing
//! methods send their events without looking at the server.
//!
//! reis reads all the socket has into its own buffer, and the socket doesn't
//! show as readable for messages waiting there, so every wait on the socket
//! first handles what has already been read.

use crate::keystroke::{tap_with, KeySender, Keystroke, Tap};
use crate::{Action, EiType, EiTypeError};
use log::{debug, info, trace, warn};
use reis::ei::{self, handshake::ContextType, keyboard::KeyState};
use reis::event::{EiEvent, EiEventConverter};
use reis::PendingRequestResult;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

/// Where `EiType::layout_index` comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutSource {
    /// Set explicitly in the config; never changed.
    Explicit,
    /// Reported by the server in a modifiers event; later reports are followed.
    Server,
    /// The server reported nothing at connect time, so the desktop was asked.
    /// Streamed input asks again before each chunk until the server reports one.
    Desktop,
    /// Nothing reported a group; 0 is used until the server reports one.
    Default,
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
    /// Fails if the server removed the keyboard, disconnected, or the socket
    /// failed.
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
            return Err(removed_error());
        }
        Ok(())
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
                }
            }
            ei::Event::Keyboard(keyboard, ei::keyboard::Event::Destroyed { serial }) => {
                self.serial = serial;
                if keyboard == self.keyboard {
                    self.set_device_state(DeviceState::Removed);
                }
            }
            ei::Event::Device(device, event) => {
                let ours = device == *self.device.device();
                let (serial, state) = match event {
                    ei::device::Event::Paused { serial } => (serial, DeviceState::Paused),
                    ei::device::Event::Resumed { serial } => (serial, DeviceState::Resumed),
                    ei::device::Event::Destroyed { serial } => (serial, DeviceState::Removed),
                    ei::device::Event::Done => {
                        // A device the server added after connecting. Only the
                        // keyboard from connecting gets used, but the server
                        // still expects a ready for this one.
                        report_device_ready(&device);
                        return self.flush_with_retry();
                    }
                    other => {
                        trace!("Ignoring EI device event: {:?}", other);
                        return Ok(());
                    }
                };
                self.serial = serial;
                if ours {
                    self.set_device_state(state);
                }
            }
            ei::Event::Seat(_, ei::seat::Event::Destroyed { serial }) => self.serial = serial,
            other => trace!("Ignoring EI event: {:?}", other),
        }
        Ok(())
    }

    /// Record a pause, resume or removal of the keyboard device.
    fn set_device_state(&mut self, state: DeviceState) {
        let state = match (self.device_state, state) {
            // Removal is final.
            (DeviceState::Removed, _) => return,
            // Already resumed and emulating; restarting would be a protocol error.
            (DeviceState::Emulating, DeviceState::Resumed) => return,
            (_, state) => state,
        };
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
            LayoutSource::Desktop | LayoutSource::Default => {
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
            let input_ready = {
                let mut fds = vec![PollFd::new(&self.context, PollFlags::IN)];
                if let Some(input) = input {
                    fds.push(PollFd::from_borrowed_fd(input, PollFlags::IN));
                }
                poll_until(&mut fds, deadline)?;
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

    /// Wait up to `timeout` for the server to report the active layout group,
    /// handling other events meanwhile. Returns whether it did.
    pub(crate) fn wait_for_server_layout_group(
        &mut self,
        timeout: Duration,
    ) -> Result<bool, EiTypeError> {
        let deadline = Instant::now() + timeout;
        let wake = self.service_until(None, Some(deadline), |typer| {
            typer.layout_source == LayoutSource::Server
        })?;
        if wake != Wake::Done {
            debug!("No modifiers event received within {:?}", timeout);
        }
        Ok(wake == Wake::Done)
    }

    /// Ask the desktop for the active layout group again, if that's where it
    /// came from. Some servers (Mutter) never report the group over EI, so this
    /// is the only way to notice a layout switch during a long session.
    pub(crate) fn refresh_desktop_layout_group(&mut self) {
        if self.layout_source != LayoutSource::Desktop {
            return;
        }
        if let Some(index) = crate::detect_active_layout_index() {
            if index != self.layout_index {
                info!(
                    "Active layout group changed: {} -> {}",
                    self.layout_index, index
                );
                self.layout_index = index;
            }
        }
    }

    /// Block until `input` is readable (or hung up), handling EI events
    /// meanwhile so the connection stays healthy however long the wait. Fails
    /// as soon as the server removes the keyboard or ends the session.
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

    /// Make sure the keyboard can take events: wait out a pause (handling
    /// events meanwhile), start emulation after a resume, and fail if the
    /// server removed the device. Sending while paused would be discarded.
    pub(crate) fn ensure_keyboard_ready(&mut self) -> Result<(), EiTypeError> {
        self.wait_until_ready(None)?;
        Ok(())
    }

    /// [`ensure_keyboard_ready`](Self::ensure_keyboard_ready), but give up
    /// waiting for a resume at `deadline` (if given). Returns whether the
    /// keyboard is ready.
    pub(crate) fn wait_until_ready(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<bool, EiTypeError> {
        loop {
            match self.device_state {
                DeviceState::Emulating => return Ok(true),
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
                DeviceState::Removed => return Err(removed_error()),
            }
        }
    }

    /// Execute a single action like [`execute_action`](Self::execute_action),
    /// but keeping up with the EI server as [`type_stream`](Self::type_stream)
    /// does.
    ///
    /// Events from the server are handled before every key event and during
    /// the delay between them. While the server has the keyboard paused
    /// nothing is sent: this waits for it to resume, restarts emulation and
    /// presses held modifiers again, as the pause released them. If the server
    /// removes the keyboard or ends the session, this returns
    /// [`EiTypeError::Connection`].
    ///
    /// Use it for actions that follow [`type_stream`](Self::type_stream),
    /// which can return with the keyboard paused.
    pub fn execute_action_serviced(&mut self, action: &Action) -> Result<(), EiTypeError> {
        match action {
            Action::Type(text) => {
                debug!("Typing text: {:?}", text);
                self.refresh_desktop_layout_group();
                let mut keys = Serviced(self);
                for ch in text.chars() {
                    tap_with(&mut keys, Tap::Char(ch))?;
                }
                Ok(())
            }
            Action::Key(name) | Action::ModifierPress(name) => {
                let keycode = self.keycode_for(name)?;
                debug!("Pressing key: {} (keycode {})", name, keycode);
                tap_with(&mut Serviced(self), Tap::Key(keycode))
            }
            Action::ModifierHold(name) => {
                let keycode = self.keycode_for(name)?;
                debug!("Holding modifier: {} (keycode {})", name, keycode);
                let mut keys = Serviced(self);
                loop {
                    keys.prepare()?;
                    if keys.send(keycode, true)? {
                        break;
                    }
                }
                self.held_modifiers.push(keycode);
                Ok(())
            }
        }
    }
}

/// Sends key events while keeping up with the server: it handles events
/// before every key event and during delays, sends nothing while the keyboard
/// is paused, and waits for it to resume before typing the next character.
pub(crate) struct Serviced<'a>(pub(crate) &'a mut EiType);

impl KeySender for Serviced<'_> {
    fn prepare(&mut self) -> Result<(), EiTypeError> {
        self.0.dispatch_events()?;
        self.0.ensure_keyboard_ready()
    }

    fn resolve(&mut self, ch: char) -> Result<Keystroke, EiTypeError> {
        self.0.resolve_char(ch)
    }

    fn send(&mut self, keycode: u32, pressed: bool) -> Result<bool, EiTypeError> {
        let typer = &mut *self.0;
        typer.dispatch_events()?;
        if typer.device_state != DeviceState::Emulating {
            debug!("Keyboard paused; not sending key {}", keycode);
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
        typer.keyboard.key(keycode, state);
        if let Err(e) = typer.send_frame() {
            // A failed write usually means the server went away; the reason it
            // gave, if any, says more than the write error.
            return Err(typer.dispatch_events().err().unwrap_or(e));
        }
        Ok(true)
    }

    fn delay(&mut self) -> Result<(), EiTypeError> {
        let delay = self.0.delay;
        self.0.service_for(delay)
    }
}

/// Wait until `fd` is readable (or hung up).
fn wait_readable(fd: impl AsFd) -> Result<(), EiTypeError> {
    poll_until(&mut [PollFd::new(&fd, PollFlags::IN)], None)
}

/// Wait until one of `fds` has an event or `deadline` (if given) passes. A
/// signal doesn't postpone the deadline: the time left is worked out again
/// after each interruption.
fn poll_until(fds: &mut [PollFd<'_>], deadline: Option<Instant>) -> Result<(), EiTypeError> {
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
