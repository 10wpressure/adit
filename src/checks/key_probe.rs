//! What the terminal actually reports for a keypress.
//!
//! `adit --key-probe [flags]`
//!
//! The question this answers: under kitty's keyboard protocol, does this
//! terminal send the *base layout key* — the key's identity on a PC-101
//! keyboard — for an ordinary unmodified keypress? If it does, a Cyrillic
//! `р` arrives carrying `104`, which is `h`, and `ui::langmap`'s
//! hand-written table stops being the mechanism and becomes a fallback for
//! terminals that do not.
//!
//! It has to be a probe rather than a test. The answer depends on the
//! terminal, the multiplexer and the flags, and no amount of reading the
//! specification substitutes for what arrives on the wire.
//!
//! Raw bytes, deliberately. crossterm parses `CSI u` and keeps only the
//! shifted key (crossterm#968), so asking crossterm what the terminal sent
//! would return the answer with the interesting part already discarded.

use anyhow::Result;
use std::io::{IsTerminal, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// Disambiguate (1) + report alternate keys (4) + report all keys as
/// escape codes (8).
///
/// 8 is not optional for our purpose even though 4 is the flag that names
/// the feature: without it a key that generates text is sent as that text,
/// with no escape sequence and so nowhere to put the alternates. Normal
/// mode is exactly those keys.
pub const DEFAULT_FLAGS: u8 = 0b1101;

/// Terminals whose name is worth printing, because which one it is
/// decides the answer. Anything else is reported as present rather than
/// quoted.
///
/// `TERM_PROGRAM` is not always a terminal: it is an ordinary environment
/// variable and on a work machine it is quite often set to the name of the
/// company, a product or an internal tool. This output exists to be pasted
/// into a public bug report, so it prints the names it recognises and
/// declines to repeat anything else.
const KNOWN_TERMINALS: [&str; 10] = [
    "Apple_Terminal",
    "ghostty",
    "iTerm.app",
    "kitty",
    "rio",
    "tmux",
    "vscode",
    "WarpTerminal",
    "WezTerm",
    "alacritty",
];

fn terminal_name() -> String {
    known_terminal(std::env::var("TERM_PROGRAM").ok().as_deref())
}

/// Split from the environment so it can be tested: `unsafe_code` is
/// forbidden here, and setting a variable in a test needs it.
fn known_terminal(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return "(unset)".into();
    };
    match KNOWN_TERMINALS.iter().find(|k| k.eq_ignore_ascii_case(raw)) {
        Some(known) => (*known).to_string(),
        // deliberately not the value: see KNOWN_TERMINALS
        None => "(set, but not a terminal this knows — name it yourself if it matters)".into(),
    }
}

const KEYS_TO_READ: usize = 8;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub fn key_probe(flags: u8) -> Result<()> {
    println!("adit key probe");
    println!("  TERM={}", std::env::var("TERM").unwrap_or_default());
    println!("  TERM_PROGRAM={}", terminal_name());
    if std::env::var("TMUX").is_ok() {
        println!("  TMUX is set — tmux needs `set -g extended-keys on` to pass this through");
    }
    if std::env::var("ZELLIJ").is_ok() {
        println!("  ZELLIJ is set — run this outside it too, to tell the two apart");
    }
    println!("  pushing flags {flags:#06b} ({flags})");
    println!();
    println!("Press {KEYS_TO_READ} keys. Suggested, in this order:");
    println!("  1. h            (Latin layout)");
    println!("  2. ctrl-h       (Latin layout)");
    println!("  3. H            (Latin layout, shifted)");
    println!("  then switch the keyboard to Russian and press the same physical keys:");
    println!("  4. the h key    (sends р)");
    println!("  5. ctrl + h key (sends ctrl-р)");
    println!("  6. shift + h key");
    println!("  7. the / key    (does it stay / ?)");
    println!("  8. anything");
    println!();
    println!("Reading it: keys 1-3 are Latin, so there is nothing for the terminal");
    println!("to translate and \"no base layout key\" is the expected result. The");
    println!("answer is in keys 4-6. Run this in a bare terminal AND inside your");
    println!("multiplexer — a multiplexer can swallow the alternates on the way.");
    println!();

    anyhow::ensure!(std::io::stdin().is_terminal(), "key probe needs a terminal");
    let guard = Probe::start(flags)?;
    Probe::run();
    drop(guard);
    println!();
    Ok(())
}

