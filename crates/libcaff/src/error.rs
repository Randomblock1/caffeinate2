//! `Error` (operation, `ErrorKind`, `IoReturn`), `ErrorKind`, and `IoReturn`, IOKit's result code
//! as its own type, with the exact `Display` strings.

use std::fmt;

/// An IOKit result code (`IOReturn`, a `kern_return_t`). It is never an errno: IOKit's own
/// failures are `0xe0000000 | n` (`iokit_common_err(n)`, `IOKit/IOReturn.h`), and a Mach error
/// is a small positive number.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IoReturn(i32);

impl IoReturn {
    /// `kIOReturnSuccess`.
    pub const SUCCESS: IoReturn = IoReturn(0);
    /// `kIOReturnError`: general error.
    pub const ERROR: IoReturn = IoReturn::from_bits(0xe000_02bc);
    /// `kIOReturnNoMemory`.
    pub const NO_MEMORY: IoReturn = IoReturn::from_bits(0xe000_02bd);
    /// `kIOReturnNoResources`.
    pub const NO_RESOURCES: IoReturn = IoReturn::from_bits(0xe000_02be);
    /// `kIOReturnNotPrivileged`: the caller is not root.
    pub const NOT_PRIVILEGED: IoReturn = IoReturn::from_bits(0xe000_02c1);
    /// `kIOReturnBadArgument`.
    pub const BAD_ARGUMENT: IoReturn = IoReturn::from_bits(0xe000_02c2);
    /// `kIOReturnUnsupported`.
    pub const UNSUPPORTED: IoReturn = IoReturn::from_bits(0xe000_02c7);
    /// `kIOReturnNotReady`.
    pub const NOT_READY: IoReturn = IoReturn::from_bits(0xe000_02d8);
    /// `kIOReturnNotPermitted`.
    pub const NOT_PERMITTED: IoReturn = IoReturn::from_bits(0xe000_02e2);
    /// `kIOReturnNotFound`.
    pub const NOT_FOUND: IoReturn = IoReturn::from_bits(0xe000_02f0);

    /// The code as IOKit returns it (an `i32`, negative for IOKit's own errors).
    #[must_use]
    pub const fn new(raw: i32) -> IoReturn {
        IoReturn(raw)
    }

    /// The code from its bits, as `IOReturn.h` writes them (`0xe00002c2`).
    #[must_use]
    pub const fn from_bits(bits: u32) -> IoReturn {
        IoReturn(bits.cast_signed())
    }

    /// The raw `i32`.
    #[must_use]
    pub const fn raw(self) -> i32 {
        self.0
    }

    /// The bits, as `IOReturn.h` writes them and logs print them (`0x{:08x}`).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0.cast_unsigned()
    }

    /// Whether this is `kIOReturnSuccess`.
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.0 == 0
    }

    /// The symbolic name (`"kIOReturnBadArgument"`), or `"IOReturn"` for a code without one
    /// among this type's constants.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self.bits() {
            0 => "kIOReturnSuccess",
            0xe000_02bc => "kIOReturnError",
            0xe000_02bd => "kIOReturnNoMemory",
            0xe000_02be => "kIOReturnNoResources",
            0xe000_02c1 => "kIOReturnNotPrivileged",
            0xe000_02c2 => "kIOReturnBadArgument",
            0xe000_02c7 => "kIOReturnUnsupported",
            0xe000_02d8 => "kIOReturnNotReady",
            0xe000_02e2 => "kIOReturnNotPermitted",
            0xe000_02f0 => "kIOReturnNotFound",
            _ => "IOReturn",
        }
    }
}

impl fmt::Display for IoReturn {
    /// `kIOReturnBadArgument (0xe00002c2)`, `IOReturn (0x00000001)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:#010x})", self.name(), self.bits())
    }
}

impl fmt::Debug for IoReturn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IoReturn({self})")
    }
}

impl std::error::Error for IoReturn {}

/// A failed call: which IOKit function, and the `IOReturn` when there is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Error {
    op: &'static str,
    kind: ErrorKind,
    code: Option<IoReturn>,
}

/// Classification of an [`Error`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// `kIOReturnBadArgument` 0xe00002c2
    BadArgument,
    /// `kIOReturnNotFound` 0xe00002f0, or (code `None`) the registry entry does not exist
    NotFound,
    /// Code `None`: a value had an unexpected CF type
    UnexpectedType,
    /// Any other `IOReturn`, or (code `None`) a NULL result
    Other,
    /// Code `None`: a timeout that is NaN or infinite, refused before any IOKit call
    InvalidTimeout,
}

impl Error {
    /// An error carrying the `IOReturn` that `op` answered.
    pub(crate) const fn io_return(op: &'static str, code: IoReturn) -> Error {
        let kind = match code {
            IoReturn::BAD_ARGUMENT => ErrorKind::BadArgument,
            IoReturn::NOT_FOUND => ErrorKind::NotFound,
            _ => ErrorKind::Other,
        };
        Error {
            op,
            kind,
            code: Some(code),
        }
    }

