//! Frames from the guest (S-N3).

use std::io;

use super::header::{self, HEADER_LEN, Offloads};
use super::tap::{Tap, range};
use super::{Counters, MAX_RANGES};
use crate::virtio::{Batch, Fault, Queue, Turn};
use crate::virtqueue::{Request, Taken, Written};

/// The most segments of all frames in one turn. With more of them, the other queues of the device
/// and whoever stops it would wait too long. A whole batch of the longest frames with segments of 1448 bytes has fewer.
const TURN_SEGMENTS: usize = 2 * header::MAX_SEGMENTS;

/// What became of a frame.
enum Outcome {
    Sent,
    Dropped,
    /// It would exceed [`TURN_SEGMENTS`].
    Later,
    /// The tap has no room now.
    Full,
}

/// The state of the transmit queue.
#[derive(Default)]
pub(super) struct Sender {
    /// The frame that waits for room in the tap, or for the next turn.
    held: Option<Request>,
}

impl Sender {
    pub(super) fn reset(&mut self) {
        self.held = None;
    }

    pub(super) fn stop(&mut self, queue: &mut Queue) -> Result<(), Fault> {
        if let Some(request) = self.held.take() {
            queue.put_back(request)?;
        }
        Ok(())
    }

    /// Sends frames until there are no more or the tap is full. Without a tap, all of them are
    /// dropped, because the link is down.
    pub(super) fn process(
        &mut self,
        queue: &mut Queue,
        batch: &mut Batch,
        tap: Option<&dyn Tap>,
        offloads: Offloads,
        counters: &Counters,
    ) -> Result<Turn, Fault> {
        // How many segments the host can still create in this turn.
        let mut segments = TURN_SEGMENTS;
        loop {
            queue.pause_notifications();
            loop {
                let request = match self.held.take() {
                    Some(request) => request,
                    None => match queue.take(batch)? {
                        Taken::Request(request) => request,
                        Taken::TooLong(request) => {
                            counters.dropped_sent.add();
                            queue.complete([request.finish(Written::Ranges(&[]), 0)])?;
                            continue;
                        }
                        Taken::Empty => break,
                        Taken::BatchLimit => return Ok(Turn::Again),
                        Taken::DataLimit | Taken::Stopped => return Ok(Turn::Finished),
                    },
                };
                let outcome = tap.map_or(Outcome::Dropped, |tap| {
                    send(&request, tap, offloads, &mut segments)
                });
                match outcome {
                    Outcome::Sent => counters.sent.add(),
                    Outcome::Dropped => counters.dropped_sent.add(),
                    Outcome::Later => {
                        self.held = Some(request);
                        return Ok(Turn::Again);
                    }
                    Outcome::Full => {
                        // The device thread runs the device again when there is room.
                        self.held = Some(request);
                        return Ok(Turn::Finished);
                    }
                }
                queue.complete([request.finish(Written::Ranges(&[]), 0)])?;
            }
            if !queue.resume_notifications()? {
                return Ok(Turn::Finished);
            }
        }
    }
}

/// Sends one frame. `left` is the number of segments that the host can still create. No error
/// stops the device: the next frame can be a better one.
fn send(request: &Request, tap: &dyn Tap, offloads: Offloads, left: &mut usize) -> Outcome {
    let mut header = [0; HEADER_LEN];
    let header_len = HEADER_LEN as u64;
    let len = request.readable_len().saturating_sub(header_len);
    // Copied once, because the guest can change it.
    if request.read(0, &mut header).is_none() {
        return Outcome::Dropped;
    }
    // The queue returns no longer requests to the device.
    let checked = usize::try_from(len).ok();
    let checked = checked.and_then(|len| header::check_sent(&header, len, offloads));
    let Some((mut header, segments)) = checked else {
        return Outcome::Dropped;
    };
    if segments > *left {
        return Outcome::Later;
    }
    let Some(frame) = request.kernel_reads(header_len, len, MAX_RANGES - 1) else {
        return Outcome::Dropped;
    };
    // With more ranges than one call can take, only a part of the frame would be sent.
    if frame.len() != len {
        return Outcome::Dropped;
    }
    let mut ranges = Vec::with_capacity(frame.ranges().len() + 1);
    ranges.push(range(&mut header));
    ranges.extend_from_slice(frame.ranges());
    // SAFETY: the ranges are a local variable and RAM of the request, which both exist until
    // this returns.
    let result = unsafe { tap.send(&ranges) };
    // Also if it fails, because the host can have divided the frame before that.
    *left -= segments;
    match result {
        Ok(_) => Outcome::Sent,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Outcome::Full,
        Err(_) => Outcome::Dropped,
    }
}
