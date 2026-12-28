//! The key events of one tap (a character, or a named key), and the order
//! they are sent in.

use crate::{EiType, EiTypeError};
use log::debug;

/// How to type a character: hold `modifiers`, tap `keycode`, release `modifiers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Keystroke {
    /// evdev keycodes of the modifiers to hold, pressed in order and released
    /// in reverse.
    pub(crate) modifiers: Vec<u32>,
    /// evdev keycode of the key to tap.
    pub(crate) keycode: u32,
}

/// What one tap types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tap {
    /// A character, with whichever key and modifiers type it on the active
    /// layout.
    Char(char),
    /// A key by evdev keycode, without modifiers.
    Key(u32),
}

/// Sends the key events of one tap for [`tap_with`].
pub(crate) trait KeySender {
    /// Get ready to send key events, waiting while the keyboard is paused.
    fn prepare(&mut self) -> Result<(), EiTypeError>;
    /// Work out how to type `ch` on the active layout.
    fn resolve(&mut self, ch: char) -> Result<Keystroke, EiTypeError>;
    /// Send a key event, unless the keyboard has been paused since `prepare`.
    /// Returns whether it was sent.
    fn send(&mut self, keycode: u32, pressed: bool) -> Result<bool, EiTypeError>;
    /// Wait for the delay between key events.
    fn delay(&mut self) -> Result<(), EiTypeError>;
}

/// Type `tap`: press its modifiers and its key, then release them, waiting
/// for the delay after the key's press and after its release.
///
/// Pausing the keyboard makes the server release every key. If that happens
/// before the key goes down, nothing was typed, so the tap starts over once
/// the keyboard resumes. Once the key is down the tap has done its work, so
/// the releases still to come are dropped instead.
pub(crate) fn tap_with(keys: &mut impl KeySender, tap: Tap) -> Result<(), EiTypeError> {
    let stroke = loop {
        keys.prepare()?;
        let stroke = match tap {
            Tap::Char(ch) => keys.resolve(ch)?,
            Tap::Key(keycode) => Keystroke {
                modifiers: Vec::new(),
                keycode,
            },
        };
        if press(keys, &stroke)? {
            break stroke;
        }
        debug!(
            "Keyboard paused before {:?} went down; starting it over",
            tap
        );
    };
    keys.delay()?;
    if !keys.send(stroke.keycode, false)? {
        return Ok(());
    }
    keys.delay()?;
    for &modifier in stroke.modifiers.iter().rev() {
        if !keys.send(modifier, false)? {
            break;
        }
    }
    Ok(())
}

/// Press the modifiers, then the key. Returns false if the keyboard was paused
/// before the key went down.
fn press(keys: &mut impl KeySender, stroke: &Keystroke) -> Result<bool, EiTypeError> {
    for &modifier in &stroke.modifiers {
        if !keys.send(modifier, true)? {
            return Ok(false);
        }
    }
    keys.send(stroke.keycode, true)
}

/// Sends key events straight away and sleeps through delays, without looking
/// at events from the server: how [`EiType::type_text`] and the other `&self`
/// methods type.
pub(crate) struct Direct<'a>(pub(crate) &'a EiType);

