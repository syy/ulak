//! Terminal output helpers and the project-wide error convention:
//! every user-facing error carries at least one "now do this" suggestion.

use std::fmt;
use std::io::IsTerminal;

/// ANSI styles, empty when stderr is not a terminal.
pub struct Style {
    pub dim: &'static str,
    pub red: &'static str,
    pub green: &'static str,
    pub yellow: &'static str,
    pub blue: &'static str,
    pub bold: &'static str,
    pub off: &'static str,
}

pub fn style() -> Style {
    styled(std::io::stderr().is_terminal())
}

/// For report-style output that goes to stdout (doctor tables): color
/// must key off the stream it lands on, or `ulak doctor > file`
/// embeds escape codes.
pub fn style_stdout() -> Style {
    styled(std::io::stdout().is_terminal())
}

fn styled(on: bool) -> Style {
    if on {
        Style {
            dim: "\x1b[2m",
            red: "\x1b[31m",
            green: "\x1b[32m",
            yellow: "\x1b[33m",
            blue: "\x1b[34m",
            bold: "\x1b[1m",
            off: "\x1b[0m",
        }
    } else {
        Style {
            dim: "",
            red: "",
            green: "",
            yellow: "",
            blue: "",
            bold: "",
            off: "",
        }
    }
}

pub fn info(msg: &str) {
    if hushed(Level::Info, msg) {
        return;
    }
    let s = style();
    eprintln!("{}==>{} {msg}", s.blue, s.off);
}

pub fn ok(msg: &str) {
    if hushed(Level::Ok, msg) {
        return;
    }
    let s = style();
    eprintln!("{} ok {} {msg}", s.green, s.off);
}

pub fn warn(msg: &str) {
    if hushed(Level::Warn, msg) {
        return;
    }
    let s = style();
    eprintln!("{}warning{} {msg}", s.yellow, s.off);
}

pub fn dim(msg: &str) {
    if hushed(Level::Dim, msg) {
        return;
    }
    let s = style();
    eprintln!("{}    {msg}{}", s.dim, s.off);
}

/// Ask before doing something the user cannot undo. Without a terminal
/// the answer is NO — a script must never be silently consented for.
/// Esc/Ctrl-C is also NO, and the caller's error then explains the way
/// forward, so aborting never loses the guidance.
pub fn confirm(question: &str) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(false);
    }
    match inquire::Confirm::new(question).with_default(false).prompt() {
        Ok(answer) => Ok(answer),
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(false),
        Err(e) => Err(anyhow::Error::new(e).context("confirmation prompt failed")),
    }
}

/// Ask the user to pick one of `options`, by index. `None` without a
/// terminal and on Esc/Ctrl-C, like `confirm`: the caller's refusal then
/// lists the same choices as commands, so declining loses nothing.
pub fn pick(question: &str, options: &[String]) -> anyhow::Result<Option<usize>> {
    if options.is_empty() || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(None);
    }
    match inquire::Select::new(question, options.to_vec()).raw_prompt() {
        Ok(choice) => Ok(Some(choice.index)),
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context("selection prompt failed")),
    }
}

/// An error with concrete next steps. Rendered by main as:
///
/// ```text
/// error: <what went wrong>
///   now: <do this>
///        <or this>
/// ```
#[derive(Debug)]
pub struct Fail {
    pub msg: String,
    pub now: Vec<String>,
}

impl Fail {
    pub fn new(msg: impl Into<String>) -> Self {
        Fail {
            msg: msg.into(),
            now: Vec::new(),
        }
    }

    pub fn now(mut self, step: impl Into<String>) -> Self {
        self.now.push(step.into());
        self
    }

    /// A step only some callers can offer. One method rather than an
    /// `if let` at each site: a conditional step written by hand gets
    /// written once and forgotten at the second dead end beside it.
    pub fn maybe_now(self, step: Option<impl Into<String>>) -> Self {
        match step {
            Some(step) => self.now(step),
            None => self,
        }
    }

    pub fn into_err(self) -> anyhow::Error {
        anyhow::Error::new(self)
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.msg)
    }
}

impl std::error::Error for Fail {}

/// Shorthand for `Fail::new(format!(…))`. Steps and the conversion to
/// an error are chained on:
/// `return Err(fail!("msg {x}").now("step one").into_err())`.
macro_rules! fail {
    ($($msg:tt)*) => {
        $crate::ui::Fail::new(format!($($msg)*))
    };
}
pub(crate) use fail;

