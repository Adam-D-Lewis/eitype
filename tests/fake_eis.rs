//! `EiType` against a fake EIS server: setup, and streaming with `type_stream`.
//!
//! The server is built on reis's server-side API and listens on a socket in a
//! private temporary directory. The tests only ever connect to that socket, so
//! they never reach the real compositor or the portal and never type into a
//! real window. The fake servers report the active layout group in a modifiers
//! event, so eitype doesn't ask the desktop for it. One doesn't, and that test
//! brings its own desktop to ask.
//!
//! The server enforces the emulation lifecycle. Key events must come after
//! `start_emulating` and before `stop_emulating`, while the keyboard is
//! resumed, and emulation must start again after a pause. Anything else is
//! recorded as a violation, which fails the test when the server is dropped.
//! Events the client sent before it could know about a pause are a race the
//! protocol allows; the server discards them. It tells the two apart by the
//! serial each request carries (the last serial the client had seen), and by
//! pinging the client after each pause: once the client answers, it has
//! handled the pause.

use eitype::{Action, EiType, EiTypeConfig, EiTypeError};
use reis::eis::{self, device::DeviceType, keyboard::KeymapType};
use reis::handshake::EisHandshaker;
use reis::request::{self, DeviceCapability, EisRequest, EisRequestConverter};
use reis::PendingRequestResult;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use xkbcommon::xkb;

/// How long any single wait in these tests may take before failing.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How soon the client must react to something the server sent, for tests that
/// check it doesn't wait for something else first.
const PROMPTLY: Duration = Duration::from_secs(2);
/// A delay between key events far longer than the server takes to react to a
/// key event, so a test can act between a key's press and its release without
/// racing the delay. Tests using it end the session rather than wait it out.
const LONG_DELAY_MS: u64 = 2000;

// evdev keycodes
const KEY_W: u32 = 17;
const KEY_Y: u32 = 21;
const KEY_I: u32 = 23;
const KEY_O: u32 = 24;
const KEY_LEFTBRACE: u32 = 26;
const KEY_ENTER: u32 = 28;
const KEY_LEFTCTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_H: u32 = 35;
const KEY_K: u32 = 37;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_Z: u32 = 44;
const KEY_B: u32 = 48;

/// What the fake server has seen from the client.
#[derive(Debug, Default)]
struct ServerLog {
    /// Key events the server accepted: (evdev keycode, pressed).
    keys: Vec<(u32, bool)>,
    /// For each start_emulating, how many key events had been accepted before it.
    starts_at: Vec<usize>,
    /// How many times the client sent stop_emulating.
    stops: usize,
    /// For each ping the test asked for, how many key events had been accepted
    /// before the client answered it.
    pongs_at: Vec<usize>,
    /// How many ready requests the server accepted.
    readies: usize,
    /// How the client broke the protocol or the emulation lifecycle.
    violations: Vec<String>,
    /// How many commands from the test the server has carried out and sent.
    commands_done: usize,
    /// Whether the server has stopped: the client disconnected, or the test
    /// told the server to disconnect.
    finished: bool,
}

/// Lock the log. A test that fails an assertion while holding the lock
/// poisons it; carry on regardless, so that failure isn't buried under others.
fn lock(log: &Mutex<ServerLog>) -> MutexGuard<'_, ServerLog> {
    log.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Things the test can make the fake server do.
enum Command {
    /// Report a new active layout group in a modifiers event.
    LayoutGroup(u32),
    Ping,
    Pause,
    Resume,
    RemoveKeyboard,
    /// Add a keyboard in place of a removed one. Its keymap also has two layouts:
    /// French (z is on the W key), which is active, and US.
    AddKeyboard,
    /// Remove the keyboard and add another one in the same write, as GNOME does
    /// when the list of layouts changes.
    ReplaceKeyboard,
    /// Add a second keyboard device, which the client doesn't use.
    AddDevice,
    Disconnect,
}

/// When the fake server first reports the active layout group.
#[derive(Clone, Copy)]
enum ReportGroup {
    /// Right after resuming the keyboard.
    AfterResume,
    /// Before resuming the keyboard.
    BeforeResume,
    /// Never, like KDE.
    Never,
}

/// How the fake server sets up its keyboard.
#[derive(Clone, Copy)]
struct ServerOptions {
    /// The active layout group it reports.
    layout_group: u32,
    /// When it first reports the active layout group.
    report: ReportGroup,
    /// Whether it pings the client in the same write that resumes the keyboard.
    ping_with_resume: bool,
    /// Whether it pauses the keyboard again in the same write that first
    /// resumes it.
    pause_after_resume: bool,
    /// The highest `ei_device` version it offers. Like libeis 1.6 with
    /// `EIS_FLAG_DEVICE_READY`, it resumes a version 3 device only after the
    /// client sends ready for it. Version 2, as offered by older libei, has
    /// no ready request.
    device_version: u32,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            layout_group: 0,
            report: ReportGroup::AfterResume,
            ping_with_resume: false,
            pause_after_resume: false,
            device_version: 3,
        }
    }
}

/// A fake EIS server offering one keyboard whose keymap has two layouts:
/// group 0 is US QWERTY, group 1 is German QWERTZ (z and y swapped, plus ü).
struct FakeEis {
    dir: PathBuf,
    socket: PathBuf,
    commands: mpsc::Sender<Command>,
    log: Arc<Mutex<ServerLog>>,
}

impl FakeEis {
    /// Start a server that reports `layout_group` as active once the keyboard
    /// is resumed.
    fn start(layout_group: u32) -> Self {
        Self::start_with(ServerOptions {
            layout_group,
            ..Default::default()
        })
    }

    fn start_with(options: ServerOptions) -> Self {
        // Shows eitype's log (filtered by RUST_LOG) for failing tests.
        let _ = env_logger::builder().is_test(true).try_init();
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eitype-fake-eis-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).expect("create a private directory for the fake EIS socket");
        let socket = dir.join("eis");
        let listener = UnixListener::bind(&socket).expect("bind the fake EIS socket");
        let keyboard = KeyboardSetup {
            keymap: Keymap::write(&dir.join("keymap"), "us,de"),
            other_keymap: Keymap::write(&dir.join("other-keymap"), "fr,us"),
            options,
        };

