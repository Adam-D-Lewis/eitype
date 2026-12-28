//! `close()` must not end the session before the EI server has processed every
//! key: GNOME drops the rest when the process exits (issue #28).
//!
//! These tests run against a fake EI server on a private socket. They never
//! reach a real desktop and never type into a real window.

use eitype::{EiType, EiTypeConfig};
use reis::eis::{self, callback::Callback, device::DeviceType, keyboard::KeyState, Keyboard};
use reis::handshake::EisHandshaker;
use reis::request::{Device, DeviceCapability, EisRequest, EisRequestConverter, Seat};
use reis::PendingRequestResult;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::fs::File;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TEXT: &str = "the quick brown fox";

/// Keys that make the fake server do something, for a client in another process.
/// F1 switches to the second keyboard layout, and F2 pauses the keyboard.
const KEY_F1: u32 = 59;
const KEY_F2: u32 = 60;

/// What the fake server does when the client asks for a sync.
#[derive(Clone, Copy)]
enum OnSync {
    /// Answer late, like a desktop that is still working through the keys.
    AnswerLate,
    /// Create a file `asked` beside the socket, and answer once there is a file
    /// `answer`. For a client in another process, which can wait for the one and
    /// create the other.
    AnswerWhenTold,
    /// Ping the client, and answer only once it has replied.
    PingFirst,
    /// Never answer, like a desktop that is stuck.
    Ignore,
    /// Close the connection instead of answering.
    HangUp,
    /// Read nothing more once the keyboard is ready, so that the socket fills up.
    StopReading,
    /// Pause the keyboard just before answering, like a desktop that locks.
    PauseFirst,
    /// Be gone already: leave right after the last key of [`TEXT`].
    AlreadyGone,
}

/// What the fake server saw or did, in order. Key presses are only counted.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Keys(usize),
    Sync,
    Answered,
    Disconnect,
}

struct FakeServer {
    dir: PathBuf,
    socket: PathBuf,
    thread: JoinHandle<Vec<Seen>>,
}

impl FakeServer {
    fn start(on_sync: OnSync) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eitype-close-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir); // Left over from a failed test.
        std::fs::create_dir(&dir).expect("create a directory for the socket");
        let socket = dir.join("eis");
        let listener = UnixListener::bind(&socket).expect("bind the socket");
        let files = dir.clone();
        let thread = thread::spawn(move || {
            let (client, _) = listener.accept().expect("accept the client");
            serve(client, on_sync, &files)
        });
        Self {
            dir,
            socket,
            thread,
        }
    }

    fn connect(&self) -> EiType {
        // An explicit layout index, so that eitype doesn't ask the desktop.
        let config = EiTypeConfig {
            layout_index: Some(0),
            ..Default::default()
        };
        EiType::connect_socket(&self.socket, config).expect("connect to the fake server")
    }

    /// Everything the server saw, once the client has gone.
    fn finish(self) -> Vec<Seen> {
        let seen = self.thread.join().expect("the fake server panicked");
        let _ = std::fs::remove_dir_all(&self.dir);
        seen
    }
}

fn readable(context: &eis::Context, timeout: Duration) -> bool {
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let mut fds = [PollFd::new(context, PollFlags::IN)];
    poll(&mut fds, Some(&timeout)).expect("poll the client") > 0
}

/// How long the server takes to answer with [`OnSync::AnswerLate`].
const ANSWER_DELAY: Duration = Duration::from_millis(300);