impl KeySender for Direct<'_> {
    fn prepare(&mut self) -> Result<(), EiTypeError> {
        Ok(())
    }

    fn resolve(&mut self, ch: char) -> Result<Keystroke, EiTypeError> {
        self.0.resolve_char(ch)
    }

    fn send(&mut self, keycode: u32, pressed: bool) -> Result<bool, EiTypeError> {
        if pressed {
            self.0.press_key_internal(keycode)?;
        } else {
            self.0.release_key_internal(keycode)?;
        }
        Ok(true)
    }

    fn delay(&mut self) -> Result<(), EiTypeError> {
        if !self.0.delay.is_zero() {
            std::thread::sleep(self.0.delay);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: u32 = 42;
    const KEY_H: u32 = 35;

    /// Records what it is asked to do. Acts as if the keyboard were paused at
    /// the `pause_at`-th call to `send` (counting from 0) until the next
    /// `prepare`, and fails the `fail_at`-th call.
    struct FakeKeys {
        stroke: Keystroke,
        pause_at: Option<usize>,
        fail_at: Option<usize>,
        sends: usize,
        paused: bool,
        log: Vec<String>,
    }

    impl FakeKeys {
        fn new(modifiers: &[u32], keycode: u32, pause_at: Option<usize>) -> Self {
            Self {
                stroke: Keystroke {
                    modifiers: modifiers.to_vec(),
                    keycode,
                },
                pause_at,
                fail_at: None,
                sends: 0,
                paused: false,
                log: Vec::new(),
            }
        }
    }

    impl KeySender for FakeKeys {
        fn prepare(&mut self) -> Result<(), EiTypeError> {
            self.log.push("prepare".to_string());
            self.paused = false;
            Ok(())
        }

        fn resolve(&mut self, _ch: char) -> Result<Keystroke, EiTypeError> {
            Ok(self.stroke.clone())
        }

        fn send(&mut self, keycode: u32, pressed: bool) -> Result<bool, EiTypeError> {
            let index = self.sends;
            self.sends += 1;
            if self.fail_at == Some(index) {
                return Err(EiTypeError::Typing("connection lost".to_string()));
            }
            if self.pause_at == Some(index) {
                self.paused = true;
            }
            if self.paused {
                return Ok(false);
            }
            self.log
                .push(format!("{}{}", if pressed { "+" } else { "-" }, keycode));
            Ok(true)
        }

        fn delay(&mut self) -> Result<(), EiTypeError> {
            self.log.push("delay".to_string());
            Ok(())
        }
    }

    fn typed(modifiers: &[u32], keycode: u32, pause_at: Option<usize>) -> Vec<String> {
        let mut keys = FakeKeys::new(modifiers, keycode, pause_at);
        tap_with(&mut keys, Tap::Char('H')).unwrap();
        keys.log
    }

    #[test]
    fn taps_the_key_inside_its_modifiers() {
        assert_eq!(
            typed(&[SHIFT], KEY_H, None),
            ["prepare", "+42", "+35", "delay", "-35", "delay", "-42"]
        );
        assert_eq!(
            typed(&[], KEY_H, None),
            ["prepare", "+35", "delay", "-35", "delay"]
        );
    }

    #[test]
    fn starts_over_if_paused_before_the_key_goes_down() {
        // Paused instead of pressing the modifier.
        assert_eq!(
            typed(&[SHIFT], KEY_H, Some(0)),
            ["prepare", "prepare", "+42", "+35", "delay", "-35", "delay", "-42"]
        );
        // Paused after pressing the modifier, which the pause released.
        assert_eq!(
            typed(&[SHIFT], KEY_H, Some(1)),
            ["prepare", "+42", "prepare", "+42", "+35", "delay", "-35", "delay", "-42"]
        );
    }

    #[test]
    fn taps_a_named_key_without_modifiers() {
        // The keystroke `resolve` would give is ignored for a named key.
        let mut keys = FakeKeys::new(&[SHIFT], KEY_H, None);
        tap_with(&mut keys, Tap::Key(28)).unwrap();
        assert_eq!(keys.log, ["prepare", "+28", "delay", "-28", "delay"]);

        let mut keys = FakeKeys::new(&[], KEY_H, Some(0));
        tap_with(&mut keys, Tap::Key(28)).unwrap();
        assert_eq!(
            keys.log,
            ["prepare", "prepare", "+28", "delay", "-28", "delay"]
        );
    }

    #[test]
    fn drops_the_releases_if_paused_after_the_key_goes_down() {
        // Paused instead of releasing the key.
        assert_eq!(
            typed(&[SHIFT], KEY_H, Some(2)),
            ["prepare", "+42", "+35", "delay"]
        );
        // Paused instead of releasing the modifier.
        assert_eq!(
            typed(&[SHIFT], KEY_H, Some(3)),
            ["prepare", "+42", "+35", "delay", "-35", "delay"]
        );
    }

    #[test]
    fn a_failed_send_stops_typing() {
        let mut keys = FakeKeys::new(&[SHIFT], KEY_H, None);
        keys.fail_at = Some(1);
        let result = tap_with(&mut keys, Tap::Char('H'));
        assert!(
            matches!(result, Err(EiTypeError::Typing(_))),
            "{:?}",
            result
        );
        assert_eq!(keys.log, ["prepare", "+42"]);
    }

    #[test]
    fn a_character_that_cannot_be_typed_sends_nothing() {
        struct Failing;
        impl KeySender for Failing {
            fn prepare(&mut self) -> Result<(), EiTypeError> {
                Ok(())
            }
            fn resolve(&mut self, ch: char) -> Result<Keystroke, EiTypeError> {
                Err(EiTypeError::CharNotFound(ch))
            }
            fn send(&mut self, _: u32, _: bool) -> Result<bool, EiTypeError> {
                panic!("nothing may be sent for a character that cannot be typed");
            }
            fn delay(&mut self) -> Result<(), EiTypeError> {
                panic!("nothing may be sent for a character that cannot be typed");
            }
        }
        assert!(matches!(
            tap_with(&mut Failing, Tap::Char('☃')),
            Err(EiTypeError::CharNotFound('☃'))
        ));
    }
}