        let (commands, command_rx) = mpsc::channel();
        let log = Arc::new(Mutex::new(ServerLog::default()));
        let server_log = Arc::clone(&log);
        thread::spawn(move || {
            let _finished = Finished(Arc::clone(&server_log));
            let (client, _) = listener.accept().expect("accept the client");
            serve(client, keyboard, command_rx, server_log);
        });

        Self {
            dir,
            socket,
            commands,
            log,
        }
    }

    fn connect(&self, config: EiTypeConfig) -> EiType {
        // On another thread, so that a client stuck waiting for its keyboard
        // fails the test instead of hanging it.
        self.connect_in_background(config)
            .recv_timeout(TIMEOUT)
            .expect("connecting didn't finish in time")
            .expect("connect to the fake EIS server")
    }

    /// Connect on another thread, for tests where connecting waits for the
    /// server.
    fn connect_in_background(
        &self,
        config: EiTypeConfig,
    ) -> mpsc::Receiver<Result<EiType, EiTypeError>> {
        let socket = self.socket.clone();
        in_background(move || EiType::connect_socket(&socket, config))
    }

    /// What the server has seen so far.
    fn seen(&self) -> MutexGuard<'_, ServerLog> {
        lock(&self.log)
    }

    /// Have the server carry out `command` once the client has its keyboard.
    fn send(&self, command: Command) {
        self.commands
            .send(command)
            .expect("the fake EIS server stopped");
    }

    /// Have the server carry out `command`, and wait until it has sent it.
    fn run(&self, command: Command) {
        let done = self.seen().commands_done;
        self.send(command);
        self.wait_until("the server to carry out a command", |seen| {
            seen.commands_done > done
        });
    }

    fn wait_until(&self, what: &str, done: impl Fn(&ServerLog) -> bool) {
        self.wait_until_within(TIMEOUT, what, done);
    }

    fn wait_until_within(&self, timeout: Duration, what: &str, done: impl Fn(&ServerLog) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let seen = self.seen();
            if done(&seen) {
                return;
            }
            if Instant::now() >= deadline {
                let report = format!("{:#?}", *seen);
                drop(seen);
                panic!(
                    "waited {:?} for {}; the server saw {}",
                    timeout, what, report
                );
            }
            drop(seen);
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Wait until the server has accepted `count` key events, then return them all.
    fn keys_after(&self, count: usize) -> Vec<(u32, bool)> {
        self.wait_until(&format!("{} key events", count), |seen| {
            seen.keys.len() >= count
        });
        self.seen().keys.clone()
    }

    /// Ping the client and wait for the reply. The client handles events in
    /// order, so once it replies it has handled everything sent before.
    fn sync(&self) {
        let pongs = self.seen().pongs_at.len();
        self.send(Command::Ping);
        self.wait_until("the client to answer a ping", |seen| {
            seen.pongs_at.len() > pongs
        });
    }
}

impl Drop for FakeEis {
    fn drop(&mut self) {
        if thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
            return;
        }
        // Tests drop their clients before the server (declared first, so
        // dropped last). Once the server has seen its client go, it has
        // checked everything the client sent; until then, its log may be
        // missing violations.
        let deadline = Instant::now() + TIMEOUT;
        while !self.seen().finished && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        let _ = fs::remove_dir_all(&self.dir);
        let (finished, violations) = {
            let log = lock(&self.log);
            (log.finished, log.violations.clone())
        };
        if !violations.is_empty() {
            panic!(
                "the client broke the protocol:\n  {}",
                violations.join("\n  ")
            );
        }
        assert!(
            finished,
            "the fake server didn't finish within {:?}, so it may not have \
             checked everything the client sent",
            TIMEOUT
        );
    }
}

/// Marks the server finished when its thread ends, even by panicking.
struct Finished(Arc<Mutex<ServerLog>>);

impl Drop for Finished {
    fn drop(&mut self) {
        let mut log = lock(&self.0);
        if thread::panicking() {
            log.violations
                .push("the fake server panicked (see its message above)".to_string());
        }
        log.finished = true;
    }
}

/// A two-layout keymap for the fake keyboard to advertise, in a file to pass by fd.
struct Keymap {
    file: File,
    size: u32,
}

impl Keymap {
    fn write(path: &Path, layouts: &str) -> Self {
        // Ignore XKB_DEFAULT_* so the keymap is the same everywhere.
        let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            layouts,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("these tests need the system XKB data (xkeyboard-config)");
        let mut text = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        // Like Wayland compositors, include the terminating NUL in the size.
        text.push(0);
        fs::write(path, &text).expect("write the keymap");
        Self {
            file: File::open(path).expect("open the keymap"),
            size: text.len() as u32,
        }
    }
}

/// Everything the fake server needs to set up its keyboard.
struct KeyboardSetup {
    keymap: Keymap,
    /// For the keyboard that replaces the first one.
    other_keymap: Keymap,
    options: ServerOptions,
}

