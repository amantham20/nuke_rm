//! Terminal input and output.

use std::{
    borrow::Cow,
    io::{self, Write},
    path::Path,
    thread,
    time::Duration,
};

use indicatif::{ProgressBar, ProgressStyle};

/// `println!` that ignores write errors. The reader going away (`nuke ... |
/// head`) must not panic the program halfway through a deletion.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// [`say!`] for warnings and errors, on stderr.
macro_rules! complain {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub(crate) use {complain, say};

/// A path made safe to print: control characters are escaped, so a file name
/// cannot forge output lines or send terminal escape sequences.
pub fn show(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    if !text.chars().any(char::is_control) {
        return text;
    }
    let mut escaped = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if c.is_control() {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    Cow::Owned(escaped)
}

/// Prints `prompt` and reads one trimmed line. `None` at end of input.
pub fn ask(prompt: &str) -> Option<String> {
    let mut stdout = io::stdout();
    let _ = write!(stdout, "{prompt}");
    let _ = stdout.flush();

    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(n) if n > 0 => Some(line.trim().to_owned()),
        _ => {
            say!();
            None
        }
    }
}

/// Asks a yes/no question; anything but yes, including end of input, is no.
pub fn confirm(prompt: &str) -> bool {
    ask(prompt).is_some_and(|a| matches!(a.to_lowercase().as_str(), "y" | "yes"))
}

/// Counts down before a large deletion. Nothing has been touched yet, so
/// Ctrl+C simply ends the process.
pub fn countdown(seconds: u32) {
    say!("\n⏱️  Starting in {seconds} seconds (Ctrl+C to abort)...");
    let mut stdout = io::stdout();
    for left in (1..=seconds).rev() {
        let _ = write!(stdout, "\r   {left}...");
        let _ = stdout.flush();
        thread::sleep(Duration::from_secs(1));
    }
    say!("\r       ");
}

/// Progress bar on stderr; draws nothing when that is not a terminal.
pub fn progress_bar(len: usize) -> ProgressBar {
    let style = ProgressStyle::with_template(
        "{msg:.cyan} {percent:>3}% [{bar:40.green}] ({pos}/{len}, {per_sec})",
    )
    .expect("the template is valid")
    .progress_chars("=> ");
    ProgressBar::new(len as u64)
        .with_style(style)
        .with_message("Deleting")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_escapes_control_characters_only() {
        assert_eq!(show(Path::new("/a b/é.txt")), "/a b/é.txt");
        assert_eq!(show(Path::new("a\nb\u{1b}[2J")), "a\\nb\\u{1b}[2J");
    }

    #[test]
    fn progress_template_is_valid() {
        progress_bar(3).finish_and_clear();
    }
}
