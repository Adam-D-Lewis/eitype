//! eitype CLI - A wtype-like tool for typing text using Emulated Input (EI) on Wayland
//!
//! This is the command-line interface for the eitype library.

use anyhow::{bail, Context, Result};
use clap::Parser;
use eitype::{Action, EiType, EiTypeConfig};
use log::{error, info, warn};
use std::fs::{self, File};
use std::os::fd::AsFd;
use std::path::PathBuf;

/// A TEXT argument that means "type stdin here" (as with wtype).
const STDIN_ARG: &str = "-";

// ============================================================================
// Token Storage (CLI-only, not in library)
// ============================================================================

fn get_token_path() -> PathBuf {
    let cache_dir = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".cache")
        });
    cache_dir.join("eitype").join("restore_token")
}

fn load_restore_token() -> Option<String> {
    let path = get_token_path();
    match fs::read_to_string(&path) {
        Ok(token) => {
            let token = token.trim().to_string();
            if !token.is_empty() {
                info!("Loaded restore token from {:?}", path);
                Some(token)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

fn save_restore_token(token: &str) -> Result<()> {
    let path = get_token_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create token directory: {:?}", parent))?;
    }
    fs::write(&path, token)
        .with_context(|| format!("Failed to save restore token to {:?}", path))?;
    info!("Saved restore token to {:?}", path);
    Ok(())
}

fn clear_restore_token() -> Result<()> {
    let path = get_token_path();
    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("Failed to remove token file: {:?}", path))?;
        info!("Cleared restore token from {:?}", path);
    }
    Ok(())
}

// ============================================================================
// CLI Arguments
// ============================================================================

/// A wtype-like tool for typing text using Emulated Input (EI) protocol
#[derive(Parser, Debug)]
#[command(name = "eitype", version, about, long_about = None)]
struct Args {
    /// Text to type (can be specified multiple times). A lone `-` types stdin
    /// instead, as it arrives, until EOF, keeping one session open; newlines are
    /// typed as Enter
    #[arg(value_name = "TEXT")]
    text: Vec<String>,

    /// Delay between key events in milliseconds
    #[arg(short = 'd', long, default_value = "0", value_name = "MS")]
    delay: u64,

    /// Press a special key (e.g., return, tab, escape, backspace)
    #[arg(short = 'k', long = "key", value_name = "KEY")]
    keys: Vec<String>,

    /// Hold a modifier key (e.g., shift, ctrl, alt, super)
    #[arg(short = 'M', long = "mod", value_name = "MOD")]
    modifiers: Vec<String>,

    /// Press and release a modifier key
    #[arg(short = 'P', long = "press-mod", value_name = "MOD")]
    press_modifiers: Vec<String>,

    /// Socket path for direct connection (defaults to LIBEI_SOCKET env var).
    /// If not specified, uses XDG RemoteDesktop portal.
    #[arg(short = 's', long, value_name = "PATH")]
    socket: Option<String>,

    /// XKB keyboard layout (e.g., "us", "de", "fr"); only used if the EI server
    /// provides no keymap. Overrides XKB_DEFAULT_LAYOUT and XKB_DEFAULT_VARIANT env vars.
    #[arg(short = 'l', long, value_name = "LAYOUT")]
    layout: Option<String>,

    /// XKB keyboard variant (e.g., "dvorak", "colemak"); only takes effect with
    /// --layout, and only if the EI server provides no keymap.
    #[arg(long, value_name = "VARIANT")]
    variant: Option<String>,

    /// XKB keyboard model (e.g., "pc104", "pc105"); only used if the EI server
    /// provides no keymap. Overrides XKB_DEFAULT_MODEL env var.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// XKB keyboard options (e.g., "ctrl:nocaps"); only used if the EI server
    /// provides no keymap. Overrides XKB_DEFAULT_OPTIONS env var.
    #[arg(long, value_name = "OPTIONS")]
    options: Option<String>,

    /// XKB layout index to use when multiple layouts are available.
    /// If not specified, auto-detects from the compositor (GNOME, KDE, Sway).
    #[arg(long, value_name = "INDEX")]
    layout_index: Option<u32>,

    /// Verbose output
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Clear saved portal session token and force new authorization dialog
    #[arg(long)]
    reset_token: bool,
}

/// One step of a run, performed in order.
#[derive(Debug)]
enum Step {
    /// Type text, press a key, or hold or press a modifier.
    Action {
        action: Action,
        /// Whether stdin was typed before this step. Typing stdin keeps up with
        /// the server and can end with the keyboard paused, so later steps keep
        /// up with it too (see `EiType::execute_action_serviced`).
        after_stdin: bool,
    },
    /// Type stdin as it arrives, until EOF (a `-` TEXT argument).
    Stdin,
}

impl Step {
    fn action(action: Action, after_stdin: bool) -> Self {
        Step::Action {
            action,
            after_stdin,
        }
    }
}

impl Args {
    /// Convert CLI args to EiTypeConfig.
    ///
    /// Only XKB flags that were actually passed go into the config. The
    /// `XKB_DEFAULT_*` environment variables are left to libxkbcommon, which
    /// fills in unset names from them when eitype has to build a keymap itself
    /// (the EI server provided none). That way they never count as settings
    /// that were ignored in favor of the server's keymap.
    fn to_config(&self) -> EiTypeConfig {
        EiTypeConfig {
            layout: self.layout.clone(),
            variant: self.variant.clone(),
            model: self.model.clone(),
            options: self.options.clone(),
            layout_index: self.layout_index,
            delay_ms: self.delay,
        }
    }

    /// Build the list of steps from CLI args
    fn to_steps(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut after_stdin = false;

        // Add held modifiers first
        for m in &self.modifiers {
            steps.push(Step::action(Action::ModifierHold(m.clone()), after_stdin));
        }

        // Add text; a lone `-` types stdin at that point
        for text in &self.text {
            if text == STDIN_ARG {
                steps.push(Step::Stdin);
                after_stdin = true;
            } else {
                steps.push(Step::action(Action::Type(text.clone()), after_stdin));
            }
        }

        // Add keys
        for key in &self.keys {
            steps.push(Step::action(Action::Key(key.clone()), after_stdin));
        }

        // Add pressed modifiers
        for m in &self.press_modifiers {
            steps.push(Step::action(Action::ModifierPress(m.clone()), after_stdin));
        }

        steps
    }
}

/// Get socket path from CLI arg or LIBEI_SOCKET environment variable.
fn get_socket_path(socket_arg: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = socket_arg {
        return Some(PathBuf::from(path));
    }
    if let Ok(socket) = std::env::var("LIBEI_SOCKET") {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            return Some(std::path::Path::new(&runtime_dir).join(socket));
        }
    }
    None
}