/// Serve one client until it disconnects, the test asks the server to
/// disconnect, or the test ends.
fn serve(
    client: UnixStream,
    keyboard: KeyboardSetup,
    commands: mpsc::Receiver<Command>,
    log: Arc<Mutex<ServerLog>>,
) {
    let context = eis::Context::new(client).expect("create the server context");
    let mut handshaker = EisHandshaker::new(&context, 1);
    let mut session: Option<Session> = None;

    loop {
        // Commands wait until the client has its keyboard.
        while let Some(session) = session.as_mut().filter(|s| s.keyboard.is_some()) {
            match commands.try_recv() {
                Ok(command) => {
                    let carry_on = session.run(command, &keyboard);
                    lock(&log).commands_done += 1;
                    if !carry_on {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        if !readable(&context) {
            continue;
        }
        if context.read().is_err() {
            return; // The client went away.
        }
        while let Some(result) = context.pending_request() {
            let PendingRequestResult::Request(request) = result else {
                continue;
            };
            match session.as_mut() {
                None => {
                    if let Some(mut response) = handshaker
                        .handle_request(request)
                        .expect("valid handshake from the client")
                    {
                        // reis creates devices at the negotiated version.
                        if let Some(version) = response.negotiated_interfaces.get_mut("ei_device") {
                            *version = (*version).min(keyboard.options.device_version);
                        }
                        session = Some(Session::new(&context, response, Arc::clone(&log)));
                    }
                }
                Some(session) => session.handle(request, &keyboard),
            }
        }
        let _ = context.flush();
    }
}

fn readable(context: &eis::Context) -> bool {
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 2_000_000,
    };
    let mut fds = [PollFd::new(context, PollFlags::IN)];
    matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0)
}

/// The fake keyboard's emulation lifecycle, as the server tracks it to
/// enforce it.
#[derive(Default)]
struct Lifecycle {
    /// The pauses (false) and resumes (true) sent, with their serials, oldest
    /// first.
    transitions: Vec<(u32, bool)>,
    /// The resume (by serial) after which the client started emulating, until
    /// it stops.
    started_after: Option<u32>,
    /// The sequence number of the latest start_emulating.
    sequence: Option<u32>,
    /// Pings sent right after pauses that the client hasn't answered yet.
    pause_pings: Vec<eis::Pingpong>,
    /// Whether the client has answered a ping sent after a pause, and not
    /// started emulating since. It has handled the pause, so it may send
    /// nothing more until it starts emulating after a resume.
    pause_handled: bool,
    /// Key events waiting for their frame.
    pending_keys: Vec<(u32, bool)>,
}

impl Lifecycle {
    fn pause(&mut self, connection: &request::Connection, device: &request::Device) {
        device.paused();
        self.transitions.push((connection.last_serial(), false));
        // Once the client answers this, it has handled the pause.
        self.pause_pings.push(connection.connection().ping(1));
    }

    fn resume(&mut self, connection: &request::Connection, device: &request::Device) {
        device.resumed();
        self.transitions.push((connection.last_serial(), true));
    }

    fn paused(&self) -> bool {
        !matches!(self.transitions.last(), Some((_, true)))
    }

    /// The pause or resume the client had handled last when it sent a request
    /// carrying `last_serial`.
    fn known(&self, last_serial: u32) -> Option<(u32, bool)> {
        self.transitions
            .iter()
            .rev()
            .find(|(serial, _)| *serial <= last_serial)
            .copied()
    }

    /// Why the client wasn't emulating when it sent a request carrying
    /// `last_serial`, if it wasn't.
    fn not_emulating(&self, last_serial: u32) -> Option<&'static str> {
        if self.pause_handled {
            return Some("after it handled a pause, before it started emulating again");
        }
        match self.known(last_serial) {
            None => Some("before the keyboard was resumed"),
            Some((_, false)) => Some("while it knew the keyboard was paused"),
            Some((resume, true)) if self.started_after != Some(resume) => {
                Some("before start_emulating, or after stop_emulating")
            }
            Some(_) => None,
        }
    }
}

/// The fake server's state once the handshake is done.
struct Session {
    converter: EisRequestConverter,
    connection: request::Connection,
    seat: request::Seat,
    keyboard: Option<(request::Device, eis::Keyboard)>,
    /// The keyboard, if it is a version 3 device, until the client sends
    /// ready for it: the server may not resume it before. The options say how.
    unready_keyboard: Option<(request::Device, eis::Keyboard, ServerOptions)>,
    /// Version 3 devices the client hasn't sent ready for yet.
    awaiting_ready: Vec<request::Device>,
    lifecycle: Lifecycle,
    log: Arc<Mutex<ServerLog>>,
}

impl Session {
    fn new(
        context: &eis::Context,
        response: reis::handshake::EisHandshakeResp,
        log: Arc<Mutex<ServerLog>>,
    ) -> Self {
        let converter = EisRequestConverter::new(context, response, 1);
        let connection = converter.handle().clone();
        let seat = connection.add_seat(Some("fake seat"), DeviceCapability::Keyboard.into());
        let _ = connection.flush();
        Self {
            converter,
            connection,
            seat,
            keyboard: None,
            unready_keyboard: None,
            awaiting_ready: Vec::new(),
            lifecycle: Lifecycle::default(),
            log,
        }
    }

    fn handle(&mut self, request: eis::Request, setup: &KeyboardSetup) {
        if let eis::Request::Pingpong(ping, eis::pingpong::Request::Done { .. }) = &request {
            self.answered(ping);
        }
        self.converter
            .handle_request(request)
            .expect("valid request from the client");
        while let Some(request) = self.converter.next_request() {
            match request {
                EisRequest::Bind(bind) => {
                    let wants_keyboard = bind.capabilities.contains(DeviceCapability::Keyboard);
                    if wants_keyboard && self.keyboard.is_none() {
                        self.add_keyboard(&setup.keymap, setup.options);
                    }
                }
                EisRequest::DeviceStartEmulating(start) => {
                    self.start_emulating(start.last_serial, start.sequence)
                }
                EisRequest::DeviceStopEmulating(stop) => self.stop_emulating(stop.last_serial),
                // reis hands these over when their frame arrives, just before it.
                EisRequest::KeyboardKey(key) => {
                    let pressed = key.state == eis::keyboard::KeyState::Press;
                    self.lifecycle.pending_keys.push((key.key, pressed));
                }
                EisRequest::Frame(frame) => self.frame(frame.last_serial),
                EisRequest::Ready(ready) => self.ready(ready.device),
                _ => {}
            }
        }
    }

    fn ready(&mut self, device: request::Device) {
        let Some(index) = self.awaiting_ready.iter().position(|d| *d == device) else {
            self.violation(format!(
                "the client sent ready for a version {} device that wasn't waiting for one",
                device.device().version()
            ));
            return;
        };
        self.awaiting_ready.remove(index);
        lock(&self.log).readies += 1;
        if let Some((keyboard_device, keyboard, options)) = self
            .unready_keyboard
            .take_if(|(unready, ..)| *unready == device)
        {
            self.start_keyboard(keyboard_device, keyboard, options);
        }
    }

    fn answered(&mut self, ping: &eis::Pingpong) {
        let pause_pings = &mut self.lifecycle.pause_pings;
        if let Some(index) = pause_pings.iter().position(|sent| sent == ping) {
            pause_pings.remove(index);
            self.lifecycle.pause_handled = true;
        } else {
            let mut log = lock(&self.log);
            let keys = log.keys.len();
            log.pongs_at.push(keys);
        }
    }

    fn violation(&self, what: String) {
        eprintln!("fake EIS server: protocol violation: {}", what);
        lock(&self.log).violations.push(what);
    }

    /// A request may only carry a serial the server has sent.
    fn check_serial(&self, request: &str, last_serial: u32) {
        let sent = self.connection.last_serial();
        if last_serial > sent {
            self.violation(format!(
                "the client sent {} with serial {}, but the last serial sent was {}",
                request, last_serial, sent
            ));
        }
    }

    fn start_emulating(&mut self, last_serial: u32, sequence: u32) {
        self.check_serial("start_emulating", last_serial);
        let known = self.lifecycle.known(last_serial);
        let problem = if self.lifecycle.pause_handled && self.lifecycle.paused() {
            Some("after it handled a pause, before a resume")
        } else {
            match known {
                None => Some("before the keyboard was resumed"),
                Some((_, false)) => Some("while it knew the keyboard was paused"),
                Some((resume, true)) if self.lifecycle.started_after == Some(resume) => {
                    Some("again without stop_emulating")
                }
                Some(_) => None,
            }
        };
        if let Some(problem) = problem {
            self.violation(format!("the client sent start_emulating {}", problem));
        }
        if let Some((resume, true)) = known {
            self.lifecycle.started_after = Some(resume);
        }
        self.lifecycle.pause_handled = false;
        if let Some(previous) = self
            .lifecycle
            .sequence
            .filter(|&previous| sequence <= previous)
        {
            self.violation(format!(
                "start_emulating sequence {} didn't go up from {}",
                sequence, previous
            ));
        }
        self.lifecycle.sequence = Some(sequence);
        let mut log = lock(&self.log);
        let keys = log.keys.len();
        log.starts_at.push(keys);
    }

    fn stop_emulating(&mut self, last_serial: u32) {
        self.check_serial("stop_emulating", last_serial);
        if let Some(why) = self.lifecycle.not_emulating(last_serial) {
            self.violation(format!("the client sent stop_emulating {}", why));
        }
        self.lifecycle.started_after = None;
        lock(&self.log).stops += 1;
    }

    fn frame(&mut self, last_serial: u32) {
        let keys = std::mem::take(&mut self.lifecycle.pending_keys);
        self.check_serial("frame", last_serial);
        if let Some(why) = self.lifecycle.not_emulating(last_serial) {
            self.violation(format!("the client sent key events {:?} {}", keys, why));
        } else if self.lifecycle.transitions.last().copied() != self.lifecycle.known(last_serial) {
            // Sent before the client handled a pause: a race the protocol
            // allows, and the server may discard them.
            eprintln!(
                "fake EIS server: discarding key events {:?} sent before the client handled a pause",
                keys
            );
        } else {
            lock(&self.log).keys.extend(keys);
        }
    }

    fn add_keyboard(&mut self, keymap: &Keymap, options: ServerOptions) {
        let device = self.add_device("fake keyboard", keymap);
        let keyboard = device.interface::<eis::Keyboard>().unwrap();
        if self.awaiting_ready.contains(&device) {
            // Resumed once the client sends ready for it.
            self.unready_keyboard = Some((device, keyboard, options));
        } else {
            self.start_keyboard(device, keyboard, options);
        }
    }

    /// Add a keyboard in place of the one that was removed.
    fn add_other_keyboard(&mut self, setup: &KeyboardSetup) {
        self.keyboard = None;
        // The new device's own; only the sequence number keeps going up.
        self.lifecycle = Lifecycle {
            sequence: self.lifecycle.sequence,
            ..Default::default()
        };
        let options = ServerOptions {
            layout_group: 0,
            ..setup.options
        };
        self.add_keyboard(&setup.other_keymap, options);
    }

    /// Add a keyboard device. The client owes a ready for it if it is a version 3
    /// device.
    fn add_device(&mut self, name: &str, keymap: &Keymap) -> request::Device {
        let device = self.seat.add_device(
            Some(name),
            DeviceType::Virtual,
            DeviceCapability::Keyboard.into(),
            |device| {
                let keyboard = device.interface::<eis::Keyboard>().unwrap();
                keyboard.keymap(KeymapType::Xkb, keymap.size, keymap.file.as_fd());
            },
        );
        if device.device().version() >= 3 {
            self.awaiting_ready.push(device.clone());
        }
        device
    }

    /// Resume the keyboard for the first time, as the options say.
    fn start_keyboard(
        &mut self,
        device: request::Device,
        keyboard: eis::Keyboard,
        options: ServerOptions,
    ) {
        let report_group = || {
            self.connection.with_next_serial(|serial| {
                keyboard.modifiers(serial, 0, 0, 0, options.layout_group)
            })
        };
        match options.report {
            ReportGroup::BeforeResume => {
                report_group();
                self.lifecycle.resume(&self.connection, &device);
            }
            ReportGroup::AfterResume => {
                self.lifecycle.resume(&self.connection, &device);
                report_group();
            }
            ReportGroup::Never => self.lifecycle.resume(&self.connection, &device),
        }
        // Each of these is flushed together with the resume, so the client
        // reads them along with it.
        if options.pause_after_resume {
            self.lifecycle.pause(&self.connection, &device);
        }
        if options.ping_with_resume {
            self.connection.connection().ping(1);
        }
        self.keyboard = Some((device, keyboard));
    }

    /// Carry out a command from the test. Returns false once disconnected.
    fn run(&mut self, command: Command, setup: &KeyboardSetup) -> bool {
        let (device, keyboard) = self.keyboard.clone().expect("no keyboard yet");
        match command {
            Command::LayoutGroup(group) => self
                .connection
                .with_next_serial(|serial| keyboard.modifiers(serial, 0, 0, 0, group)),
            Command::Ping => {
                self.connection.connection().ping(1);
            }
            Command::Pause => self.lifecycle.pause(&self.connection, &device),
            Command::Resume => self.lifecycle.resume(&self.connection, &device),
            Command::RemoveKeyboard => device.remove(),
            Command::AddKeyboard => self.add_other_keyboard(setup),
            Command::ReplaceKeyboard => {
                device.remove();
                self.add_other_keyboard(setup);
            }
            Command::AddDevice => {
                self.add_device("second keyboard", &setup.keymap);
            }
            Command::Disconnect => {
                self.connection.disconnected(
                    eis::connection::DisconnectReason::Disconnected,
                    Some("test server shutting down"),
                );
                let _ = self.connection.flush();
                return false;
            }
        }
        let _ = self.connection.flush();
        true
    }
}

/// Press-and-release events for each key in turn.
fn taps(keys: &[u32]) -> Vec<(u32, bool)> {
    keys.iter()
        .flat_map(|&key| [(key, true), (key, false)])
        .collect()
}

/// Run `f` on another thread; its result arrives on the returned channel.
fn in_background<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (result_tx, result_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = result_tx.send(f());
    });
    result_rx
}

