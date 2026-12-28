//! Checks what arrives when the `eitype` command types a longer text, not just
//! that typing reports no error (issue #28).
//!
//! It types into the focused window, so it needs a Wayland desktop with EI
//! support, and a focused window that writes what it receives to a file right
//! away. For example, in a terminal that keeps the focus:
//! ```sh
//! stty raw -echo; cat > /tmp/typed.txt
//! ```
//! Then, from another terminal or over SSH:
//! ```sh
//! EITYPE_TYPED_FILE=/tmp/typed.txt cargo test \
//!     --features wayland-integration-tests --test arrival -- --ignored
//! ```

#![cfg(feature = "wayland-integration-tests")]

use std::process::Command;
use std::time::{Duration, Instant};

/// Without the fix a run often arrived whole by luck, so repeat it.
const RUNS: usize = 5;

#[test]
#[ignore = "needs EITYPE_TYPED_FILE, see the top of this file"]
fn long_text_from_the_command_arrives_whole() {
    let file = std::env::var("EITYPE_TYPED_FILE").expect("EITYPE_TYPED_FILE is not set");
    let typed = || std::fs::read_to_string(&file).expect("read EITYPE_TYPED_FILE");

    for run in 1..=RUNS {
        let text = format!("{} The quick brown fox jumps over the lazy dog. ", run).repeat(10);
        let before = typed().len();
        let status = Command::new(env!("CARGO_BIN_EXE_eitype"))
            .arg(&text)
            .status()
            .expect("run eitype");
        assert!(status.success());

        // The window may take a moment to write the last keys.
        let deadline = Instant::now() + Duration::from_secs(3);
        while typed().len() < before + text.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(&typed()[before..], text, "run {} of {}", run, RUNS);
    }
}
