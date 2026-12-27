# Issue #28: does all of a long text arrive when eitype exits right after typing?
import time, shlex
def sh(c): return machine.execute(c)[1]
def user(c): return sh("asuser bash -c " + shlex.quote(c))
def got(): return sh("cat /tmp/sink.txt")
def fresh():
    sh("pkill -f sink.py; sleep 1; rm -f /tmp/sink.txt"); machine.execute("asuser sink >/tmp/sink.log 2>&1 &")
    machine.wait_until_succeeds("test -e /tmp/sink.txt", timeout=30); time.sleep(3)
def settle():
    # Wait until the received text has stopped growing (the window can lag behind).
    last = None; same = 0; start = time.time()
    while same < 5 and time.time() - start < 90:
        g = got(); same = same + 1 if g == last else 0; last = g; time.sleep(1)
    return last

start_all()
machine.wait_for_file("/run/user/1000/wayland-0", timeout=240)
machine.wait_until_succeeds("asuser gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.gnome.Shell.Eval Main.layoutManager._startingUp | grep -q false", timeout=120)
time.sleep(5); machine.send_key("esc"); time.sleep(2)
fresh()
# Permission dialog: turn on "Allow Remote Interaction", then press Share.
machine.execute("asuser eitype x >/tmp/e0.log 2>&1 &"); time.sleep(6)
for k in ["tab", "spc", "shift-tab", "shift-tab", "ret"]: machine.send_key(k); time.sleep(0.7)
time.sleep(4); print("RESULT grant:", repr(got()))
for n in (450, 900, 4500):
    text = "The quick brown fox jumps over the lazy dog. " * (n // 45)
    for i in range(3):
        fresh(); out = user(f"eitype {shlex.quote(text + '.')} 2>&1; echo rc=$?").strip()
        at_exit = len(got()); g = settle()
        print(f"RESULT sent={n + 1} at_exit={at_exit} final={len(g)} {'PASS' if g == text + '.' else 'FAIL'} {out}")