/// Offer a keyboard to one client, and record what it does until it leaves.
///
/// Also writes every key to a file `keys` beside the socket, for a client in another
/// process: one byte with its code when pressed, and with 128 more when released.
fn serve(client: UnixStream, on_sync: OnSync, files: &Path) -> Vec<Seen> {
    let mut keys = File::create(files.join("keys")).expect("create a file");
    let context = eis::Context::new(client).expect("create the server context");
    let mut handshaker = EisHandshaker::new(&context, 1);
    let mut session: Option<(EisRequestConverter, Seat)> = None;
    // A sync waiting for its answer, and when to give it (None: after a pong).
    // Meanwhile the client's requests are still handled in order, so anything it
    // sends before the answer is recorded before it.
    let mut unanswered: Option<(Callback, Option<Instant>)> = None;
    let mut keyboard: Option<Device> = None;
    let mut seen = Vec::new();

    loop {
        let answer_at = unanswered.as_ref().and_then(|(_, at)| *at);
        let patience = match answer_at {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => Duration::from_secs(20),
        };
        if !readable(&context, patience) {
            assert!(answer_at.is_some(), "the client went quiet; saw {:?}", seen);
            if matches!(on_sync, OnSync::AnswerWhenTold) && !files.join("answer").exists() {
                let (_, at) = unanswered.as_mut().unwrap();
                *at = Some(Instant::now() + Duration::from_millis(10));
                continue;
            }
            unanswered.take().unwrap().0.done(0);
            seen.push(Seen::Answered);
            let _ = context.flush();
            continue;
        }
        if context.read().is_err() {
            return seen; // The client left.
        }
        while let Some(message) = context.pending_request() {
            let PendingRequestResult::Request(request) = message else {
                panic!("invalid message from the client");
            };
            let Some((converter, seat)) = session.as_mut() else {
                if let Some(response) = handshaker.handle_request(request).expect("handshake") {
                    let converter = EisRequestConverter::new(&context, response, 1);
                    let seat = converter
                        .handle()
                        .add_seat(Some("seat"), DeviceCapability::Keyboard.into());
                    session = Some((converter, seat));
                }
                continue;
            };
            match request {
                eis::Request::Connection(_, eis::connection::Request::Sync { callback }) => {
                    seen.push(Seen::Sync);
                    match on_sync {
                        OnSync::AnswerLate => {
                            unanswered = Some((callback, Some(Instant::now() + ANSWER_DELAY)));
                        }
                        OnSync::AnswerWhenTold => {
                            std::fs::write(files.join("asked"), "").expect("create a file");
                            unanswered = Some((callback, Some(Instant::now())));
                        }
                        OnSync::PingFirst => {
                            converter.handle().connection().ping(1);
                            unanswered = Some((callback, None));
                        }
                        OnSync::Ignore => {}
                        OnSync::HangUp => return seen,
                        OnSync::AlreadyGone | OnSync::StopReading => {
                            unreachable!("doesn't get as far as the sync")
                        }
                        OnSync::PauseFirst => {
                            keyboard.as_ref().expect("no keyboard yet").paused();
                            callback.done(0);
                            seen.push(Seen::Answered);
                        }
                    }
                }
                eis::Request::Pingpong(..) => {
                    if let Some((callback, _)) = unanswered.take() {
                        callback.done(0);
                        seen.push(Seen::Answered);
                    }
                }
                request => converter.handle_request(request).expect("valid request"),
            }
            while let Some(request) = converter.next_request() {
                if let EisRequest::KeyboardKey(key) = &request {
                    match (key.key, key.state, &keyboard) {
                        (KEY_F1, KeyState::Released, Some(device)) => {
                            let keyboard = device.interface::<Keyboard>().unwrap();
                            converter
                                .handle()
                                .with_next_serial(|serial| keyboard.modifiers(serial, 0, 0, 0, 1));
                        }
                        (KEY_F2, KeyState::Released, Some(device)) => device.paused(),
                        _ => {}
                    }
                    // Sent before the key is written, for a client that waits for that.
                    let _ = context.flush();
                    let released = key.state == KeyState::Released;
                    let byte = key.key as u8 + if released { 128 } else { 0 };
                    keys.write_all(&[byte]).expect("write a key");
                }
                match request {
                    EisRequest::Bind(_) => {
                        let device = seat.add_device(
                            Some("keyboard"),
                            DeviceType::Virtual,
                            DeviceCapability::Keyboard.into(),
                            |_| {},
                        );
                        device.resumed();
                        keyboard = Some(device);
                        if matches!(on_sync, OnSync::StopReading) {
                            let _ = context.flush();
                            // Longer than the client takes to give up.
                            thread::sleep(Duration::from_secs(15));
                            return seen;
                        }
                    }
                    EisRequest::KeyboardKey(key) if key.state == KeyState::Press => {
                        if let Some(Seen::Keys(count)) = seen.last_mut() {
                            *count += 1;
                        } else {
                            seen.push(Seen::Keys(1));
                        }
                    }
                    EisRequest::KeyboardKey(_) => {
                        let all = seen == [Seen::Keys(TEXT.len())];
                        if all && matches!(on_sync, OnSync::AlreadyGone) {
                            return seen;
                        }
                    }
                    EisRequest::Disconnect => seen.push(Seen::Disconnect),
                    _ => {}
                }
            }
        }
        let _ = context.flush();
    }
}

/// All keys, then a sync that is answered before the client disconnects.
fn waited_for_all_keys() -> Vec<Seen> {
    vec![
        Seen::Keys(TEXT.len()),
        Seen::Sync,
        Seen::Answered,
        Seen::Disconnect,
    ]
}

#[test]
fn close_waits_for_the_server() {
    let server = FakeServer::start(OnSync::AnswerLate);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    typer.close();
    drop(typer); // Must not sync or disconnect a second time.
    assert_eq!(server.finish(), waited_for_all_keys());
}

#[test]
fn drop_waits_for_the_server() {
    let server = FakeServer::start(OnSync::AnswerLate);
    let typer = server.connect();
    typer.type_text(TEXT).unwrap();
    drop(typer);
    assert_eq!(server.finish(), waited_for_all_keys());
}