    /// An error without an `IOReturn`.
    pub(crate) const fn without_code(op: &'static str, kind: ErrorKind) -> Error {
        Error {
            op,
            kind,
            code: None,
        }
    }

    /// The function that failed: `"IOPMAssertionCreateWithProperties"`, `"IOPMAssertionSetProperty"`,
    /// `"IOPMAssertionRelease"`, `"IOPMCopyAssertionsByProcess"` or
    /// `"IORegistryEntryCreateCFProperties(IOPMrootDomain)"`.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        self.op
    }

    /// The `IOReturn`, or `None` when the call returns none.
    #[must_use]
    pub const fn code(&self) -> Option<IoReturn> {
        self.code
    }

    /// The classification of this error.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let op = self.op;
        match (self.code, self.kind) {
            (Some(code), _) => write!(f, "{op}: {code}"),
            (None, ErrorKind::NotFound) => write!(f, "{op}: not found"),
            (None, ErrorKind::UnexpectedType) => write!(f, "{op}: unexpected value type"),
            (None, ErrorKind::InvalidTimeout) => write!(f, "{op}: timeout is NaN or infinite"),
            (None, ErrorKind::BadArgument | ErrorKind::Other) => write!(f, "{op}: no result"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.code
            .as_ref()
            .map(|c| c as &(dyn std::error::Error + 'static))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_return_names_and_bits() {
        assert_eq!(IoReturn::ERROR.name(), "kIOReturnError");
        assert_eq!(IoReturn::BAD_ARGUMENT.name(), "kIOReturnBadArgument");
        assert_eq!(IoReturn::NOT_READY.name(), "kIOReturnNotReady");
        assert_eq!(IoReturn::NOT_FOUND.name(), "kIOReturnNotFound");
        assert_eq!(IoReturn::from_bits(0xe000_02d6).name(), "IOReturn");
        assert_eq!(IoReturn::from_bits(1).name(), "IOReturn");
        assert_eq!(IoReturn::NOT_PRIVILEGED.bits(), 0xe000_02c1);
        assert_eq!(
            IoReturn::NOT_PRIVILEGED.raw(),
            0xe000_02c1_u32.cast_signed()
        );
        assert_eq!(IoReturn::new(-536_870_206), IoReturn::BAD_ARGUMENT);
        assert!(IoReturn::SUCCESS.is_success());
        assert_eq!(
            IoReturn::UNSUPPORTED.to_string(),
            "kIOReturnUnsupported (0xe00002c7)"
        );
        assert_eq!(
            format!("{:?}", IoReturn::new(1)),
            "IoReturn(IOReturn (0x00000001))"
        );
    }

    #[test]
    fn l7_display_with_code() {
        let e = Error::io_return("IOPMAssertionCreateWithProperties", IoReturn::BAD_ARGUMENT);
        assert_eq!(e.kind(), ErrorKind::BadArgument);
        assert_eq!(
            e.to_string(),
            "IOPMAssertionCreateWithProperties: kIOReturnBadArgument (0xe00002c2)"
        );

        let e = Error::io_return("IOPMAssertionRelease", IoReturn::NOT_FOUND);
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert_eq!(
            e.to_string(),
            "IOPMAssertionRelease: kIOReturnNotFound (0xe00002f0)"
        );

        let e = Error::io_return("IOPMAssertionSetProperty", IoReturn::NOT_PRIVILEGED);
        assert_eq!(e.kind(), ErrorKind::Other);
        assert_eq!(e.code(), Some(IoReturn::NOT_PRIVILEGED));
        assert_eq!(
            e.to_string(),
            "IOPMAssertionSetProperty: kIOReturnNotPrivileged (0xe00002c1)"
        );

        let e = Error::io_return("IOPMCopyAssertionsByProcess", IoReturn::new(1));
        assert_eq!(
            e.to_string(),
            "IOPMCopyAssertionsByProcess: IOReturn (0x00000001)"
        );
        assert!(std::error::Error::source(&e).is_some());
    }

    #[test]
    fn l7_display_without_code() {
        let op = "IORegistryEntryCreateCFProperties(IOPMrootDomain)";
        let e = Error::without_code(op, ErrorKind::NotFound);
        assert_eq!(e.code(), None);
        assert_eq!(e.operation(), op);
        assert_eq!(e.to_string(), format!("{op}: not found"));
        assert_eq!(
            Error::without_code(op, ErrorKind::UnexpectedType).to_string(),
            format!("{op}: unexpected value type")
        );
        assert_eq!(
            Error::without_code(op, ErrorKind::Other).to_string(),
            format!("{op}: no result")
        );
    }
}
