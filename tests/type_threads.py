"""Checks what other threads can do while one connects or types.

Run by python_threads_run_while_one_types in close.rs, against its fake EI server:
type_threads.py SOCKET
"""

import faulthandler
import socket
import sys
import threading
import time
from pathlib import Path

from eitype import EiType, EiTypeConfig

path = sys.argv[1]
# The server writes every key here: its code when pressed, and 128 more when released.
keys = Path(path).with_name("keys")
A, D, E, F, G, H, J, SHIFT = 30, 32, 18, 33, 34, 35, 36, 42


def taps(key, times=1):
    return bytes([key, key + 128]) * times


# If threads block each other for good, show where instead of hanging.
faulthandler.dump_traceback_later(30, exit=True)
# Python may take the GIL from a thread after 5 ms. Without that, the order below
# doesn't depend on how fast the computer is.
sys.setswitchinterval(60)

# Another thread runs while this one connects. It's the server here and hangs up, so if
# it can't run, this one waits forever.
with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(path + "-hangs-up")
    listener.listen()
    threading.Thread(target=lambda: listener.accept()[0].close()).start()
    try:
        EiType.connect_socket(path + "-hangs-up", EiTypeConfig(layout_index=0))
    except RuntimeError:
        pass
    else:
        raise AssertionError("connected to a server that hung up")

# Each letter takes at least 10 ms.
typer = EiType.connect_socket(path, EiTypeConfig(layout_index=0, delay_ms=5))


class Typing(threading.Thread):
    """Types some texts and keeps the error, if there is one."""

    def __init__(self, *texts, before=lambda: None):
        super().__init__()
        self.texts, self.before, self.error, self.done = texts, before, None, False
        self.start()

    def run(self):
        self.before()
        try:
            for text in self.texts:
                typer.type_text(text)
        except RuntimeError as e:
            self.error = e
        self.done = True


# This thread runs while another one types.
typing = Typing("a" * 40)
times = 0
while not typing.done:
    time.sleep(0.001)
    times += 1
assert times >= 10, f"this thread ran only {times} times while the other one typed"
assert typing.error is None, typing.error

# Texts typed at the same time come one after the other.
barrier = threading.Barrier(3)
together = [Typing(letter * 20, before=barrier.wait) for letter in "def"]
for typing in together:
    typing.join()
    assert typing.error is None, typing.error

# No waiting text gets in while this thread holds a modifier, even if other threads run
# meanwhile, or between two calls if they don't.
gil = getattr(sys, "_is_gil_enabled", lambda: True)()
if gil:
    # They get back in line after each text, so some always wait.
    waiting = [Typing(*["a" * 3] * 5) for _ in range(3)]
    for _ in range(3):
        typer.hold_modifier("shift")
        time.sleep(0.02)
        typer.press_key("j")
        typer.type_text("jj")
        typer.release_modifiers()
        typer.type_text("jj")
        typer.press_key("j")
    for typing in waiting:
        typing.join()
        assert typing.error is None, typing.error

# close() waits until a text is complete. A text that comes too late for that raises
# an error, and must not get lost without one.
typing = Typing("g" * 40)
while G not in keys.read_bytes():
    time.sleep(0.001)
late = Typing("h" * 5, before=lambda: time.sleep(0.05))
typer.close()
typing.join()
late.join()
assert typing.error is None, typing.error

# close() returned, so the server has seen every key.
seen = keys.read_bytes()
expected = [(A, 40), (D, 20), (E, 20), (F, 20), (G, 40)]
if late.error is None:
    expected.append((H, 5))
else:
    assert "another thread is closing this connection" in str(late.error), late.error
    assert H not in seen, "the text was typed in spite of the error"
for key, times in expected:
    assert taps(key, times) in seen, f"key {key} wasn't typed {times} times in a row"
if gil:
    shifted = bytes([SHIFT]) + taps(J, 3) + bytes([SHIFT + 128])
    assert seen.count(shifted) == 3, "another text got in while Shift was held"
    assert seen.count(taps(J, 3)) == 6, "another text got in between two calls"
    assert seen.count(taps(A)) == 40 + 3 * 5 * 3, "not every waiting text was typed"
