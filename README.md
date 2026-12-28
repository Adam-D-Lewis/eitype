# eitype

A library and CLI tool for typing text using the Emulated Input (EI) protocol on Wayland.

## Features

- Type text using the EI (Emulated Input) protocol
- Support for special keys (enter, tab, escape, arrows, function keys, etc.)
- Support for modifier keys (shift, ctrl, alt, super)
- XDG RemoteDesktop portal support with session persistence
- Direct socket connection support
- Configurable delay between key events
- Streaming text from stdin over a single session (`eitype -`)
- Follows the compositor's keyboard layout (including multi-layout setups); CLI flags and environment variables set a fallback for EI servers that provide no keymap
- **Python bindings** for use in Python applications
- **Rust library** for integration into other Rust projects

## Installation

### Using pixi (recommended)

Pixi handles all dependencies (including libxkbcommon) automatically:

```bash
# Build and install Python bindings
pixi run build

# Install CLI
pixi run install-cli

# Run tests
pixi run test
```

### Manual Installation

#### System Dependencies

If not using pixi, install the required system libraries first:

| Distribution | Command |
|--------------|---------|
| Debian/Ubuntu | `sudo apt install libxkbcommon-dev` |
| Fedora/RHEL | `sudo dnf install libxkbcommon-devel` |
| Arch Linux | `sudo pacman -S libxkbcommon` |
| openSUSE | `sudo zypper install libxkbcommon-devel` |

#### CLI

```bash
cargo install --path .
```

#### Python

```bash
pip install maturin
maturin develop --features python
```

## Usage

```bash
# Type text (uses XDG RemoteDesktop portal by default)
eitype "Hello, World!"

# Type with delay between keys (10ms)
eitype -d 10 "Slow typing..."

# Press special keys
eitype -k return
eitype -k tab
eitype -k escape

# Hold modifier while typing
eitype -M ctrl c  # Ctrl+C

# Press and release a modifier
eitype -P shift

# Multiple texts
eitype "First line" -k return "Second line"

# Type stdin as it arrives (newlines are typed as Enter)
printf 'hello\nworld\n' | eitype -

# Verbose output
eitype -v "Debug mode"
eitype -vv "More debug"
```

## Streaming from stdin

A lone `-` as a TEXT argument types stdin instead, as wtype does, until end of
file, all over one EI session:

```bash
printf 'hello\nworld\n' | eitype -
```

- Text is typed as it arrives: eitype doesn't wait for a newline or for end of
  file, so a long-running program can keep sending text through one session.
  Newlines are typed as Enter.
- `-` is typed at its place among the TEXT arguments, so
  `eitype "Dear team," - "Thanks"` types the first text, then stdin, then the
  last text. `-k` and `-P` still run after all TEXT arguments, and `-M`
  modifiers stay held while stdin is typed.
- A lone `-` no longer types a hyphen. To type one, send it through stdin:
  `printf -- - | eitype -`.
- Input must be UTF-8. On invalid UTF-8, eitype types everything before it and
  then exits with an error.
- The EI session stays open until eitype exits, and so does KDE's "Remote
  control active" indicator. It no longer flickers on and off between
  snippets, but it stays on for as long as eitype runs.
- Throughout, including while waiting for input and during `-d` delays,
  eitype keeps answering the compositor and follows keyboard layout switches
  (unless `--layout-index` is given). If the compositor pauses the keyboard,
  eitype sends nothing until it resumes, then carries on. This goes for TEXT,
  `-k` and `-P` after `-` too. If input ends while the keyboard is paused and
  nothing is left to type, eitype exits without waiting for it to resume.
- If you add or remove a layout in GNOME's settings while eitype waits for
  input, it goes on with the new layouts. If that happens while it is typing or
  holding a `-M` modifier, it exits with an error, as GNOME can lose keys then.
- If the compositor removes the keyboard or ends the session, eitype exits
  with an error (status 1) within a second, even while waiting for input,
  instead of reconnecting, which could bring the permission dialog back.
  Input that hadn't been typed yet is not typed.
