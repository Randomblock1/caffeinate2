//! One blocking framed session with the helper: connect with the client's errors, the greeting
//! checks, and frame reads bounded by a deadline. The one-shot calls (`status`, `verdict`, the
//! installer's greeting check) use it whole; a [`super::Connection`] uses it for its handshake.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use super::types::ClientError;
use crate::proto::{FrameDecoder, Greeting, Message, PROTO, Request, frame};
use caffeinate2_sys::clock::{self, Mono};
use caffeinate2_sys::paths::{Instance, InstanceKind};
use caffeinate2_sys::socket;

/// The greeting may wait out launchd's restart throttle ([`crate::plist::THROTTLE_INTERVAL`], 5 s)
/// after a crash, with time to spare for the helper's start.
pub const GREETING_TIMEOUT: Duration = Duration::from_secs(15);
/// A write that cannot complete within this long means the helper stopped reading.
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Bytes read per `read`.
pub(super) const CHUNK: usize = 16 * 1024;

pub(super) fn now() -> Mono {
    Mono(clock::monotonic())
}

/// A session: the socket and the frames read from it so far.
#[derive(Debug)]
pub(super) struct Session {
    pub(super) stream: UnixStream,
    pub(super) frames: FrameDecoder,
}

/// A read that did not produce a message.
#[derive(Debug)]
pub(super) enum ReadError {
    /// The peer closed.
    Eof,
    /// Nothing complete before the deadline.
    Timeout,
    /// Bytes that are not this protocol's frames or messages. Fatal for the connection: retrying
    /// would only read the same garbage again.
    Garbage(String),
    /// Another socket error.
    Io(io::Error),
}

impl Session {
    /// `connect()` with the client's errors: `ENOENT` or `ECONNREFUSED` is "not installed or not
    /// loaded", `EACCES` "not an administrator". No `SIGPIPE`, and a bounded write time.
    pub(super) fn connect(inst: &Instance) -> Result<Session, ClientError> {
        let stream = UnixStream::connect(&inst.socket).map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT | libc::ECONNREFUSED) => missing(inst),
            Some(libc::EACCES) => ClientError::NotAdmin,
            _ => ClientError::Io(e.to_string()),
        })?;
        let io = |e: io::Error| ClientError::Io(e.to_string());
        socket::set_nosigpipe(stream.as_fd()).map_err(io)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(io)?;
        Ok(Session::new(stream))
    }

    /// A session on a connected stream, nothing read yet.
    pub(super) fn new(stream: UnixStream) -> Session {
        Session {
            stream,
            frames: FrameDecoder::new(),
        }
    }

    /// The next message by `by` (`None`: as long as it takes).
    pub(super) fn read(&mut self, by: Option<Mono>) -> Result<Message, ReadError> {
        loop {
            match self.frames.next_frame() {
                Ok(Some(body)) => {
                    return Message::decode(&body).map_err(|e| ReadError::Garbage(e.to_string()));
                }
                Ok(None) => {}
                Err(e) => return Err(ReadError::Garbage(e.to_string())),
            }
            let wait = match by {
                None => None,
                Some(d) => {
                    let left = d.since(now());
                    if left.is_zero() {
                        return Err(ReadError::Timeout);
                    }
                    // `set_read_timeout` refuses zero.
                    Some(left.max(Duration::from_millis(1)))
                }
            };
            // macOS refuses a timeout (EINVAL) once the peer has closed, though what it sent
            // before closing (an error frame, a greeting) is still buffered. That read must not
            // be unbounded: it is made non-blocking, so it returns the buffered bytes or the end,
            // and a socket with nothing to read is lost.
            let mut chunk = [0u8; CHUNK];
            let got = match self.stream.set_read_timeout(wait) {
                Ok(()) => self.stream.read(&mut chunk),
                Err(refused) => {
                    self.stream.set_nonblocking(true).map_err(ReadError::Io)?;
                    let got = self.stream.read(&mut chunk);
                    let _ = self.stream.set_nonblocking(false);
                    match got {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            return Err(ReadError::Io(refused));
                        }
                        got => got,
                    }
                }
            };
            match got {
                Ok(0) => return Err(ReadError::Eof),
                Ok(n) => self
                    .frames
                    .push(&chunk[..n.min(CHUNK)])
                    .map_err(|e| ReadError::Garbage(e.to_string()))?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(ReadError::Timeout);
                }
                Err(e) => return Err(ReadError::Io(e)),
            }
        }
    }

    /// The greeting: ours, this `PROTO`, this instance.
    pub(super) fn greeting(&mut self, inst: &Instance, by: Mono) -> Result<Greeting, ClientError> {
        match self.read(Some(by)) {
            Ok(Message::Hello(g)) if g.proto != PROTO => {
                Err(ClientError::Incompatible { proto: g.proto })
            }
            Ok(Message::Hello(g)) if g.instance == inst.name() => Ok(g),
            // The other instance's helper does not match this client either.
            Ok(Message::Hello(g)) => Err(ClientError::Incompatible { proto: g.proto }),
            // Anything else first, an old line-protocol helper included, is not ours.
            Ok(_) | Err(ReadError::Garbage(_)) => Err(ClientError::Incompatible { proto: 0 }),
            Err(e) => Err(read_error(e)),
        }
    }

    /// Sends one request.
    pub(super) fn send(&mut self, request: &Request) -> io::Result<()> {
        self.stream.write_all(&frame(request))
    }
}

