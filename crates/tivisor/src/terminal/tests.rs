//! The rest is in `tests/terminal.rs`, because it needs a process that has a terminal.

use std::thread;

use super::*;

const LONG: Duration = Duration::from_secs(300);

/// Both sides of a terminal that passes on everything as it is.
fn terminal() -> (File, File) {
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: the first two pointers are valid, and the others may be null. Both descriptors are
    // new and have no other owner.
    let (ours, theirs) = unsafe {
        let null = ptr::null_mut();
        let result = libc::openpty(
            &mut ours,
            &mut theirs,
            null,
            ptr::null_mut(),
            ptr::null_mut(),
        );
        assert_eq!(result, 0);
        (File::from_raw_fd(ours), File::from_raw_fd(theirs))
    };
    let mut settings = read_settings(&theirs).unwrap();
    // SAFETY: the pointer is valid, and the other call has no memory operand.
    unsafe {
        libc::cfmakeraw(&mut settings);
        libc::fcntl(theirs.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
    }
    write_settings(&theirs, &settings).unwrap();
    (ours, theirs)
}

#[test]
fn a_long_input_is_dropped_to_its_end() {
    let (mut ours, theirs) = terminal();
    // The terminal cannot keep all of this, so this ends only if somebody reads it.
    let writer = thread::spawn(move || ours.write_all(&[b'x'; 100_000]).unwrap());
    // It returns because the other side is gone.
    let start = Instant::now();
    discard(&theirs, LONG, LONG);
    assert!(start.elapsed() < LONG);
    writer.join().unwrap();
    let error = read(&theirs, &mut [0]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
}

#[test]
fn dropping_the_input_ends_after_a_gap_or_a_time() {
    let (ours, theirs) = terminal();
    let start = Instant::now();
    discard(&theirs, Duration::from_millis(20), LONG);
    assert!(start.elapsed() >= Duration::from_millis(20));

    // Somebody who never stops.
    let writer = thread::spawn(move || while (&ours).write_all(&[b'x'; 1000]).is_ok() {});
    discard(&theirs, LONG, Duration::from_millis(20));
    assert!(start.elapsed() < LONG);
    // Frees the writer. A write without another side does not fail, but a full one waits.
    drop(theirs);
    drop(writer);
}
