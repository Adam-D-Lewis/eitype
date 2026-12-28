//! Typing text from a byte stream, such as stdin, as it arrives.

use crate::keystroke::{tap_with, Tap};
use crate::session::Serviced;
use crate::{EiType, EiTypeError};
use log::{debug, info};
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};

/// How much to read at a time. A read returns whatever has arrived, so this only
/// limits how much is typed before looking for more input.
const READ_SIZE: usize = 8192;

impl EiType {
    /// Type text from `reader` as it arrives, until end of file, over this
    /// session.
    ///
    /// Each read is typed as soon as it arrives; nothing waits for a newline or
    /// for end of file, so a long-running writer such as a pipe or FIFO can send
    /// many snippets through one session. Newlines are typed as Return, as with
    /// [`type_text`](Self::type_text).
    ///
    /// The input must be UTF-8. A character split across reads is put back
    /// together; invalid UTF-8 stops typing with [`EiTypeError::Input`] after
    /// everything before it has been typed.
    ///
    /// While waiting for input, and while typing (including during the delay
    /// between key events), this keeps handling events from the EI server: it
    /// answers pings, follows keyboard layout switches (unless `layout_index`
    /// was set explicitly), and sends nothing while the server has the keyboard
    /// paused, carrying on once it resumes. If the server replaces the keyboard
    /// while this waits for input, this goes on with the new one. If it does so while
    /// typing or while a modifier is held, removes the keyboard, or ends the session,
    /// this returns [`EiTypeError::Connection`], even with no input pending; it
    /// doesn't reconnect.
    ///
    /// If the input ends while the keyboard is paused, this returns without
    /// waiting for it to resume. Run anything that follows with
    /// [`execute_action_serviced`](Self::execute_action_serviced), which waits.
    ///
    /// `reader` must not buffer internally: pass something like a
    /// [`File`](std::fs::File) or [`UnixStream`](std::os::unix::net::UnixStream),
    /// not a `BufReader` or [`StdinLock`](std::io::StdinLock). New input is
    /// detected by polling the file descriptor, which can't see bytes already
    /// pulled into a user-space buffer.
    pub fn type_stream<R: Read + AsFd>(&mut self, mut reader: R) -> Result<(), EiTypeError> {
        // poll() needs the descriptor while `reader` is borrowed for reading.
        let input = reader
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| EiTypeError::Input(format!("failed to watch input: {}", e)))?;
        info!("Typing input as it arrives, until end of file");
        let mut sink = SessionSink {
            typer: self,
            input: input.as_fd(),
            typed: 0,
        };
        let result = type_chunks(&mut reader, &mut sink);
        info!("Typed {} characters from the input", sink.typed);
        result
    }
}

/// Where [`type_chunks`] sends decoded text. Lets the read loop be tested
/// without an EI connection.
trait StreamSink {
    /// Block until the input may have more to read.
    fn wait_for_input(&mut self) -> Result<(), EiTypeError>;
    /// Type one chunk of decoded text.
    fn type_text(&mut self, text: &str) -> Result<(), EiTypeError>;
    /// Check, once the input has ended, that nothing went wrong meanwhile.
    fn finish(&mut self) -> Result<(), EiTypeError>;
}

/// Types streamed text on a connected [`EiType`], keeping up with server
/// events while waiting for input, between key events and during delays.
struct SessionSink<'a> {
    typer: &'a mut EiType,
    input: BorrowedFd<'a>,
    typed: u64,
}

impl StreamSink for SessionSink<'_> {
    fn wait_for_input(&mut self) -> Result<(), EiTypeError> {
        self.typer.wait_for_input(self.input)
    }

    fn type_text(&mut self, text: &str) -> Result<(), EiTypeError> {
        self.typer.forget_desktop_answer();
        let mut keys = Serviced::new(&mut *self.typer, None);
        for ch in text.chars() {
            tap_with(&mut keys, Tap::Char(ch))?;
            self.typed += 1;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), EiTypeError> {
        // A removal or disconnect that arrived with the end of the input.
        self.typer.check_keyboard()
    }
}

/// Read `reader` until end of file, typing each chunk through `sink` as soon as
/// it has been read and decoded.
fn type_chunks<R: Read, S: StreamSink>(reader: &mut R, sink: &mut S) -> Result<(), EiTypeError> {
    let mut decoder = Utf8Decoder::default();
    let mut buf = vec![0; READ_SIZE];
    let mut text = String::new();
    loop {
        sink.wait_for_input()?;
        let len = match reader.read(&mut buf) {
            Ok(0) => {
                decoder.finish()?;
                return sink.finish();
            }
            Ok(len) => len,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(e) => return Err(EiTypeError::Input(format!("failed to read input: {}", e))),
        };
        debug!("Read {} bytes of input", len);
        text.clear();
        let decoded = decoder.decode(&buf[..len], &mut text);
        // Type what decoded cleanly, even if the chunk then turned out invalid.
        if !text.is_empty() {
            sink.type_text(&text)?;
        }
        decoded?;
    }
}