/// Wait for the result of something run [`in_background`].
fn wait_for<T>(result: &mpsc::Receiver<T>, timeout: Duration, what: &str) -> T {
    result
        .recv_timeout(timeout)
        .unwrap_or_else(|_| panic!("waited {:?} for {}", timeout, what))
}

type StreamDone = mpsc::Receiver<(EiType, Result<(), EiTypeError>)>;

/// Run `type_stream` on another thread, reading from the returned socket's peer.
/// Dropping the returned socket is end of file.
fn stream_in_background(mut typer: EiType) -> (UnixStream, StreamDone) {
    let (input, reader) = UnixStream::pair().unwrap();
    let done = in_background(move || {
        let result = typer.type_stream(reader);
        (typer, result)
    });
    (input, done)
}

fn finish(done: &StreamDone) -> (EiType, Result<(), EiTypeError>) {
    finish_within(done, TIMEOUT)
}

fn finish_within(done: &StreamDone, timeout: Duration) -> (EiType, Result<(), EiTypeError>) {
    wait_for(done, timeout, "type_stream to return")
}

fn connection_error(result: Result<(), EiTypeError>) -> String {
    match result {
        Err(EiTypeError::Connection(message)) => message,
        other => panic!("expected a connection error, got {:?}", other),
    }
}

