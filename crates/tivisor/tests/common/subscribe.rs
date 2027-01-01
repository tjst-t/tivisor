//! Connecting to the API of a VM whose start the test does not control, and getting its events.

#![allow(dead_code, reason = "no test file uses everything")]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

/// Whether the process accepts connections. The file of the socket is no sign of that: it exists from
/// `bind` on, and connections are refused until `listen` (#416).
pub fn is_listening(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// Gets all events from now on as JSON, and ends after the last one. The process must accept
/// connections already.
///
/// `tivisor events` does not tell when it has subscribed, so a test would have to guess how long that
/// takes. This returns after the first reply, which comes at once.
#[track_caller]
pub fn subscribe(socket: &Path) -> UnixStream {
    let mut client = UnixStream::connect(socket).unwrap();
    let request = "{\"method\":\"io.github.tjst-t.tivisor.vm0.Subscribe\",\"more\":true}\0";
    client.write_all(request.as_bytes()).unwrap();
    // One byte at a time, so that nothing of the next reply is taken away.
    let mut reply = Vec::new();
    let mut byte = [0];
    loop {
        client.read_exact(&mut byte).unwrap();
        if byte == [0] {
            break;
        }
        reply.push(byte[0]);
    }
    let reply = String::from_utf8(reply).unwrap();
    assert!(reply.contains(r#""continues":true"#), "{reply}");
    client
}