/// Reassembles UTF-8 text from chunks of bytes that may split a character.
#[derive(Debug, Default)]
struct Utf8Decoder {
    /// Bytes not decoded yet: the start of a character cut off by the last chunk.
    pending: Vec<u8>,
    /// Offset of `pending` in the stream, for error messages.
    offset: u64,
}

impl Utf8Decoder {
    /// Decode `chunk`, appending complete characters to `out`. The bytes of a
    /// character cut off at the end are kept for the next call.
    ///
    /// On invalid UTF-8, everything before the invalid bytes is still appended.
    fn decode(&mut self, chunk: &[u8], out: &mut String) -> Result<(), EiTypeError> {
        self.pending.extend_from_slice(chunk);
        let (valid_len, invalid) = match std::str::from_utf8(&self.pending) {
            Ok(text) => {
                out.push_str(text);
                (text.len(), false)
            }
            Err(e) => {
                let valid = &self.pending[..e.valid_up_to()];
                out.push_str(
                    std::str::from_utf8(valid).expect("bytes before valid_up_to() are UTF-8"),
                );
                // `error_len()` is `None` when the bytes just stop mid-character.
                (valid.len(), e.error_len().is_some())
            }
        };
        if invalid {
            return Err(EiTypeError::Input(format!(
                "invalid UTF-8 at byte offset {} (0x{:02x})",
                self.offset + valid_len as u64,
                self.pending[valid_len]
            )));
        }
        self.pending.drain(..valid_len);
        self.offset += valid_len as u64;
        Ok(())
    }