#[test]
fn command_waits_for_the_server() {
    let server = FakeServer::start(OnSync::AnswerLate);
    let output = Command::new(env!("CARGO_BIN_EXE_eitype"))
        .arg("--socket")
        .arg(&server.socket)
        .args(["--layout-index", "0", TEXT])
        .output()
        .expect("run eitype");
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(server.finish(), waited_for_all_keys());
}

#[test]
fn close_answers_pings_while_waiting() {
    let server = FakeServer::start(OnSync::PingFirst);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    typer.close();
    drop(typer);
    assert_eq!(server.finish(), waited_for_all_keys());
}

#[test]
fn close_gives_up_on_a_stuck_server() {
    let server = FakeServer::start(OnSync::Ignore);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    let start = Instant::now();
    typer.close();
    let took = start.elapsed();
    drop(typer);
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(10)).contains(&took),
        "close() took {:?}",
        took
    );
    assert_eq!(
        server.finish(),
        [Seen::Keys(TEXT.len()), Seen::Sync, Seen::Disconnect]
    );
}

#[test]
fn close_returns_at_once_if_the_server_hangs_up() {
    let server = FakeServer::start(OnSync::HangUp);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    let start = Instant::now();
    typer.close();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(server.finish(), [Seen::Keys(TEXT.len()), Seen::Sync]);
}

#[test]
fn close_returns_at_once_if_the_server_is_already_gone() {
    let server = FakeServer::start(OnSync::AlreadyGone);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    assert_eq!(server.finish(), [Seen::Keys(TEXT.len())]);
    let start = Instant::now();
    typer.close();
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn close_does_not_wait_for_a_paused_keyboard() {
    let server = FakeServer::start(OnSync::PauseFirst);
    let mut typer = server.connect();
    typer.type_text(TEXT).unwrap();
    let start = Instant::now();
    typer.close();
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(typer);
    assert_eq!(server.finish(), waited_for_all_keys());
}

/// Sending can block too, and must not add to the time spent waiting.
#[test]
fn close_gives_up_in_time_if_nothing_can_be_sent() {
    let server = FakeServer::start(OnSync::StopReading);
    let mut typer = server.connect();
    typer.hold_modifier("shift").unwrap();
    typer.hold_modifier("ctrl").unwrap();
    typer
        .type_text(&TEXT.repeat(2000))
        .expect_err("the socket should fill up");
    let start = Instant::now();
    typer.close();
    let took = start.elapsed();
    let _ = std::fs::remove_dir_all(&server.dir);
    assert!(took < Duration::from_secs(6), "close() took {:?}", took);
}

/// Run a script from this folder in the Python that `EITYPE_TEST_PYTHON` names.
fn run_python(script: &str, server: &FakeServer, args: &[&str]) {
    let python = std::env::var("EITYPE_TEST_PYTHON").expect("EITYPE_TEST_PYTHON is not set");
    let status = Command::new(python)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(script),
        )
        .arg(&server.socket)
        .args(args)
        .status()
        .expect("run Python");
    assert!(status.success(), "{} {:?}: {:?}", script, args, status);
}

/// Needs a Python with eitype installed, so it only runs on request:
/// ```sh
/// EITYPE_TEST_PYTHON=python cargo test --test close -- --ignored
/// ```
#[test]
#[ignore = "needs EITYPE_TEST_PYTHON, a Python with eitype installed"]
fn python_threads_run_while_close_waits() {
    for how in ["close", "with"] {
        let server = FakeServer::start(OnSync::AnswerWhenTold);
        run_python("close_threads.py", &server, &[how]);
        // One sync and nothing after the text, whatever the other thread tried.
        assert_eq!(server.finish(), waited_for_all_keys(), "{}", how);
    }
}

/// Runs on request, like the test above.
#[test]
#[ignore = "needs EITYPE_TEST_PYTHON, a Python with eitype installed"]
fn python_threads_run_while_one_types() {
    let server = FakeServer::start(OnSync::AnswerLate);
    run_python("type_threads.py", &server, &[]);
    // close() let the other threads finish: no key came after its sync.
    let seen = server.finish();
    assert!(
        matches!(
            seen[..],
            [Seen::Keys(_), Seen::Sync, Seen::Answered, Seen::Disconnect]
        ),
        "{:?}",
        seen
    );
}

/// Runs on request, like the tests above.
#[test]
#[ignore = "needs EITYPE_TEST_PYTHON, a Python with eitype installed"]
fn python_follows_a_layout_switch() {
    let server = FakeServer::start(OnSync::AnswerLate);
    run_python("follow_layout.py", &server, &[]);
    server.finish();
}