/// Undoes both changes on every way out, including a panic. Two things
/// need putting back and they are easy to separate by accident: a
/// terminal left in "report all keys as escape codes" sends `CSI u` for
/// every key the following shell reads, and one left in raw mode has no
/// echo and no line editing. Either alone looks like a broken terminal.
struct Probe;

impl Probe {
    fn start(flags: u8) -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        // the guard exists before the flags are pushed, so an error
        // between here and the return still restores
        let guard = Self;
        let mut o = std::io::stdout();
        // ask what the terminal already supports before changing it
        let _ = o.write_all(b"\x1b[?u");
        let _ = write!(o, "\x1b[>{flags}u");
        let _ = o.flush();
        Ok(guard)
    }

    fn run() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 256];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        });

        let mut seen = 0;
        while seen < KEYS_TO_READ {
            let Ok(chunk) = rx.recv_timeout(IDLE_TIMEOUT) else {
                print!("\r\n  (timed out)\r\n");
                break;
            };
            // ctrl-c arrives as a byte only while the terminal is still in
            // legacy mode; under flag 8 it is CSI 99;5u, caught below
            if chunk.contains(&0x03) {
                print!("\r\n  (ctrl-c)\r\n");
                break;
            }
            let text = String::from_utf8_lossy(&chunk).into_owned();
            print!("  {:<28}", escape(&chunk));
            if let Some(d) = describe(&text) {
                print!("  {d}");
            }
            print!("\r\n");
            let _ = std::io::stdout().flush();
            if text.contains("99;5u") {
                print!("  (ctrl-c)\r\n");
                break;
            }
            // the reply to our support query is not a keypress
            if !text.starts_with("\x1b[?") {
                seen += 1;
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let mut o = std::io::stdout();
        let _ = o.write_all(b"\x1b[<u");
        let _ = o.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn escape(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| match b {
            0x1b => "ESC ".to_string(),
            0x20..=0x7e => (*b as char).to_string(),
            _ => format!("\\x{b:02x}"),
        })
        .collect()
}

/// Read the alternates out of a `CSI unicode:shifted:base ; mods u`.
fn describe(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix("\x1b[?").and_then(|r| r.strip_suffix('u')) {
        return Some(format!("terminal reports current flags = {rest}"));
    }
    let body = s.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let mut fields = body.split(';');
    let mut codes = fields.next()?.split(':');
    let key = codes.next().and_then(decode);
    let shifted = codes.next().and_then(decode);
    let base = codes.next().and_then(decode);
    let mods = fields.next().unwrap_or("1");
    let mut out = format!("key={}", key.unwrap_or_else(|| "?".into()));
    if let Some(s) = shifted {
        use std::fmt::Write;
        let _ = write!(out, " shifted={s}");
    }
    if let Some(b) = base {
        use std::fmt::Write;
        let _ = write!(out, "  BASE LAYOUT = {b}   <- the answer");
    } else {
        out.push_str("  no base layout key");
    }
    {
        use std::fmt::Write;
        let _ = write!(out, "  mods={mods}");
    }
    Some(out)
}

fn decode(field: &str) -> Option<String> {
    let n: u32 = field.parse().ok()?;
    let c = char::from_u32(n)?;
    Some(format!("{n} ({c})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe's output is meant to be pasted into a public bug report,
    /// and `TERM_PROGRAM` is an ordinary environment variable that is often
    /// set to a company or product name on a work machine.
    #[test]
    fn an_unrecognised_terminal_name_is_not_repeated() {
        let said = known_terminal(Some("AcmeCorpInternalShell"));
        assert!(
            !said.contains("AcmeCorp"),
            "the probe would paste it into a bug report: {said}"
        );
        assert!(said.contains("not a terminal"), "{said}");
    }

    /// But a terminal it recognises is the single most useful fact in the
    /// output — which one it is decides the answer — so it is printed.
    #[test]
    fn a_known_terminal_is_named() {
        assert_eq!(known_terminal(Some("WezTerm")), "WezTerm");
        assert_eq!(known_terminal(Some("kitty")), "kitty");
        // and the spelling is normalised to ours rather than echoed
        assert_eq!(known_terminal(Some("  KITTY  ")), "kitty");
    }

    #[test]
    fn an_absent_variable_says_so_rather_than_printing_nothing() {
        assert_eq!(known_terminal(None), "(unset)");
        assert_eq!(known_terminal(Some("   ")), "(unset)");
    }
}