/// A config with a delay between key events.
fn with_delay(delay_ms: u64) -> EiTypeConfig {
    EiTypeConfig {
        delay_ms,
        ..Default::default()
    }
}

fn explicit_layout(layout_index: u32) -> EiTypeConfig {
    EiTypeConfig {
        layout_index: Some(layout_index),
        ..Default::default()
    }
}

#[test]
fn setup_then_type_text() {
    let server = FakeEis::start(0);
    let typer = server.connect(EiTypeConfig::default());
    typer.type_text("Hi").unwrap();
    let shift_h = vec![
        (KEY_LEFTSHIFT, true),
        (KEY_H, true),
        (KEY_H, false),
        (KEY_LEFTSHIFT, false),
    ];
    let expected = [shift_h, taps(&[KEY_I])].concat();
    assert_eq!(server.keys_after(expected.len()), expected);
}

#[test]
fn types_input_as_it_arrives() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    input.write_all(b"hi").unwrap();
    // Typed while the input is still open: nothing waits for end of file.
    assert_eq!(server.keys_after(4), taps(&[KEY_H, KEY_I]));

    input.write_all(b"\n").unwrap();
    drop(input);
    let (typer, result) = finish(&done);
    result.expect("end of input ends the stream cleanly");
    assert_eq!(server.keys_after(6), taps(&[KEY_H, KEY_I, KEY_ENTER]));

    // The session is still usable afterwards, e.g. for keys after the stream.
    typer.press_key("a").unwrap();
    assert_eq!(
        server.keys_after(8),
        taps(&[KEY_H, KEY_I, KEY_ENTER, KEY_A])
    );
}

#[test]
fn reassembles_a_character_split_across_writes() {
    let server = FakeEis::start(1); // German layout, which has ü
    let (mut input, done) = stream_in_background(server.connect(EiTypeConfig::default()));
    input.write_all(b"\xc3").unwrap();
    thread::sleep(Duration::from_millis(50));
    input.write_all(b"\xbc").unwrap();
    drop(input);
    finish(&done).1.unwrap();
    assert_eq!(server.keys_after(2), taps(&[KEY_LEFTBRACE]));
}

#[test]
fn answers_pings_while_waiting_for_input() {
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));
    server.sync();
    server.sync();
    drop(input);
    finish(&done).1.unwrap();
}

#[test]
fn follows_layout_switches_while_waiting_for_input() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    input.write_all(b"z").unwrap();
    server.keys_after(2);

    // The user switches to the German layout while eitype waits for input.
    server.send(Command::LayoutGroup(1));
    server.sync();
    input.write_all(b"z").unwrap();
    drop(input);
    finish(&done).1.unwrap();

    // QWERTY has z on the Z key; QWERTZ has it on the Y key.
    assert_eq!(server.keys_after(4), taps(&[KEY_Z, KEY_Y]));
}

#[test]
fn uses_a_layout_group_reported_before_the_keyboard_resumes() {
    let server = FakeEis::start_with(ServerOptions {
        layout_group: 1,
        report: ReportGroup::BeforeResume,
        ..Default::default()
    });
    let typer = server.connect(EiTypeConfig::default());
    typer.type_text("z").unwrap();
    assert_eq!(server.keys_after(2), taps(&[KEY_Y]));
}

#[test]
fn explicit_layout_index_ignores_layout_switches() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(explicit_layout(0)));

    server.send(Command::LayoutGroup(1));
    server.sync();
    input.write_all(b"z").unwrap();
    drop(input);
    finish(&done).1.unwrap();

    assert_eq!(server.keys_after(2), taps(&[KEY_Z]));
}

#[test]
fn waits_for_a_paused_keyboard_to_resume() {
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    typer.hold_modifier("shift").unwrap();
    // The server reads key events only between commands, so make sure it has
    // the press before pausing; otherwise it would discard the press as sent
    // before the pause.
    server.keys_after(1);
    let (mut input, done) = stream_in_background(typer);

    server.send(Command::Pause);
    server.sync();
    input.write_all(b"a").unwrap();
    // The server fails the test if anything is sent while the keyboard is
    // paused. A correct client sends nothing however long this is; the pause
    // gives a broken one the chance to.
    thread::sleep(Duration::from_millis(100));

    server.send(Command::Resume);
    drop(input);
    let (mut typer, result) = finish(&done);
    result.unwrap();
    typer.release_modifiers().unwrap();

    // Pausing released the held Shift, so it is pressed again once emulation
    // restarts after the resume.
    let expected = [
        vec![(KEY_LEFTSHIFT, true), (KEY_LEFTSHIFT, true)],
        taps(&[KEY_A]),
        vec![(KEY_LEFTSHIFT, false)],
    ]
    .concat();
    assert_eq!(server.keys_after(expected.len()), expected);
    assert_eq!(server.seen().starts_at, [0, 1]);
}