/// A Fail's message plus its now-steps, flattened onto one line.
///
/// For the callers that REPORT rather than exit — doctor's problem list,
/// and the service, whose warnings are the only voice it has. `{e:#}`
/// alone silently drops the "now do this" half, which is the half the
/// project promises: a background process saying what broke and not what
/// to do about it is how a user ends up living with a dead service.
pub fn flatten(err: &anyhow::Error) -> String {
    match err.downcast_ref::<Fail>() {
        Some(f) if !f.now.is_empty() => format!("{} — now: {}", f.msg, f.now.join(" · ")),
        _ => format!("{err:#}"),
    }
}

/// A machine-readable report on stdout: pretty JSON with every object's
/// keys sorted, whatever order the struct declares them in, so a script
/// diffing two runs sees only what changed. No style ever reaches it.
pub fn print_json(report: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", json_text(report)?);
    Ok(())
}

/// The text `print_json` writes, apart from the writing. Going through
/// `serde_json::Value` is what sorts the keys: its map is ordered.
pub fn json_text(report: &impl serde::Serialize) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&serde_json::to_value(
        report,
    )?)?)
}

/// Render any error chain; Fail errors get their "now:" block. Errors
/// without one (rare internal failures) still get a next step — the
/// contract is: no dead-end error messages, ever.
pub fn render_error(err: &anyhow::Error) {
    let s = style();
    eprintln!("{}error{} {err:#}", s.red, s.off);
    match err.downcast_ref::<Fail>() {
        Some(fail) if !fail.now.is_empty() => {
            for (i, step) in fail.now.iter().enumerate() {
                if i == 0 {
                    eprintln!("  {}now{} {step}", s.bold, s.off);
                } else {
                    eprintln!("      {step}");
                }
            }
        }
        _ => {
            eprintln!(
                "  {}now{} run: ulak doctor   (diagnoses most local/server setup issues)",
                s.bold, s.off
            );
        }
    }
}

// ─── while the dashboard owns the terminal ──────────────────────────

/// Which helper a held message came through, so the dashboard can show
/// it the way the terminal would have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Dim,
}

static HUSHED: std::sync::Mutex<Option<Vec<(Level, String)>>> = std::sync::Mutex::new(None);

/// While this guard lives, `info`, `ok`, `warn` and `dim` hold their
/// message instead of writing it.
///
/// `ulak ui` draws every cell of the screen in raw mode, and a warning
/// from deep inside the ssh layer — "stopped answering, retrying" —
/// written there lands on top of the frame and stays until the next full
/// redraw. Held instead, the dashboard shows it in its own words
/// (`take_hushed`). Dropping the guard prints whatever is still held, and
/// the dashboard drops it only after giving the terminal back, so no
/// warning is ever lost — only moved.
#[must_use]
pub struct Hush(());

pub fn hush() -> Hush {
    *HUSHED.lock().unwrap_or_else(|p| p.into_inner()) = Some(Vec::new());
    Hush(())
}

impl Drop for Hush {
    fn drop(&mut self) {
        let held = HUSHED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .unwrap_or_default();
        for (level, msg) in held {
            match level {
                Level::Info => info(&msg),
                Level::Ok => ok(&msg),
                Level::Warn => warn(&msg),
                Level::Dim => dim(&msg),
            }
        }
    }
}

/// Everything held since the last call, oldest first.
pub fn take_hushed() -> Vec<(Level, String)> {
    HUSHED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_mut()
        .map(std::mem::take)
        .unwrap_or_default()
}

fn hushed(level: Level, msg: &str) -> bool {
    match HUSHED.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        Some(held) => {
            held.push((level, msg.to_string()));
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    /// A script diffing two runs must not see keys move: whatever order a
    /// struct declares, the text is sorted.
    #[test]
    fn json_reports_sort_their_keys_at_every_depth() {
        #[derive(serde::Serialize)]
        struct Inner {
            zeta: u8,
            alpha: u8,
        }
        #[derive(serde::Serialize)]
        struct Outer {
            zulu: Inner,
            bravo: Vec<Inner>,
        }
        let text = super::json_text(&Outer {
            zulu: Inner { zeta: 1, alpha: 2 },
            bravo: vec![Inner { zeta: 3, alpha: 4 }],
        })
        .unwrap();
        let order = |a: &str, b: &str| text.find(a).unwrap() < text.find(b).unwrap();
        assert!(order("\"bravo\"", "\"zulu\""), "{text}");
        assert!(order("\"alpha\": 4", "\"zeta\": 3"), "{text}");
        assert!(order("\"alpha\": 2", "\"zeta\": 1"), "{text}");
    }
}
