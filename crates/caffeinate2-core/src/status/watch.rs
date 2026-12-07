//! The pure parts of `caff status --watch`: which renders are printed and how, and when the next
//! countdown tick is due. The event loop that reads the system is the CLI's.
//!
//! What changes the status is heard as it happens (power and thermal notifications, powerd's
//! assertion-change notification, the helper's status pushes, writes to the settings file), so
//! the timers here only back those up: a slow safety net for anything not heard (a process
//! exiting changes its attribution, a login item is toggled), a faster poll only when assertion
//! changes cannot be heard, and a countdown tick only while a time left is on screen.

use std::time::Duration;

use super::document::Report;
use super::human;

/// The re-read when nothing was heard for this long.
pub const SAFETY_NET: Duration = Duration::from_secs(10);
/// The re-read interval while powerd's assertion-change notification is unavailable.
pub const POLL: Duration = Duration::from_secs(2);
/// Events arriving within this long of the first make one re-read: a release posts more than once.
pub const SETTLE: Duration = Duration::from_millis(50);

/// Clears a terminal and puts the cursor home.
pub const CLEAR: &str = "\x1b[H\x1b[2J";

/// How renders are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The human output on a terminal: each render replaces the last.
    Terminal,
    /// The human output to a pipe or file: renders one after another, a blank line between.
    Lines,
    /// `--json`: one compact document per line (NDJSON).
    Json,
}

/// The renders printed so far: only one that reads differently from the last is printed again.
#[derive(Debug)]
pub struct Frames {
    mode: Mode,
    last: Option<String>,
}

impl Frames {
    #[must_use]
    pub fn new(mode: Mode) -> Frames {
        Frames { mode, last: None }
    }

    /// The bytes to write for a render: `body` (the human text, or the one-line document) unless
    /// its `key` equals the last printed one's. The human text is its own key; a document's is
    /// [`super::document::change_key`], which leaves out the time it was made. `footer` follows a
    /// terminal render and is not part of the comparison.
    pub fn next(&mut self, key: String, body: &str, footer: &str) -> Option<String> {
        if self.last.as_ref() == Some(&key) {
            return None;
        }
        let first = self.last.is_none();
        self.last = Some(key);
        Some(match self.mode {
            Mode::Terminal => format!("{CLEAR}{body}{footer}"),
            Mode::Lines if first => body.to_owned(),
            Mode::Lines => format!("\n{body}"),
            Mode::Json => format!("{body}\n"),
        })
    }
}

/// When the human output next changes by time alone: the soonest step of a hold's time left.
/// `None` when nothing shown counts down, or for JSON, which shows the end time instead.
#[must_use]
pub fn next_tick(r: &Report, mode: Mode) -> Option<Duration> {
    if mode == Mode::Json {
        return None;
    }
    r.helper
        .holds
        .iter()
        .flatten()
        .filter_map(|h| h.remaining.and_then(human::until_change))
        .min()
}

#[cfg(test)]
mod tests {
    use super::{CLEAR, Frames, Mode};

    #[test]
    fn terminal_frames_redraw_only_on_change() {
        let mut f = Frames::new(Mode::Terminal);
        assert_eq!(
            f.next("a\n".to_owned(), "a\n", "--\n"),
            Some(format!("{CLEAR}a\n--\n"))
        );
        assert_eq!(f.next("a\n".to_owned(), "a\n", "--\n"), None);
        assert_eq!(
            f.next("b\n".to_owned(), "b\n", ""),
            Some(format!("{CLEAR}b\n"))
        );
        // Back to an earlier render: it differs from the last one, so it is drawn.
        assert!(f.next("a\n".to_owned(), "a\n", "").is_some());
    }

    #[test]
    fn line_frames_are_separated_by_a_blank_line() {
        let mut f = Frames::new(Mode::Lines);
        assert_eq!(
            f.next("a\n".to_owned(), "a\n", "ignored"),
            Some("a\n".to_owned())
        );
        assert_eq!(f.next("a\n".to_owned(), "a\n", ""), None);
        assert_eq!(
            f.next("b\n".to_owned(), "b\n", ""),
            Some("\nb\n".to_owned())
        );
    }

    // A document is compared without its time: the same state made later is not printed again.
    #[test]
    fn json_frames_compare_by_key() {
        let mut f = Frames::new(Mode::Json);
        assert_eq!(
            f.next("k1".to_owned(), r#"{"t":1}"#, ""),
            Some("{\"t\":1}\n".to_owned())
        );
        assert_eq!(f.next("k1".to_owned(), r#"{"t":2}"#, ""), None);
        assert_eq!(
            f.next("k2".to_owned(), r#"{"t":3}"#, ""),
            Some("{\"t\":3}\n".to_owned())
        );
    }
}