// ============================================================================
// Main
// ============================================================================

fn run(args: Args) -> Result<()> {
    let steps = args.to_steps();

    if steps.is_empty() {
        bail!("No text or keys to type. Use --help for usage.");
    }

    let config = args.to_config();

    // Handle --reset-token flag
    if args.reset_token {
        clear_restore_token()?;
    }

    // Connect to EI
    let mut eitype = if let Some(socket_path) = get_socket_path(args.socket.as_deref()) {
        // Socket path specified via -s or LIBEI_SOCKET
        EiType::connect_socket(&socket_path, config)?
    } else {
        // Default to portal (with session persistence)
        let saved_token = if args.reset_token {
            None
        } else {
            load_restore_token()
        };

        let (eitype, new_token) =
            EiType::connect_portal_with_token(config, saved_token.as_deref())?;

        // Save new token for future runs
        if let Some(token) = new_token {
            if let Err(e) = save_restore_token(&token) {
                warn!("Failed to save restore token: {}", e);
            }
        }

        eitype
    };

    // Execute steps
    for step in &steps {
        match step {
            Step::Action {
                action,
                after_stdin,
            } => {
                let result = if *after_stdin {
                    eitype.execute_action_serviced(action)
                } else {
                    eitype.execute_action(action)
                };
                if let Err(e) = result {
                    error!("Error executing actions: {}", e);
                    return Err(e.into());
                }
            }
            Step::Stdin => type_stdin(&mut eitype)?,
        }
    }

    // Release any held modifiers (if the keyboard is paused, the server has
    // already released them, and this doesn't wait for it to resume)
    eitype.release_modifiers()?;

    info!("Done");
    Ok(())
}

/// Type stdin as it arrives, until EOF, over the open session.
fn type_stdin(eitype: &mut EiType) -> Result<()> {
    // Read the descriptor directly: std's `Stdin` buffers internally, and bytes
    // in that buffer would be invisible to the poll that waits for input.
    let stdin = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .context("Failed to open stdin")?;
    eitype
        .type_stream(File::from(stdin))
        .context("Failed to type text from stdin")
}