#[test]
fn server_disconnect_while_waiting_for_input_is_an_error() {
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    server.send(Command::Disconnect);
    // The input stays open: the error has to come from watching the EI socket.
    let message = connection_error(finish_within(&done, PROMPTLY).1);
    assert!(message.contains("ended the session"), "{}", message);
    assert!(message.contains("test server shutting down"), "{}", message);
    drop(input);
}

#[test]
fn removing_the_keyboard_ends_a_stream_waiting_for_input() {
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    server.send(Command::RemoveKeyboard);
    // The input stays open and idle: the error has to come from the EI socket.
    let message = connection_error(finish_within(&done, PROMPTLY).1);
    assert!(message.contains("removed the keyboard"), "{}", message);
    assert!(server.seen().keys.is_empty());
    drop(input);
}

#[test]
fn removing_the_keyboard_then_ending_the_input_is_an_error() {
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    server.run(Command::RemoveKeyboard);
    // End of input with nothing left to type must not hide the removal.
    drop(input);
    let message = connection_error(finish(&done).1);
    assert!(message.contains("removed the keyboard"), "{}", message);
}

#[test]
fn answers_a_ping_read_together_with_the_resume() {
    // Setup stops at the resume, so the ping read along with it waits in
    // reis's buffer, where polling the socket can't see it. It must be answered
    // whether or not anything else makes eitype look at the server again: with
    // an explicit layout index, or a layout group reported before the resume.
    let cases = [
        (ReportGroup::AfterResume, explicit_layout(0)),
        (ReportGroup::BeforeResume, EiTypeConfig::default()),
    ];
    for (report, config) in cases {
        let server = FakeEis::start_with(ServerOptions {
            report,
            ping_with_resume: true,
            ..Default::default()
        });
        let (input, done) = stream_in_background(server.connect(config));
        // The input stays idle.
        server.wait_until_within(PROMPTLY, "the ping sent with the resume", |seen| {
            seen.pongs_at.len() == 1
        });
        drop(input);
        finish(&done).1.unwrap();
    }
}

#[test]
fn connecting_answers_a_ping_read_together_with_the_resume() {
    // Without streaming nothing reads the socket after connecting (one-shot
    // typing, a long-lived Python session), so connecting must handle it.
    let server = FakeEis::start_with(ServerOptions {
        ping_with_resume: true,
        ..Default::default()
    });
    let _typer = server.connect(explicit_layout(0));
    server.wait_until_within(PROMPTLY, "the ping sent with the resume", |seen| {
        seen.pongs_at.len() == 1
    });
}

#[test]
fn connecting_waits_for_a_keyboard_paused_again_to_resume() {
    let server = FakeEis::start_with(ServerOptions {
        pause_after_resume: true,
        ..Default::default()
    });
    let connected = server.connect_in_background(EiTypeConfig::default());
    server.sync(); // The client has handled the pause, and is waiting.
    server.send(Command::Resume);

    let typer = wait_for(&connected, TIMEOUT, "connecting")
        .unwrap_or_else(|e| panic!("connecting failed: {}", e));
    typer.type_text("a").unwrap();
    assert_eq!(server.keys_after(2), taps(&[KEY_A]));
    assert_eq!(server.seen().starts_at, [0], "emulation starts once");
}

#[test]
fn connecting_gives_up_if_a_keyboard_paused_again_stays_paused() {
    let server = FakeEis::start_with(ServerOptions {
        pause_after_resume: true,
        ..Default::default()
    });
    let connected = server.connect_in_background(EiTypeConfig::default());

    match wait_for(&connected, TIMEOUT, "connecting to give up") {
        Err(EiTypeError::Connection(message)) => {
            assert!(
                message.contains("paused the keyboard while connecting"),
                "{}",
                message
            )
        }
        Err(other) => panic!("expected a connection error, got {:?}", other),
        Ok(_) => panic!("connected while the keyboard was paused"),
    }
    server.wait_until("the client to disconnect", |seen| seen.finished);
    let seen = server.seen();
    assert!(seen.starts_at.is_empty(), "{:?}", seen.starts_at);
    assert!(seen.keys.is_empty(), "{:?}", seen.keys);
}

#[test]
fn answers_pings_during_the_delay_between_key_events() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(with_delay(LONG_DELAY_MS)));

    input.write_all(b"a").unwrap();
    server.keys_after(1); // 'a' is down; its release follows the delay
    server.sync();
    assert_eq!(
        server.seen().pongs_at,
        [1],
        "the ping must be answered while the key is down, not after the delay"
    );

    // End the session rather than wait out the delays.
    server.send(Command::Disconnect);
    connection_error(finish_within(&done, PROMPTLY).1);
    drop(input);
}

#[test]
fn sends_nothing_while_paused_partway_through_a_character() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(with_delay(LONG_DELAY_MS)));

    input.write_all(b"ab").unwrap();
    server.keys_after(1); // 'a' is down; its release follows the delay
    server.send(Command::Pause);
    server.sync(); // The client has handled the pause, long before the delay ends.
    server.send(Command::Resume);

    // The pause released 'a' on the server's side, so its release is dropped
    // rather than sent before emulation restarts. 'b' is typed after it does.
    assert_eq!(server.keys_after(2)[..2], [(KEY_A, true), (KEY_B, true)]);
    assert_eq!(server.seen().starts_at, [0, 1]);

    // End the session rather than wait out the delays.
    server.send(Command::Disconnect);
    connection_error(finish_within(&done, PROMPTLY).1);
    drop(input);
}

#[test]
fn keys_after_a_stream_wait_for_a_paused_keyboard_to_resume() {
    // `eitype -M ctrl - -k return`, with the keyboard paused while stdin is
    // idle and still paused at the end of input.
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    typer.hold_modifier("ctrl").unwrap();
    server.keys_after(1); // The server must have the press before the pause.
    let (input, done) = stream_in_background(typer);
    server.send(Command::Pause);
    server.sync();
    drop(input);
    let (mut typer, result) = finish_within(&done, PROMPTLY);
    result.expect("end of input while paused ends the stream cleanly");

    let keys_done = in_background(move || {
        let result = typer
            .execute_action_serviced(&Action::Key("return".to_string()))
            .and_then(|()| typer.release_modifiers());
        (typer, result)
    });
    // Waiting for the resume, the client keeps up with the server and sends
    // nothing (the server fails the test if it does).
    server.sync();
    server.send(Command::Resume);
    let (_typer, result) = wait_for(&keys_done, TIMEOUT, "Return to be pressed");
    result.unwrap();

    // Emulation restarts and Ctrl, which the pause released, goes down again
    // before Return.
    let expected = [
        vec![(KEY_LEFTCTRL, true), (KEY_LEFTCTRL, true)],
        taps(&[KEY_ENTER]),
        vec![(KEY_LEFTCTRL, false)],
    ]
    .concat();
    assert_eq!(server.keys_after(expected.len()), expected);
    assert_eq!(server.seen().starts_at, [0, 1]);
}