/// `ENOENT`/`ECONNREFUSED`: with the PROD plist present the helper is installed but not running;
/// otherwise it is not installed. DEV has no plist.
pub(super) fn missing(inst: &Instance) -> ClientError {
    match &inst.kind {
        InstanceKind::Prod { plist, .. } if plist.exists() => ClientError::NotRunning,
        _ => ClientError::NotInstalled,
    }
}

pub(super) fn read_error(e: ReadError) -> ClientError {
    match e {
        ReadError::Timeout => ClientError::Timeout,
        ReadError::Eof => ClientError::Io("the helper closed the connection".to_owned()),
        ReadError::Garbage(why) => ClientError::Io(format!("the helper sent garbage: {why}")),
        ReadError::Io(e) => ClientError::Io(e.to_string()),
    }
}

/// A refusal as a client error: 7 is "not an administrator".
pub(super) fn refusal(code: u32, name: String) -> ClientError {
    if code == 7 {
        ClientError::NotAdmin
    } else {
        ClientError::Refused { code, name }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{ReadError, Session, now};
    use crate::client::ClientError;
    use crate::proto::{Greeting, MAX_FRAME, Message, PROTO, frame};
    use caffeinate2_sys::paths::Instance;

    fn dev() -> Instance {
        Instance::dev(std::path::Path::new("/nonexistent"))
    }

    fn greet(g: &Greeting) -> Vec<u8> {
        frame(&Message::Hello(g.clone()))
    }

    // An oversized frame header is refused at once, however much follows, not read until the
    // timeout.
    #[test]
    fn an_oversized_frame_is_refused_from_its_header() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut s = Session::new(ours);
        let big = u32::try_from(MAX_FRAME + 1).unwrap();
        theirs.write_all(&big.to_be_bytes()).unwrap();
        theirs.write_all(&[b'a'; 4096]).unwrap();
        let from = now();
        let got = s.read(Some(now() + Duration::from_secs(5)));
        assert!(matches!(got, Err(ReadError::Garbage(_))), "{got:?}");
        assert!(now().since(from) < Duration::from_secs(1));
    }

    // What a peer sent before it closed is still read, though macOS then refuses the read
    // timeout; after it, the close.
    #[test]
    fn what_a_closed_peer_sent_is_still_read() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let ours_greeting = Greeting::ours("dev");
        theirs.write_all(&greet(&ours_greeting)).unwrap();
        drop(theirs);
        let mut s = Session::new(ours);
        assert_eq!(
            s.greeting(&dev(), now() + Duration::from_secs(1)),
            Ok(ours_greeting)
        );
        assert!(matches!(
            s.read(Some(now() + Duration::from_secs(1))),
            Err(ReadError::Eof)
        ));
    }

    // The greeting decides: ours, this protocol, this instance; an old line-protocol helper is
    // not ours.
    #[test]
    fn greetings() {
        let inst = dev();
        let by = || now() + Duration::from_secs(1);
        let ours = Greeting::ours("dev");
        let cases: [(Vec<u8>, Result<Greeting, ClientError>); 4] = [
            (greet(&ours), Ok(ours.clone())),
            (
                greet(&Greeting {
                    proto: 9,
                    ..ours.clone()
                }),
                Err(ClientError::Incompatible { proto: 9 }),
            ),
            (
                greet(&Greeting::ours("prod")),
                Err(ClientError::Incompatible { proto: PROTO }),
            ),
            (
                b"CAFFEINATE2-HELPER 1 version=1.0.0 build=x instance=dev\n".to_vec(),
                Err(ClientError::Incompatible { proto: 0 }),
            ),
        ];
        for (bytes, want) in cases {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            theirs.write_all(&bytes).unwrap();
            assert_eq!(Session::new(ours).greeting(&inst, by()), want);
        }
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert!(matches!(
            Session::new(ours).greeting(&inst, by()),
            Err(ClientError::Io(_))
        ));
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let soon = now() + Duration::from_millis(50);
        assert_eq!(
            Session::new(ours).greeting(&inst, soon),
            Err(ClientError::Timeout)
        );
    }
}