    /// Check that the input didn't end partway through a character.
    fn finish(&self) -> Result<(), EiTypeError> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(EiTypeError::Input(format!(
                "input ended partway through a UTF-8 character (byte offset {})",
                self.offset
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Hands out scripted results, one per `read` call, then end of file.
    struct ScriptedReader(VecDeque<io::Result<Vec<u8>>>);

    impl ScriptedReader {
        fn chunks(chunks: &[&[u8]]) -> Self {
            Self(chunks.iter().map(|chunk| Ok(chunk.to_vec())).collect())
        }
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Some(Err(e)) => Err(e),
            }
        }
    }

    /// Records each chunk it is asked to type.
    #[derive(Default)]
    struct RecordingSink {
        typed: Vec<String>,
        waits: usize,
        finished: bool,
        fail_typing: bool,
        fail_finish: bool,
    }

    impl StreamSink for RecordingSink {
        fn wait_for_input(&mut self) -> Result<(), EiTypeError> {
            self.waits += 1;
            Ok(())
        }

        fn type_text(&mut self, text: &str) -> Result<(), EiTypeError> {
            if self.fail_typing {
                return Err(EiTypeError::Typing("connection lost".to_string()));
            }
            self.typed.push(text.to_string());
            Ok(())
        }

        fn finish(&mut self) -> Result<(), EiTypeError> {
            self.finished = true;
            if self.fail_finish {
                return Err(EiTypeError::Connection("keyboard removed".to_string()));
            }
            Ok(())
        }
    }

    fn run(reader: &mut ScriptedReader) -> (RecordingSink, Result<(), EiTypeError>) {
        let mut sink = RecordingSink::default();
        let result = type_chunks(reader, &mut sink);
        (sink, result)
    }

    fn input_error(result: Result<(), EiTypeError>) -> String {
        match result {
            Err(EiTypeError::Input(message)) => message,
            other => panic!("expected an input error, got {:?}", other),
        }
    }

    #[test]
    fn types_each_chunk_as_it_arrives() {
        let mut reader = ScriptedReader::chunks(&[b"hello\n", b"wor", b"ld\n"]);
        let (sink, result) = run(&mut reader);
        result.unwrap();
        assert_eq!(sink.typed, ["hello\n", "wor", "ld\n"]);
        // A wait before every read, including the one that hit end of file.
        assert_eq!(sink.waits, 4);
        assert!(sink.finished);
    }

    #[test]
    fn a_problem_found_at_end_of_input_is_an_error() {
        let mut reader = ScriptedReader::chunks(&[b"hi"]);
        let mut sink = RecordingSink {
            fail_finish: true,
            ..Default::default()
        };
        let result = type_chunks(&mut reader, &mut sink);
        assert!(
            matches!(result, Err(EiTypeError::Connection(_))),
            "{:?}",
            result
        );
        assert_eq!(sink.typed, ["hi"]);
    }

    #[test]
    fn empty_input_types_nothing() {
        let (sink, result) = run(&mut ScriptedReader::chunks(&[]));
        result.unwrap();
        assert!(sink.typed.is_empty());
    }

    #[test]
    fn reassembles_characters_split_across_reads() {
        let mut reader = ScriptedReader::chunks(&[b"caf\xc3", b"\xa9 \xf0\x9f", b"\x98", b"\x80!"]);
        let (sink, result) = run(&mut reader);
        result.unwrap();
        // The read holding only the third byte of the emoji has nothing to type.
        assert_eq!(sink.typed, ["caf", "é ", "😀!"]);
    }

    #[test]
    fn retries_interrupted_and_would_block_reads() {
        let mut reader = ScriptedReader(VecDeque::from([
            Err(io::ErrorKind::Interrupted.into()),
            Ok(b"a".to_vec()),
            Err(io::ErrorKind::WouldBlock.into()),
            Ok(b"b".to_vec()),
        ]));
        let (sink, result) = run(&mut reader);
        result.unwrap();
        assert_eq!(sink.typed, ["a", "b"]);
    }

    #[test]
    fn invalid_utf8_types_what_came_before_it_then_fails() {
        let mut reader = ScriptedReader::chunks(&[b"ab", b"ok\xffmore", b"never read"]);
        let (sink, result) = run(&mut reader);
        let message = input_error(result);
        assert!(message.contains("byte offset 4"), "{}", message);
        assert!(message.contains("0xff"), "{}", message);
        assert_eq!(sink.typed, ["ab", "ok"]);
        assert_eq!(reader.0.len(), 1, "reading stops at invalid UTF-8");
    }

    #[test]
    fn invalid_continuation_of_a_split_character_fails() {
        // 0xE2 starts a three-byte character, but '(' can't continue it.
        let mut reader = ScriptedReader::chunks(&[b"a\xe2", b"(b"]);
        let (sink, result) = run(&mut reader);
        let message = input_error(result);
        assert!(message.contains("byte offset 1"), "{}", message);
        assert!(message.contains("0xe2"), "{}", message);
        assert_eq!(sink.typed, ["a"]);
    }

    #[test]
    fn input_ending_partway_through_a_character_fails() {
        let mut reader = ScriptedReader::chunks(&[b"abc\xe2\x82"]);
        let (sink, result) = run(&mut reader);
        let message = input_error(result);
        assert!(message.contains("ended partway"), "{}", message);
        assert!(message.contains("byte offset 3"), "{}", message);
        assert_eq!(sink.typed, ["abc"]);
        assert!(!sink.finished);
    }

    #[test]
    fn read_errors_stop_typing() {
        let mut reader = ScriptedReader(VecDeque::from([
            Ok(b"a".to_vec()),
            Err(io::Error::other("device gone")),
            Ok(b"b".to_vec()),
        ]));
        let (sink, result) = run(&mut reader);
        let message = input_error(result);
        assert!(message.contains("device gone"), "{}", message);
        assert_eq!(sink.typed, ["a"]);
    }

    #[test]
    fn typing_errors_stop_reading() {
        let mut reader = ScriptedReader::chunks(&[b"a", b"b"]);
        let mut sink = RecordingSink {
            fail_typing: true,
            ..Default::default()
        };
        let result = type_chunks(&mut reader, &mut sink);
        assert!(
            matches!(result, Err(EiTypeError::Typing(_))),
            "{:?}",
            result
        );
        assert_eq!(
            reader.0.len(),
            1,
            "nothing more is read after a typing error"
        );
    }

    #[test]
    fn decoder_reassembles_text_cut_anywhere() {
        let text = "aé€😀\n日本語 ok";
        let bytes = text.as_bytes();
        for cut in 0..=bytes.len() {
            let mut decoder = Utf8Decoder::default();
            let mut out = String::new();
            decoder.decode(&bytes[..cut], &mut out).unwrap();
            decoder.decode(&bytes[cut..], &mut out).unwrap();
            decoder.finish().unwrap();
            assert_eq!(out, text, "cut at byte {}", cut);
        }

        let mut decoder = Utf8Decoder::default();
        let mut out = String::new();
        for byte in bytes {
            decoder
                .decode(std::slice::from_ref(byte), &mut out)
                .unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(out, text, "one byte at a time");
    }

    #[test]
    fn decoder_rejects_overlong_surrogate_and_out_of_range_encodings() {
        for bad in [&b"\xc0\x80"[..], b"\xed\xa0\x80", b"\xf4\x90\x80\x80"] {
            let mut out = String::new();
            let result = Utf8Decoder::default().decode(bad, &mut out);
            assert!(
                matches!(result, Err(EiTypeError::Input(_))),
                "{:?} -> {:?}",
                bad,
                result
            );
            assert!(out.is_empty());
        }
    }
}