#[test]
fn keys_after_a_stream_restart_emulation_after_a_pause() {
    // The keyboard was paused and resumed while stdin was idle, so emulation
    // has to start again before text or keys after `-` go out.
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));
    server.send(Command::Pause);
    server.sync();
    server.send(Command::Resume);
    server.sync();
    drop(input);
    let (mut typer, result) = finish(&done);
    result.unwrap();

    typer
        .execute_action_serviced(&Action::Type("a".to_string()))
        .unwrap();
    typer
        .execute_action_serviced(&Action::Key("return".to_string()))
        .unwrap();
    assert_eq!(server.keys_after(4), taps(&[KEY_A, KEY_ENTER]));
    assert_eq!(server.seen().starts_at, [0, 0]);
}

#[test]
fn ending_the_input_while_paused_exits_without_waiting() {
    // `eitype -M ctrl -` with the keyboard paused at the end of input. Nothing
    // is left to type, so eitype finishes without waiting for a resume. The
    // pause released Ctrl and ended emulation, so nothing is sent either.
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    typer.hold_modifier("ctrl").unwrap();
    server.keys_after(1); // The server must have the press before the pause.
    let (input, done) = stream_in_background(typer);
    server.send(Command::Pause);
    server.sync();
    drop(input);
    let (mut typer, result) = finish_within(&done, PROMPTLY);
    result.unwrap();

    let closed = in_background(move || {
        let result = typer.release_modifiers();
        drop(typer);
        result
    });
    wait_for(&closed, PROMPTLY, "the modifiers to be released").unwrap();
    server.wait_until("the client to disconnect", |seen| seen.finished);
    let seen = server.seen();
    assert_eq!(seen.keys, [(KEY_LEFTCTRL, true)]);
    assert_eq!(seen.stops, 0);
}

#[test]
fn invalid_utf8_types_what_came_before_it_then_fails() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(EiTypeConfig::default()));

    input.write_all(b"ok\xffno").unwrap();
    let (_typer, result) = finish(&done);
    match result {
        Err(EiTypeError::Input(message)) => assert!(message.contains("0xff"), "{}", message),
        other => panic!("expected an input error, got {:?}", other),
    }
    assert_eq!(server.keys_after(4), taps(&[KEY_O, KEY_K]));
    drop(input);
}

#[test]
fn connecting_sends_ready_before_the_keyboard_is_resumed() {
    // The fake server offers a version 3 device by default and resumes it
    // only after the client sends ready, as libeis 1.6 servers can require.
    let server = FakeEis::start(0);
    let typer = server.connect(EiTypeConfig::default());
    assert_eq!(server.seen().readies, 1);
    typer.type_text("a").unwrap();
    assert_eq!(server.keys_after(2), taps(&[KEY_A]));
}

#[test]
fn a_version_2_keyboard_gets_no_ready() {
    // Servers built on libei 1.5 or older offer version 2 devices, which
    // have no ready request. The fake server counts one as a violation.
    let server = FakeEis::start_with(ServerOptions {
        device_version: 2,
        ..Default::default()
    });
    let typer = server.connect(EiTypeConfig::default());
    typer.type_text("a").unwrap();
    assert_eq!(server.keys_after(2), taps(&[KEY_A]));
    assert_eq!(server.seen().readies, 0);
}

#[test]
fn a_device_added_while_streaming_gets_ready() {
    let server = FakeEis::start(0);
    let (input, done) = stream_in_background(server.connect(EiTypeConfig::default()));
    server.send(Command::AddDevice);
    server.wait_until("a ready for the second device", |seen| seen.readies == 2);
    drop(input);
    finish(&done).1.unwrap();
}

/// Type `text` as `EiType::execute_action_serviced` does.
fn type_serviced(typer: &mut EiType, text: &str) {
    typer
        .execute_action_serviced(&Action::Type(text.to_string()))
        .unwrap();
}

#[test]
fn an_open_connection_follows_a_layout_switch() {
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    type_serviced(&mut typer, "z");
    // Nothing looks at the server between two texts.
    server.run(Command::LayoutGroup(1));
    type_serviced(&mut typer, "z");
    assert_eq!(server.keys_after(4), taps(&[KEY_Z, KEY_Y]));
}

#[test]
fn an_open_connection_moves_to_a_new_keyboard() {
    // A version 3 keyboard is resumed once the client has sent ready for it, a
    // version 2 one in the same write that adds it.
    for device_version in [2, 3] {
        // The old keymap's second layout is active, the new one's first. So this
        // also checks that the old index isn't kept.
        let server = FakeEis::start_with(ServerOptions {
            layout_group: 1,
            device_version,
            ..Default::default()
        });
        let mut typer = server.connect(EiTypeConfig::default());
        type_serviced(&mut typer, "z");
        server.keys_after(2); // The server drops what it reads after the removal.
        server.run(Command::ReplaceKeyboard);
        type_serviced(&mut typer, "z");
        assert_eq!(server.keys_after(4), taps(&[KEY_Y, KEY_W]));
        assert_eq!(server.seen().starts_at, [0, 2]);

        // The new keyboard's layout is followed too.
        server.run(Command::LayoutGroup(1));
        type_serviced(&mut typer, "z");
        assert_eq!(server.keys_after(6), taps(&[KEY_Y, KEY_W, KEY_Z]));
    }
}

#[test]
fn an_explicit_layout_index_also_goes_for_a_new_keyboard() {
    let server = FakeEis::start(0);
    let mut typer = server.connect(explicit_layout(1));
    type_serviced(&mut typer, "z");
    server.keys_after(2);
    server.run(Command::ReplaceKeyboard);
    type_serviced(&mut typer, "z");
    // Index 1 is German in the first keymap, US in the second.
    assert_eq!(server.keys_after(4), taps(&[KEY_Y, KEY_Z]));
}

