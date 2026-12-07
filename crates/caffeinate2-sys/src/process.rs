//! `caffeinate2_sys::process`: the panic hook every bin's `main` installs first. It writes one
//! `panic: <message>` line to stderr (and, for the helper and tray, to the unified log) and calls
//! `std::process::abort()`. It touches no CF and starts no thread, so it may run before the
//! drop-in's `fork`; tested by `tests/panic_abort.rs`.
//!
//! When a panic happens the hook does not allocate: the line is formatted into a fixed buffer on
//! the stack (`fmt::Write` into `Line`), written with `write(2)`, and handed to `os_log` as a
//! C string in that same buffer. Only installing it allocates (the hook's `Box`, the `os_log_t`).

use std::ffi::CStr;
use std::fmt::{self, Write as _};
use std::panic::PanicHookInfo;

use crate::log::{self, UnifiedLog};

/// The longest panic line, newline included; a longer message is cut at a character boundary.
const LINE_MAX: usize = 2048;

/// Installs the panic hook of the CLIs: the line goes to stderr through one `write(2)`. See
/// [`abort_on_panic_to`].
pub fn abort_on_panic() {
    install(None);
}

/// Installs the panic hook. A panic on any thread then writes one `panic: <message> at
/// <file>:<line>:<col>` line to stderr and, as a fault, to the unified log under `category`
/// (launchd and Launch Services send the helper's and the tray's stderr nowhere), and aborts the
/// whole process (SIGABRT), in every build profile, so an unwinding thread can never leave the
/// process running with half-updated state. Nothing is allocated when the panic happens: a panic
/// from an allocation failure, or under a held allocator lock, still reports.
pub fn abort_on_panic_to(category: &CStr) {
    install(Some(UnifiedLog::new(category)));
}

fn install(log: Option<UnifiedLog>) {
    std::panic::set_hook(Box::new(move |info| {
        let mut line = Line::new();
        write_panic_line(&mut line, info);
        log::write_stderr(line.end_with(b'\n'));
        if let Some(log) = log
            && let Ok(c) = CStr::from_bytes_with_nul(line.end_with(0))
        {
            log.fault(c);
        }
        std::process::abort();
    }));
}

fn write_panic_line(out: &mut Line, info: &PanicHookInfo<'_>) {
    let message = info.payload_as_str().unwrap_or("Box<dyn Any>");
    let _ = match info.location() {
        Some(at) => write!(
            out,
            "panic: {message} at {}:{}:{}",
            at.file(),
            at.line(),
            at.column()
        ),
        None => write!(out, "panic: {message}"),
    };
}

/// A fixed buffer of up to [`LINE_MAX`] bytes of UTF-8 that never allocates; writes past the end
/// are cut at a character boundary and still succeed, so the start of a line always survives.
struct Line {
    buf: [u8; LINE_MAX],
    len: usize,
}

impl Line {
    fn new() -> Self {
        Line {
            buf: [0; LINE_MAX],
            len: 0,
        }
    }

    #[cfg(test)]
    fn as_str(&self) -> &str {
        // Only whole characters of `&str`s are copied in, so the prefix is UTF-8.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }

    /// The line followed by `end` (`\n` for stderr, NUL for a C string), in the byte kept for it;
    /// calling it again replaces that byte. A NUL inside the message cuts the C string there.
    fn end_with(&mut self, end: u8) -> &[u8] {
        let at = self.len.min(LINE_MAX - 1);
        self.buf[at] = end;
        if end == 0
            && let Some(nul) = self.buf[..at].iter().position(|&b| b == 0)
        {
            return &self.buf[..=nul];
        }
        &self.buf[..=at]
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Keep one byte for the newline or NUL `end_with` adds.
        let room = LINE_MAX - 1 - self.len.min(LINE_MAX - 1);
        let mut take = s.len().min(room);
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::{LINE_MAX, Line};

    #[test]
    fn a_long_line_is_cut_at_a_character_boundary() {
        let mut line = Line::new();
        write!(line, "panic: {}", "é".repeat(LINE_MAX)).unwrap();
        assert!(line.as_str().len() < LINE_MAX);
        assert!(line.as_str().starts_with("panic: é"));
        let with_newline = line.end_with(b'\n');
        assert!(
            with_newline.ends_with("é\n".as_bytes()),
            "room is kept for the newline"
        );
        let c = line.end_with(0);
        assert_eq!(c.last(), Some(&0));
        assert!(std::ffi::CStr::from_bytes_with_nul(c).is_ok());
    }

    #[test]
    fn a_nul_in_the_message_ends_the_c_string() {
        let mut line = Line::new();
        write!(line, "panic: a\0b").unwrap();
        assert_eq!(line.end_with(b'\n'), b"panic: a\0b\n");
        assert_eq!(line.end_with(0), b"panic: a\0");
    }
}
