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
- Keyboard layout configuration via CLI or environment variables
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
- If the compositor removes the keyboard or ends the session, eitype exits
  with an error (status 1) straight away, even while waiting for input,
  instead of reconnecting, which could bring the permission dialog back.
  Input that hadn't been typed yet is not typed.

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

eitype uses XKB for keyboard layout handling. The keymap is determined in the following order:

1. **EI server keymap** - If the EI server provides a keymap, it is used automatically
2. **CLI/environment configuration** - If no server keymap, uses specified layout
3. **System default** - Falls back to the system's default XKB configuration

### CLI Options

```bash
# Use German keyboard layout
eitype -l de "Hallo Welt"

# Use US Dvorak layout
eitype -l us --variant dvorak "Hello"

# Full XKB configuration
eitype -l us --variant dvorak --model pc104 --options "ctrl:nocaps" "Hello"

# Select a specific layout index when multiple layouts are available
eitype --layout-index 1 "Hello"
```

### Multi-Layout Keymaps

When the EI server provides a keymap with multiple layouts (e.g., Dvorak + QWERTY), eitype uses layout index 0 by default. This is typically correct since layout 0 is the first/active layout.

If you need to use a different layout, specify it with `--layout-index`:

```bash
# Use the second layout (index 1)
eitype --layout-index 1 "Hello"
```

Use `-vv` to see all available layouts in the keymap.

### Environment Variables

You can also set keyboard layout via environment variables (CLI options take precedence):

- `XKB_DEFAULT_LAYOUT` - Keyboard layout (e.g., "us", "de", "fr")
- `XKB_DEFAULT_VARIANT` - Layout variant (e.g., "dvorak", "colemak", "nodeadkeys")
- `XKB_DEFAULT_MODEL` - Keyboard model (e.g., "pc104", "pc105")
- `XKB_DEFAULT_OPTIONS` - XKB options (e.g., "ctrl:nocaps")
- `XKB_DEFAULT_RULES` - XKB rules file

```bash
# Set German layout via environment
export XKB_DEFAULT_LAYOUT=de
eitype "Hallo"

# Override with CLI
XKB_DEFAULT_LAYOUT=de eitype -l fr "Bonjour"  # Uses French layout
```

## Python Usage

```python
from eitype import EiType, EiTypeConfig

# Simple connection via portal
typer = EiType.connect_portal()
typer.type_text("Hello from Python!")
typer.press_key("Return")

# With custom configuration
config = EiTypeConfig(layout="de", delay_ms=10)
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

## Thread Safety

`EiType` is `Send` but not `Sync`. You can **move** an instance between threads —
for example, create it on one thread and call it from a thread pool — but you must
**not** call its methods from two threads concurrently.

- **From Python**, this is automatic on standard CPython: the GIL serializes every
  call. On a free-threaded (no-GIL) interpreter the GIL no longer protects you, so
  wrap the instance in your own lock if more than one thread can reach it.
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

- Rust 1.70+
- Python 3.10+ (only for Python bindings)
- libxkbcommon (handled automatically by pixi, or install manually)

## License

Apache 2.0
