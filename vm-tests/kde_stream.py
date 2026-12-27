import time, shlex
def sh(c): return machine.execute(c)[1]
def user(c): return sh("asuser bash -c " + shlex.quote(c))
def got(): return sh("cat /tmp/sink.txt")
def step(n): print(f"\n######## {n}")
def fresh():
    sh("pkill -f sink.py; sleep 1; rm -f /tmp/sink.txt"); machine.execute("asuser sink >/tmp/sink.log 2>&1 &")
    machine.wait_until_succeeds("test -e /tmp/sink.txt", timeout=30); time.sleep(4)
def items(tag):
    # StatusNotifierItem register/unregister signals = tray icon appearing/disappearing
    a = sh(f"grep -c 'member=StatusNotifierItemRegistered' /tmp/{tag}.mon").strip(); b = sh(f"grep -c 'member=StatusNotifierItemUnregistered' /tmp/{tag}.mon").strip()
    return f"appeared={a} disappeared={b}"
def mon(tag): machine.execute(f"asuser dbus-monitor --session \"interface='org.kde.StatusNotifierWatcher'\" >/tmp/{tag}.mon 2>&1 &"); time.sleep(2)
def unmon(): time.sleep(3); sh("pkill dbus-monitor")
def stream(log):
    sh("mkdir -p /run/t; rm -f /run/t/f; mkfifo -m 666 /run/t/f")
    machine.execute(f"asuser bash -c 'eitype -vv - < /run/t/f; echo EXIT $?' >/tmp/{log}.log 2>&1 &")
    machine.execute("sleep 100000 > /run/t/f &"); time.sleep(5)
def send(t): sh("printf %s " + shlex.quote(t) + " > /run/t/f")
def endstream(): sh("pkill -f 'sleep 100000'"); time.sleep(3)
def check(name, want):
    g = got(); print(f"RESULT {name}: {'PASS' if g == want else 'FAIL'} want={want!r} got={g!r}")

start_all()
machine.wait_until_succeeds("pgrep plasmashell", timeout=240); time.sleep(25)
fresh()
step("grant permission")
machine.execute("asuser eitype 'x' >/tmp/e0.log 2>&1 &"); time.sleep(8); machine.send_key("ret"); time.sleep(4); check("grant", "x")

step("separate runs"); fresh(); mon("sep")
for w in ["one ", "two ", "three "]: print(user(f"eitype '{w}'")); time.sleep(3)
check("separate runs", "one two three "); unmon(); print("INDICATOR separate runs:", items("sep")); print(sh("grep -A1 StatusNotifierItem /tmp/sep.mon"))

step("one stream, idle gaps"); fresh(); mon("str"); stream("s1")
for w in ["one ", "two ", "three "]: send(w); time.sleep(3)
check("arrives before EOF", "one two three "); machine.screenshot("indicator")
time.sleep(60); send("after a minute"); time.sleep(3)
check("after 60s idle", "one two three after a minute"); endstream(); unmon()
print("INDICATOR one stream:", items("str")); print(sh("tail -8 /tmp/s1.log")); print(sh("head -40 /tmp/str.mon"))

step("special characters, us layout"); fresh(); stream("s2")
send("a@b.c Z!? {}[]"); time.sleep(3); check("us symbols", "a@b.c Z!? {}[]"); 
step("switch to German mid-stream")
print("layouts:", user("gdbus call --session --dest org.kde.keyboard --object-path /Layouts --method org.kde.KeyboardLayouts.getLayoutsList"))
print(user("gdbus call --session --dest org.kde.keyboard --object-path /Layouts --method org.kde.KeyboardLayouts.setLayout 1")); time.sleep(2)
send("\nzy @ äöü ß €"); time.sleep(4); check("after switch to de", "a@b.c Z!? {}[]\nzy @ äöü ß €")
print(user("gdbus call --session --dest org.kde.keyboard --object-path /Layouts --method org.kde.KeyboardLayouts.setLayout 0")); time.sleep(2)
send(" zy"); time.sleep(3); check("back to us", "a@b.c Z!? {}[]\nzy @ äöü ß € zy")
endstream(); print(sh("grep -v 'Resolved' /tmp/s2.log | tail -30"))

step("bulk 2000 chars"); fresh(); stream("s3")
big = "The quick brown fox jumps over the lazy dog. " * 45
send(big); time.sleep(12); g = got(); print("RESULT bulk:", "PASS" if g == big else f"FAIL len {len(g)} of {len(big)}"); endstream(); print(sh("tail -3 /tmp/s3.log"))

step("lock screen while streaming"); fresh(); stream("s4"); send("before "); time.sleep(2)
print(sh("loginctl lock-session 1; sleep 6; pgrep -a kscreenlocker")); machine.screenshot("locked")
send("LOCKED"); time.sleep(4); machine.screenshot("locked-after-send"); print("while locked:", repr(got()))
print(sh("loginctl unlock-session 1; sleep 5; pgrep -a kscreenlocker")); machine.screenshot("unlocked"); print("after unlock:", repr(got()))
send("after"); time.sleep(3); print("after more:", repr(got())); endstream(); print(sh("grep -v Resolved /tmp/s4.log | tail -25"))
