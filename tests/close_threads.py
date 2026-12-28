"""Checks what other threads can do while one waits in close() or leaves a `with`.

Run by python_threads_run_while_close_waits in close.rs, against its fake EI
server: close_threads.py SOCKET close|with
"""

import faulthandler
import sys
import threading
import time
from pathlib import Path

from eitype import EiType, EiTypeConfig

socket, how = sys.argv[1:]
# The server creates the first file when close() asks whether it has processed
# every key, and answers once the second one exists.
asked = Path(socket).with_name("asked")
answer = Path(socket).with_name("answer")

# If threads block each other for good, show where instead of hanging.
faulthandler.dump_traceback_later(30, exit=True)

typer = EiType.connect_socket(socket, EiTypeConfig(layout_index=0))
typer.type_text("the quick brown fox")

closed = threading.Event()
answered = threading.Event()


def close():
    if how == "with":
        with typer:
            pass
    else:
        typer.close()
    closed.set()


def let_server_answer():
    answered.set()
    answer.touch()


closing = threading.Thread(target=close)
closing.start()
while not asked.exists():
    time.sleep(0.01)

# If close() stopped this thread, it only gets here once close() has given up.
assert not closed.is_set(), "this thread didn't run while the other one waited"
for use in (
    lambda: typer.type_text("lost"),
    lambda: typer.press_key("Return"),
    lambda: typer.press_modifier("shift"),
    lambda: typer.hold_modifier("shift"),
    lambda: typer.release_modifiers(),
):
    try:
        use()
    except RuntimeError as e:
        assert "another thread is closing this connection" in str(e), e
    else:
        raise AssertionError("no error although the connection was closing")

# Closing it here too is fine, and returns only when the connection is closed.
threading.Timer(0.1, let_server_answer).start()
typer.close()
assert answered.is_set(), "close() returned before the connection was closed"
closing.join()
typer.close()
