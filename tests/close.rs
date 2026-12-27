//! `close()` must not end the session before the EI server has processed every
//! key: GNOME drops the rest when the process exits (issue #28).
//!
//! These tests run against a fake EI server on a private socket. They never
//! reach a real desktop and never type into a real window.

use eitype::{EiType, EiTypeConfig};
use reis::eis::{self, callback::Callback, device::DeviceType, keyboard::KeyState};
use reis::handshake::EisHandshaker;
use reis::request::{Device, DeviceCapability, EisRequest, EisRequestConverter, Seat};
use reis::PendingRequestResult;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TEXT: &str = "the quick brown fox";

/// What the fake server does when the client asks for a sync.
#[derive(Clone, Copy)]
enum OnSync {
    /// Answer late, like a desktop that is still working through the keys.
    AnswerLate,
    /// Ping the client, and answer only once it has replied.
    PingFirst,
    /// Never answer, like a desktop that is stuck.
    Ignore,
    /// Close the connection instead of answering.
    HangUp,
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
    /// The client sent something, or left, before its sync was answered.
    DidNotWait,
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
        std::fs::create_dir(&dir).expect("create a directory for the socket");
        let socket = dir.join("eis");
        let listener = UnixListener::bind(&socket).expect("bind the socket");
        let thread = thread::spawn(move || {
            let (client, _) = listener.accept().expect("accept the client");
            serve(client, on_sync)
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

/// Offer a keyboard to one client, and record what it does until it leaves.
fn serve(client: UnixStream, on_sync: OnSync) -> Vec<Seen> {
    let context = eis::Context::new(client).expect("create the server context");
    let mut handshaker = EisHandshaker::new(&context, 1);
    let mut session: Option<(EisRequestConverter, Seat)> = None;
    let mut unanswered: Option<Callback> = None;
    let mut keyboard: Option<Device> = None;
    let mut seen = Vec::new();

    loop {
        assert!(
            readable(&context, Duration::from_secs(20)),
            "the client went quiet; saw {:?}",
            seen
        );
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
                        .add_seat(Some("seat"), &[DeviceCapability::Keyboard]);
                    session = Some((converter, seat));
                }
                continue;
            };
            match request {
                eis::Request::Connection(_, eis::connection::Request::Sync { callback }) => {
                    seen.push(Seen::Sync);
                    match on_sync {
                        OnSync::AnswerLate => {
                            if readable(&context, Duration::from_millis(300)) {
                                seen.push(Seen::DidNotWait);
                            }
                            callback.done(0);
                            seen.push(Seen::Answered);
                        }
                        OnSync::PingFirst => {
                            converter.handle().connection().ping(1);
                            unanswered = Some(callback);
                        }
                        OnSync::Ignore => {}
                        OnSync::HangUp => return seen,
                        OnSync::AlreadyGone => unreachable!("left before the sync"),
                        OnSync::PauseFirst => {
                            keyboard.as_ref().expect("no keyboard yet").paused();
                            callback.done(0);
                            seen.push(Seen::Answered);
                        }
                    }
                }
                eis::Request::Pingpong(..) => {
                    if let Some(callback) = unanswered.take() {
                        callback.done(0);
                        seen.push(Seen::Answered);
                    }
                }
                request => converter.handle_request(request).expect("valid request"),
            }
            while let Some(request) = converter.next_request() {
                match request {
                    EisRequest::Bind(_) => {
                        let device = seat.add_device(
                            Some("keyboard"),
                            DeviceType::Virtual,
                            &[DeviceCapability::Keyboard],
                            |_| {},
                        );
                        device.resumed();
                        keyboard = Some(device);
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