- **Locking the screen doesn't necessarily stop the typing.** On KDE Plasma 6.6,
  text sent while the screen is locked goes into the lock screen's password
  field, and a newline there presses Enter, which can submit it as a failed
  login. Stop sending text before the screen locks.

### Keeping a session open with a FIFO

To type text from several commands over one session, have eitype read a named
pipe. A FIFO reports end of file as soon as its last writer closes it, so keep
a writer open. Opening the FIFO read-write does that, and eitype then runs
until it's killed:

```bash
mkfifo /tmp/eitype.fifo
eitype - <> /tmp/eitype.fifo &

echo "first snippet" > /tmp/eitype.fifo
printf 'second snippet' > /tmp/eitype.fifo
```

Or hold the FIFO open with a separate writer, and close it to let eitype finish
and exit cleanly:

```bash
mkfifo /tmp/eitype.fifo
sleep infinity > /tmp/eitype.fifo &   # holds the FIFO open
holder=$!
eitype - < /tmp/eitype.fifo &

echo "first snippet" > /tmp/eitype.fifo
echo "second snippet" > /tmp/eitype.fifo

kill "$holder"   # end of file: eitype types what's left, then exits
```

## Connection Methods

### XDG RemoteDesktop Portal (Default)

By default, eitype connects via the XDG RemoteDesktop portal. This works with desktop environments that support it (GNOME, KDE, etc.).

```bash
eitype "Hello"
```

#### Session Persistence

eitype automatically saves a session token to avoid the authorization dialog on subsequent runs. The token is stored at `~/.cache/eitype/restore_token`.

- **First run**: Shows the authorization dialog, saves token for future use
- **Subsequent runs**: Uses saved token, no dialog needed
- **Token expiration**: If the token becomes invalid, a new dialog will appear

To force a new authorization dialog (clear the saved token):

```bash
eitype --reset-token "Hello"
```

### Direct Socket

Use the `-s` flag to specify a socket path, or set the `LIBEI_SOCKET` environment variable to bypass the portal:

```bash
eitype -s /path/to/ei/socket "Hello"
# or
export LIBEI_SOCKET=eis-0
eitype "Hello"
```

## Special Keys

Supported special key names (case-insensitive):
- `escape`, `esc`
- `return`, `enter`
- `tab`
- `backspace`
- `delete`
- `insert`
- `home`, `end`
- `pageup`, `pagedown`
- `up`, `down`, `left`, `right`
- `f1` through `f12`
- `space`
- `capslock`, `numlock`, `scrolllock`
- `print`, `printscreen`
- `pause`, `menu`

## Modifier Keys

Supported modifier names (case-insensitive):
- `shift`, `lshift`, `rshift`
- `ctrl`, `control`, `lctrl`, `rctrl`
- `alt`, `lalt`, `ralt`, `altgr`
- `super`, `meta`, `win`, `lsuper`, `rsuper`

## Keyboard Layout

eitype types a character by looking it up in an XKB keymap and sending the keys that produce it. The compositor (the EI server) interprets those keys with its own keymap, and the EI protocol gives clients no way to replace it, so eitype has to use the same keymap as the compositor. It picks the keymap in this order:

