//! Pseudo-terminals for the tests that need a controlling terminal: ^C and job control.

#![allow(
    unsafe_code,
    reason = "openpty, setsid and TIOCSCTTY; listed in crates/unsafe-allowlist.txt"
)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

/// A new pty: `(master, slave)`.
///
/// # Panics
///
/// If `openpty` fails.
#[must_use]
pub fn openpty() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY:
    // Operation: `openpty(amaster, aslave, NULL, NULL, NULL)` (openpty(3)). Contract: the two
    // out-pointers writable for one `int` each; null name, termios and winsize are allowed.
    // Evidence: `master` and `slave` are locals, exclusively borrowed for the call.
    let rc = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY:
    // Operation: `OwnedFd::from_raw_fd(master)`. Contract (std): the fd is open and owned by
    // nothing else. Evidence: `openpty` just returned it, and nothing else took it.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: as above, for `slave`.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    (master, slave)
}

/// In the forked child: a new session whose controlling terminal is `fd`.
fn take_ctty(fd: i32) -> std::io::Result<()> {
    // SAFETY:
    // Operation: `setsid()` (setsid(2)). Contract: none on memory.
    if unsafe { libc::setsid() } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY:
    // Operation: `ioctl(fd, TIOCSCTTY, 0)` (tty(4)). Contract: `TIOCSCTTY` takes no pointer
    // argument. `fd` is the pty slave, open in the child (std dup2s it onto the stdio fds after
    // `pre_exec` and keeps the original open until exec).
    if unsafe { libc::ioctl(fd, libc::TIOCSCTTY.into(), 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Where [`on_ctty`] puts the command's stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdout {
    /// On the pty, with stdin and stderr.
    Pty,
    /// `/dev/null`: libtest's own stdout stays off the pty, so a shell under test writes what
    /// the test reads to stderr.
    Null,
}

/// What a pty's master side has read so far, and the master to type on.
#[derive(Debug)]
pub struct Pty {
    master: File,
    out: Arc<Mutex<String>>,
}

impl Pty {
    /// Types `bytes` on the terminal.
    ///
    /// # Panics
    ///
    /// If the write fails.
    pub fn typed(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    /// Everything read from the terminal so far, with `\r` removed.
    ///
    /// # Panics
    ///
    /// If the reader thread panicked.
    #[must_use]
    pub fn seen(&self) -> String {
        self.out.lock().unwrap().clone()
    }
}

/// Runs `cmd` as a session leader whose controlling terminal is a new pty on stdin and stderr
/// (and stdout, per `stdout`), so the pty's ^C goes to its foreground process group.
///
/// # Panics
///
/// If the pty cannot be opened or `cmd` cannot be spawned.
#[must_use]
pub fn on_ctty(mut cmd: Command, stdout: Stdout) -> (Child, Pty) {
    let (master, slave) = openpty();
    let fd = slave.as_raw_fd();
    let out = match stdout {
        Stdout::Pty => Stdio::from(slave.try_clone().unwrap()),
        Stdout::Null => Stdio::null(),
    };
    cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(out)
        .stderr(Stdio::from(slave));
    // SAFETY:
    // Operation: `Command::pre_exec` (std): the closure runs in the forked child before exec,
    // where only async-signal-safe calls are allowed. Evidence: `take_ctty` calls only `setsid`
    // and `ioctl`, both async-signal-safe system calls, and allocates nothing.
    unsafe {
        cmd.pre_exec(move || take_ctty(fd));
    }
    let child = cmd.spawn().unwrap();
    drop(cmd);
    let mut reader = File::from(master.try_clone().unwrap());
    let out = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&out);
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            sink.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]).replace('\r', ""));
        }
    });
    let pty = Pty {
        master: File::from(master),
        out,
    };
    (child, pty)
}
