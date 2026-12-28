//! Random names.

use std::io;

/// Returns bytes that nobody has got before.
pub fn id() -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    loop {
        // SAFETY: the kernel writes at most `id.len()` bytes to `id`.
        let len = unsafe { libc::getrandom(id.as_mut_ptr().cast(), id.len(), 0) };
        // So few bytes are never only a part of the request.
        if usize::try_from(len) == Ok(id.len()) {
            return Ok(id);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