#[test]
fn a_stream_moves_to_a_new_keyboard() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(EiTypeConfig::default()));
    input.write_all(b"z").unwrap();
    server.keys_after(2);
    server.send(Command::ReplaceKeyboard);
    server.sync();
    input.write_all(b"z").unwrap();
    drop(input);
    finish(&done).1.unwrap();
    assert_eq!(server.keys_after(4), taps(&[KEY_Z, KEY_W]));
}

#[test]
fn waits_a_moment_for_a_new_keyboard() {
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    server.run(Command::RemoveKeyboard);
    let typed = in_background(move || {
        type_serviced(&mut typer, "z");
        typer
    });
    server.sync(); // The client has handled the removal.
    server.send(Command::AddKeyboard);
    wait_for(&typed, PROMPTLY, "the text to be typed");
    assert_eq!(server.keys_after(2), taps(&[KEY_W]));
}

/// GNOME never releases a key that is down when it replaces the keyboard, and
/// ignores that key from then on. So typing must stop with an error.
#[test]
fn replacing_the_keyboard_during_a_text_is_an_error() {
    let server = FakeEis::start(0);
    let (mut input, done) = stream_in_background(server.connect(with_delay(LONG_DELAY_MS)));
    input.write_all(b"zz").unwrap();
    server.keys_after(1); // The first 'z' is down; its release follows the delay
    server.send(Command::ReplaceKeyboard);
    let (mut typer, result) = finish_within(&done, PROMPTLY);
    let message = connection_error(result);
    assert!(message.contains("removed the keyboard"), "{}", message);

    // It stays an error, as that key would still be missing.
    let later = typer.execute_action_serviced(&Action::Type("z".to_string()));
    connection_error(later);
    assert_eq!(server.seen().keys, [(KEY_Z, true)]);
    drop(input);
}

#[test]
fn replacing_the_keyboard_while_a_modifier_is_held_is_an_error() {
    let server = FakeEis::start(0);
    let mut typer = server.connect(EiTypeConfig::default());
    typer.hold_modifier("ctrl").unwrap();
    server.keys_after(1);
    server.run(Command::ReplaceKeyboard);
    for _ in 0..2 {
        connection_error(typer.execute_action_serviced(&Action::Key("return".to_string())));
        typer.release_modifiers().unwrap();
    }
    assert_eq!(server.seen().keys, [(KEY_LEFTCTRL, true)]);
}

/// An `eitype -` that has to ask the desktop for the active layout, as on KDE.
struct AskingEitype {
    /// Declared first, so that eitype has gone when the server is dropped.
    process: Child,
    input: Option<ChildStdin>,
    server: FakeEis,
}

impl AskingEitype {
    /// Start it with US as the active layout.
    fn start(args: &[&str]) -> Self {
        let server = FakeEis::start_with(ServerOptions {
            report: ReportGroup::Never,
            ..Default::default()
        });
        // Stands in for the program that asks KDE.
        let program = server.dir.join("qdbus6");
        let script = "#!/bin/sh\nread answer < \"${0%/*}/answer\"\n\
            [ $answer = never ] && exec /bin/sleep 30\necho $answer\n";
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        desktop_answers(&server, "0");
        let mut process = Process::new(env!("CARGO_BIN_EXE_eitype"))
            .arg("--socket")
            .arg(&server.socket)
            .args(args)
            .arg("-")
            .env("XDG_CURRENT_DESKTOP", "KDE")
            .env("PATH", &server.dir)
            .stdin(Stdio::piped())
            .spawn()
            .expect("run eitype");
        let input = process.stdin.take();
        Self {
            process,
            input,
            server,
        }
    }

    fn type_text(&mut self, text: &str) {
        let input = self.input.as_mut().unwrap();
        input.write_all(text.as_bytes()).unwrap();
    }

    /// End its input and wait until it is done. Returns the keys it has typed.
    fn finish(mut self) -> Vec<(u32, bool)> {
        self.input = None;
        assert!(self.process.wait().unwrap().success());
        self.server
            .wait_until("eitype to disconnect", |seen| seen.finished);
        let keys = self.server.seen().keys.clone();
        keys
    }
}

/// Set what the desktop answers from now on: the index of the active layout, or
/// "never".
fn desktop_answers(server: &FakeEis, answer: &str) {
    // Replaced in one step, so that the script never reads an empty file.
    let new = server.dir.join("new-answer");
    fs::write(&new, format!("{}\n", answer)).unwrap();
    fs::rename(new, server.dir.join("answer")).unwrap();
}

#[test]
fn asks_the_desktop_for_each_piece_of_input() {
    let mut eitype = AskingEitype::start(&[]);
    // Each comes right after the one before, so an answer isn't kept for the next.
    for (answer, text, count) in [("0", "z", 2), ("1", "z", 4), ("0", "z", 6)] {
        desktop_answers(&eitype.server, answer);
        eitype.type_text(text);
        eitype.server.keys_after(count);
    }
    assert_eq!(eitype.finish(), taps(&[KEY_Z, KEY_Y, KEY_Z]));
}

#[test]
fn asks_the_desktop_again_during_a_long_text() {
    let mut eitype = AskingEitype::start(&["--delay", "20"]);
    // One piece of input, which takes 2 seconds to type.
    eitype.type_text(&"z".repeat(50));
    eitype.server.keys_after(4);
    desktop_answers(&eitype.server, "1");
    let keys = eitype.finish();
    let before = keys.iter().take_while(|(key, _)| *key == KEY_Z).count() / 2;
    assert!((2..50).contains(&before), "typed {} letters on US", before);
    let expected = [vec![KEY_Z; before], vec![KEY_Y; 50 - before]].concat();
    assert_eq!(keys, taps(&expected));
}

#[test]
fn a_desktop_that_never_answers_does_not_stop_typing() {
    let mut eitype = AskingEitype::start(&[]);
    desktop_answers(&eitype.server, "1");
    eitype.type_text("z");
    eitype.server.keys_after(2);
    desktop_answers(&eitype.server, "never");
    let start = Instant::now();
    eitype.type_text("zz");
    // The last known layout is used.
    assert_eq!(eitype.finish(), taps(&[KEY_Y, KEY_Y, KEY_Y]));
    // The program that asks takes 30 seconds; the time limit is one.
    let took = start.elapsed();
    assert!(
        (Duration::from_millis(900)..TIMEOUT).contains(&took),
        "took {:?}",
        took
    );
}
