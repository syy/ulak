//! User output and errors; every user-facing error carries a "now do this" step.

use std::fmt;
use std::io::IsTerminal;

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

/// Keyed off stdout, so `ulak doctor > file` embeds no escape codes.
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

/// Without a terminal, and on Esc/Ctrl-C, the answer is NO.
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

/// `None` without a terminal and on Esc/Ctrl-C, like `confirm`.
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

macro_rules! fail {
    ($($msg:tt)*) => {
        $crate::ui::Fail::new(format!($($msg)*))
    };
}
pub(crate) use fail;

pub fn flatten(err: &anyhow::Error) -> String {
    match err.downcast_ref::<Fail>() {
        Some(f) if !f.now.is_empty() => format!("{} — now: {}", f.msg, f.now.join(" · ")),
        _ => format!("{err:#}"),
    }
}

pub fn print_json(report: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", json_text(report)?);
    Ok(())
}

pub fn json_text(report: &impl serde::Serialize) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(&serde_json::to_value(
        report,
    )?)?)
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Dim,
}

static HUSHED: std::sync::Mutex<Option<Vec<(Level, String)>>> = std::sync::Mutex::new(None);

/// While this lives, `info`/`ok`/`warn`/`dim` hold messages instead of writing over the
/// dashboard; dropping it prints whatever is still held.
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