fn main() {
    let args = Args::parse();

    // Setup logging
    let log_level = match args.verbose {
        0 => log::LevelFilter::Warn,
        1 => log::LevelFilter::Info,
        2 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    };

    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Warn)
        .filter_module("eitype", log_level)
        .format_timestamp(None)
        .init();

    if let Err(e) = run(args) {
        error!("{:#}", e);
        std::process::exit(1);
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parsing_basic() {
        let args = Args::try_parse_from(["eitype", "hello"]).unwrap();
        assert_eq!(args.text, vec!["hello"]);
        assert_eq!(args.delay, 0);
    }

    #[test]
    fn test_cli_parsing_multiple_text() {
        let args = Args::try_parse_from(["eitype", "hello", "world"]).unwrap();
        assert_eq!(args.text, vec!["hello", "world"]);
    }

    #[test]
    fn test_cli_parsing_delay() {
        let args = Args::try_parse_from(["eitype", "-d", "100", "hello"]).unwrap();
        assert_eq!(args.delay, 100);
    }

    #[test]
    fn test_cli_parsing_keys() {
        let args = Args::try_parse_from(["eitype", "-k", "return", "-k", "tab"]).unwrap();
        assert_eq!(args.keys, vec!["return", "tab"]);
    }

    #[test]
    fn test_cli_parsing_modifiers() {
        let args = Args::try_parse_from(["eitype", "-M", "ctrl", "-M", "shift", "c"]).unwrap();
        assert_eq!(args.modifiers, vec!["ctrl", "shift"]);
        assert_eq!(args.text, vec!["c"]);
    }

    #[test]
    fn test_cli_parsing_socket() {
        let args = Args::try_parse_from(["eitype", "-s", "/tmp/eis-0", "hello"]).unwrap();
        assert_eq!(args.socket, Some("/tmp/eis-0".to_string()));
    }

    #[test]
    fn test_cli_parsing_verbose() {
        let args = Args::try_parse_from(["eitype", "-v", "hello"]).unwrap();
        assert_eq!(args.verbose, 1);

        let args = Args::try_parse_from(["eitype", "-vv", "hello"]).unwrap();
        assert_eq!(args.verbose, 2);
    }

    #[test]
    fn test_cli_parsing_layout() {
        let args = Args::try_parse_from(["eitype", "-l", "de", "hello"]).unwrap();
        assert_eq!(args.layout, Some("de".to_string()));
    }

    #[test]
    fn test_cli_parsing_full_xkb_config() {
        let args = Args::try_parse_from([
            "eitype",
            "-l",
            "us",
            "--variant",
            "dvorak",
            "--model",
            "pc104",
            "--options",
            "ctrl:nocaps",
            "hello",
        ])
        .unwrap();
        assert_eq!(args.layout, Some("us".to_string()));
        assert_eq!(args.variant, Some("dvorak".to_string()));
        assert_eq!(args.model, Some("pc104".to_string()));
        assert_eq!(args.options, Some("ctrl:nocaps".to_string()));
    }

    #[test]
    fn test_to_config() {
        let args = Args::try_parse_from([
            "eitype",
            "-l",
            "de",
            "--variant",
            "nodeadkeys",
            "-d",
            "50",
            "hello",
        ])
        .unwrap();

        let config = args.to_config();
        assert_eq!(config.layout, Some("de".to_string()));
        assert_eq!(config.variant, Some("nodeadkeys".to_string()));
        assert_eq!(config.delay_ms, 50);
    }

    /// Steps as short descriptions, for compact assertions.
    fn describe(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .map(|step| match step {
                Step::Stdin => "stdin".to_string(),
                Step::Action {
                    action,
                    after_stdin,
                } => {
                    let action = match action {
                        Action::Type(text) => format!("type {}", text),
                        Action::Key(key) => format!("key {}", key),
                        Action::ModifierHold(m) => format!("hold {}", m),
                        Action::ModifierPress(m) => format!("press {}", m),
                    };
                    if *after_stdin {
                        format!("{} (after stdin)", action)
                    } else {
                        action
                    }
                }
            })
            .collect()
    }

    fn steps_for(args: &[&str]) -> Vec<String> {
        let args = Args::try_parse_from(std::iter::once("eitype").chain(args.iter().copied()));
        describe(&args.unwrap().to_steps())
    }

    #[test]
    fn test_to_steps() {
        // Held modifiers, then text, then keys, then pressed modifiers
        assert_eq!(
            steps_for(&["-M", "ctrl", "hello", "-k", "return", "-P", "shift"]),
            ["hold ctrl", "type hello", "key return", "press shift"]
        );
    }

    #[test]
    fn test_dash_types_stdin() {
        let args = Args::try_parse_from(["eitype", "-"]).unwrap();
        assert_eq!(args.text, vec!["-"]);
        assert_eq!(describe(&args.to_steps()), ["stdin"]);
    }

    #[test]
    fn test_dash_keeps_its_position_among_text() {
        assert_eq!(
            steps_for(&["before", "-", "after"]),
            ["type before", "stdin", "type after (after stdin)"]
        );
    }

    #[test]
    fn test_dash_with_modifiers_and_keys() {
        // Held modifiers stay down for the whole stream; keys run after it,
        // keeping up with the server as the stream did.
        assert_eq!(
            steps_for(&["-M", "ctrl", "-", "-k", "return", "-P", "shift"]),
            [
                "hold ctrl",
                "stdin",
                "key return (after stdin)",
                "press shift (after stdin)"
            ]
        );
    }

    #[test]
    fn test_dash_after_double_dash_still_types_stdin() {
        // `--` ends option parsing but a lone `-` still means stdin, as in wtype.
        assert_eq!(steps_for(&["--", "-"]), ["stdin"]);
    }

    #[test]
    fn test_text_containing_a_dash_is_typed() {
        assert_eq!(
            steps_for(&["--", "a - b", "--", "-x"]),
            ["type a - b", "type --", "type -x"]
        );
    }
}
