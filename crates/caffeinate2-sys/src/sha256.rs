//! SHA-256 through libSystem's CommonCrypto, for the install and verify paths: the installer and
//! `caff helper install` compare whole binaries. Day-to-day staleness checks compare the helper's
//! compile-time build id instead (`caffeinate2_ipc::proto::BUILD_ID`), with no hashing.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use std::ffi::c_void;
use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

#[link(name = "System")]
unsafe extern "C" {
    // `CommonCrypto/CommonDigest.h`: hashes `len` bytes at `data` into the 32 bytes at `md`
    // and returns `md`. `CC_LONG` is `uint32_t`.
    fn CC_SHA256(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
    // The streaming form: `CC_SHA256_Init` readies `c`, `CC_SHA256_Update` hashes `len` more bytes
    // at `data`, `CC_SHA256_Final` writes the 32-byte digest to `md`. Each returns 1.
    fn CC_SHA256_Init(c: *mut Sha256Ctx) -> i32;
    fn CC_SHA256_Update(c: *mut Sha256Ctx, data: *const c_void, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, c: *mut Sha256Ctx) -> i32;
}

/// `CC_SHA256_CTX` (`CommonDigest.h`): `CC_LONG count[2]; CC_LONG hash[8]; CC_LONG wbuf[16];`.
#[repr(C)]
struct Sha256Ctx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

/// Bytes read per `CC_SHA256_Update`.
const CHUNK: usize = 64 * 1024;

/// The SHA-256 digest of `data`.
///
/// # Errors
/// `InvalidInput` for more than `u32::MAX` bytes, the most one `CC_SHA256` call takes.
pub fn sha256(data: &[u8]) -> io::Result<[u8; 32]> {
    let len =
        u32::try_from(data.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut md = [0u8; 32];
    // SAFETY:
    // Operation: `CC_SHA256(data, len, md)` (`CommonDigest.h`).
    // Contract: `data` must be valid for reads of `len` bytes and `md` valid for writes of
    // `CC_SHA256_DIGEST_LENGTH` (32) bytes; the function only reads `data` and writes `md`.
    // Evidence: TYPE FACT: `data` is a live `&[u8]` of `data.len()` = `len` bytes (checked to fit
    // `u32` above); its pointer is non-null even when empty. LOCAL FACT: `md` is a live local
    // `[u8; 32]` not referred to elsewhere during the call.
    unsafe { CC_SHA256(data.as_ptr().cast::<c_void>(), len, md.as_mut_ptr()) };
    Ok(md)
}

/// Lowercase hex, the greeting's `build=` form.
#[must_use]
pub fn hex(digest: &[u8; 32]) -> String {
    digest.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The SHA-256 of a file's bytes, in lowercase hex, read in 64 KiB pieces so a binary is never held
/// in memory whole.
///
/// # Errors
/// Opening or reading the file.
pub fn file_hex(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut ctx = Sha256Ctx {
        count: [0; 2],
        hash: [0; 8],
        wbuf: [0; 16],
    };
    // SAFETY:
    // Operation: `CC_SHA256_Init(c)` (`CommonDigest.h`).
    // Contract: `c` must point to a writable `CC_SHA256_CTX`.
    // Evidence: LOCAL FACT: `&raw mut ctx` points to the live local `ctx`, laid out as
    // `CC_SHA256_CTX` (`repr(C)`, the same three `uint32_t` arrays).
    unsafe { CC_SHA256_Init(&raw mut ctx) };
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n.min(CHUNK),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        // `n` is at most 64 KiB, so it fits `CC_LONG`.
        let len = u32::try_from(n).unwrap_or(0);
        // SAFETY:
        // Operation: `CC_SHA256_Update(c, data, len)` (`CommonDigest.h`).
        // Contract: `c` must be an initialized context; `data` must be valid for reads of `len`
        // bytes.
        // Evidence: LOCAL FACT: `ctx` was initialized by `CC_SHA256_Init` above; `buf` is a live
        // `Vec` of `CHUNK` bytes and `len = n <= CHUNK`.
        unsafe { CC_SHA256_Update(&raw mut ctx, buf.as_ptr().cast::<c_void>(), len) };
    }
    let mut md = [0u8; 32];
    // SAFETY:
    // Operation: `CC_SHA256_Final(md, c)` (`CommonDigest.h`).
    // Contract: `md` must be valid for writes of 32 bytes; `c` an initialized context.
    // Evidence: LOCAL FACT: `md` is a live local `[u8; 32]`; `ctx` was initialized above.
    unsafe { CC_SHA256_Final(md.as_mut_ptr(), &raw mut ctx) };
    Ok(hex(&md))
}

#[cfg(test)]
mod tests {
    use super::{file_hex, hex, sha256};

    #[test]
    fn known_digests() {
        assert_eq!(
            hex(&sha256(b"").unwrap()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc").unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    // The streamed digest of a file over several chunks equals the one-shot digest.
    #[test]
    fn a_file_is_hashed_in_pieces() {
        let dir = std::env::temp_dir().join(format!("c2-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(file_hex(&path).unwrap(), hex(&sha256(&bytes).unwrap()));
        std::fs::write(&path, b"").unwrap();
        assert_eq!(file_hex(&path).unwrap(), hex(&sha256(b"").unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