1. **EI server keymap** - If the EI server provides a keymap, it is always used. Layout settings passed as CLI flags or set in `EiTypeConfig` are then ignored, and eitype logs a warning that names them. The `XKB_DEFAULT_*` environment variables have no effect in this case.
2. **Fallback settings** - Only if the server provides no keymap: a keymap built from `--layout`, `--variant`, `--model` and `--options` (or the same `EiTypeConfig` fields), combined with the `XKB_DEFAULT_*` environment variables as described [below](#environment-variables).
3. **System default** - Otherwise, libxkbcommon's default keymap, which honors the `XKB_DEFAULT_*` environment variables.

So these settings can't change the layout you type in: to type in another layout, switch layouts in your desktop settings. If the compositor's keymap has several layouts, `--layout-index` picks one (see below).

### Fallback Layout Options

If your EI server provides no keymap, use these options to tell eitype which layout the compositor uses:

```bash
# The compositor uses a German layout
eitype -l de "Hallo Welt"

# The compositor uses US Dvorak
eitype -l us --variant dvorak "Hello"

# Full XKB configuration
eitype -l us --variant dvorak --model pc104 --options "ctrl:nocaps" "Hello"
```

If they don't match the compositor's layout, some characters come out wrong.

### Multi-Layout Keymaps

The EI server's keymap can contain several layouts (e.g., Dvorak + QWERTY), and the compositor interprets keys with whichever one is active. eitype detects the active layout from the EI server. If the server doesn't report it, eitype asks GNOME, KDE, or Sway, and if that fails too, it uses the first layout (index 0).

If eitype picks the wrong layout, specify it with `--layout-index`:

```bash
# Use the second layout (index 1)
eitype --layout-index 1 "Hello"
```

Use `-vv` to see all available layouts in the keymap.

If you switch layouts while a connection is open, eitype follows, unless you set the layout index. This goes for [`eitype -`](#streaming-from-stdin), Python, and `type_stream` and `execute_action_serviced` in Rust. KDE doesn't report switches, so there eitype asks up to 10 times a second while it types, so a few letters can come out wrong if you switch in the middle of a text.

### Environment Variables

The fallback can also come from the standard XKB environment variables. eitype doesn't read them itself: libxkbcommon does, only when eitype has to build a keymap because the EI server provides none, and only for settings not passed as CLI options. When the server provides a keymap, they have no effect, and eitype doesn't warn about them.

- `XKB_DEFAULT_LAYOUT` - Keyboard layout (e.g., "us", "de", "fr")
- `XKB_DEFAULT_VARIANT` - Layout variant (e.g., "dvorak", "colemak", "nodeadkeys")
- `XKB_DEFAULT_MODEL` - Keyboard model (e.g., "pc104", "pc105")
- `XKB_DEFAULT_OPTIONS` - XKB options (e.g., "ctrl:nocaps")
- `XKB_DEFAULT_RULES` - XKB rules file

CLI options take precedence over the variables, but libxkbcommon treats layout and variant as a pair:

- `XKB_DEFAULT_VARIANT` only applies together with `XKB_DEFAULT_LAYOUT`, and not to a layout given with `--layout`. To use a variant with `--layout`, pass `--variant` too.
- `--variant` only takes effect together with `--layout`.

```bash
# Fall back to a German layout via the environment
export XKB_DEFAULT_LAYOUT=de
eitype "Hallo"

# A CLI option overrides the environment variable
XKB_DEFAULT_LAYOUT=de eitype -l fr "Bonjour"  # French fallback instead of German

# --layout doesn't inherit XKB_DEFAULT_VARIANT
XKB_DEFAULT_LAYOUT=us XKB_DEFAULT_VARIANT=dvorak eitype -l us "Hello"  # plain US fallback
eitype -l us --variant dvorak "Hello"                                  # US Dvorak fallback
```

In Python and Rust, the same applies to the `layout`, `variant`, `model` and `options` fields of `EiTypeConfig`, and `layout_index` is the equivalent of `--layout-index`.

## Python Usage

```python
from eitype import EiType, EiTypeConfig

# Simple connection via portal
typer = EiType.connect_portal()
typer.type_text("Hello from Python!")
typer.press_key("Return")

# With custom configuration
config = EiTypeConfig(delay_ms=10)
typer = EiType.connect_portal(config)
typer.type_text("Hallo Welt!")

# Modifier keys
typer.hold_modifier("ctrl")
typer.press_key("c")
typer.release_modifiers()
```

### Token Persistence (for long-running apps)

For applications that run continuously (like voice typing tools), you can save and reuse the portal authorization token:

```python
from eitype import EiType

# First run - will show authorization dialog
typer, token = EiType.connect_portal_with_token()
if token:
    save_to_config(token)  # Save for next time

# Subsequent runs - no dialog needed
saved_token = load_from_config()
typer, _ = EiType.connect_portal_with_token(saved_token)
typer.type_text("No dialog this time!")
```

### Keeping a connection open

A long-running program can keep one connection and type through it whenever it
needs to. Each text is typed for the layout that is active at that moment.

`type_text()`, `press_key()`, `hold_modifier()` and `press_modifier()` raise a
`RuntimeError` if the text can't be typed:

- The compositor has paused the keyboard, and doesn't resume it within 3 seconds.
  The connection still works once it does.
- The compositor has removed the keyboard or ended the session. Close the
  connection and connect again.
- You added or removed a layout in GNOME's settings during the call, or while a
  modifier was held. GNOME can lose keys then, so close the connection and connect
  again. Between two texts, such a change does no harm.

If the error comes in the middle of a text, the first part has been typed.

## Thread Safety

`EiType` is `Send` but not `Sync`. You can **move** an instance between threads —
for example, create it on one thread and call it from a thread pool — but you must
**not** call its methods from two threads concurrently.

- **From Python**, this is automatic: each call waits for its turn, so two texts
  never get mixed. Other threads keep running while one connects, for example while
  the user is asked for permission, and while one is in `type_text()`, except while a
  modifier is held. While one waits in `close()`, a second `close()` waits too, and any
  other call raises a `RuntimeError`.
  If several threads share an instance, use your own lock around calls that belong
  together, such as `hold_modifier()`, `press_key()` and `release_modifiers()`.
  Otherwise another thread's text can get in between.
- **From Rust**, serialize access yourself (e.g. behind a `Mutex`) when sharing an
  instance across threads.

## Rust Library Usage

Add to your `Cargo.toml`:

```toml
[dependencies]
eitype = { path = "../eitype" }  # or from crates.io when published
```

```rust
use eitype::{EiType, EiTypeConfig, EiTypeError};

fn main() -> Result<(), EiTypeError> {
    // Connect via portal
    let mut typer = EiType::connect_portal(EiTypeConfig::default())?;

    // Type text
    typer.type_text("Hello from Rust!")?;
    typer.press_key("Return")?;

    // With modifiers
    typer.hold_modifier("ctrl")?;
    typer.press_key("c")?;
    typer.release_modifiers()?;

    Ok(())
}
```

`EiType::type_stream` types from a reader as data arrives, until end of file,
keeping the EI connection serviced while it waits (this is what `eitype -`
uses). Pass an unbuffered reader such as a `File` or `UnixStream`, not a
`BufReader` or `StdinLock`. It can return with the keyboard paused, so run
anything that follows it with `EiType::execute_action_serviced`, which keeps
up with the server in the same way and waits for the keyboard to resume.

Use `execute_action_serviced` on any connection that stays open, too.
`type_text`, `press_key` and the other `&self` methods don't notice when the
keyboard layout changes, and then type the wrong characters or nothing.

Connecting fails with an error, rather than waiting indefinitely, if the
compositor pauses the keyboard while eitype connects and doesn't resume it
within 3 seconds.

## Development

```bash
# Set up dev environment with pre-commit hooks
pixi run -e dev install-hooks

# Run linting (cargo fmt + clippy)
pixi run -e dev lint
```

## Requirements

- Rust 1.89+
- Python 3.10+ (only for Python bindings)
- libxkbcommon (handled automatically by pixi, or install manually)

## Known Issues

- **GTK apps can reorder non-ASCII characters.** In GTK applications that use the IBus input method, characters such as `ü` or `ß` can end up at the front of the typed text, and eitype still reports success. The reordering happens in the receiving application and affects other typing tools too. It was reported on Ubuntu 24.04 (GNOME 46); IBus's maintainers couldn't reproduce it on GNOME 51 ([ibus/ibus#2934](https://github.com/ibus/ibus/issues/2934)). Starting the receiving application with `GTK_IM_MODULE=simple` avoids it. Details are in [#21](https://github.com/Adam-D-Lewis/eitype/issues/21).

## License

Apache 2.0
