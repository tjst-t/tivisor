//! The header before each frame (S-N2). The guest and the tap use the same one.

/// Its length. Drivers of virtio 1.x always have the number of buffers at the end.
pub(super) const HEADER_LEN: usize = 12;
/// Where the number of buffers is.
pub(super) const BUFFERS: usize = 10;

/// An Ethernet header.
const MIN_FRAME: usize = 14;
/// An Ethernet header with a VLAN tag.
pub(super) const LINK_HEADER: usize = 18;
/// The longest IP packet with its Ethernet header.
pub(super) const MAX_FRAME: usize = 65535 + LINK_HEADER;

pub(in super::super) type Header = [u8; HEADER_LEN];

/// Flags of the header.
const NEEDS_CHECKSUM: u8 = 1;
const CHECKSUM_IS_VALID: u8 = 2;

/// How a frame has to be divided.
const WHOLE: u8 = 0;
const TCP4: u8 = 1;
const TCP6: u8 = 4;

/// The most segments of a frame from the guest. The host creates all of them at once in the call
/// that takes the frame. Meanwhile, the other queues of the device wait, and whoever stops it. The
/// specification has no limit.
///
/// A limit for the length of a segment would drop frames of correct guests: Linux sends segments
/// of 36 bytes to a peer that wants small ones. The longest frame with those is allowed here.
pub(super) const MAX_SEGMENTS: usize = 2048;

/// What the sender of a frame may leave to the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in super::super) struct Offloads {
    /// Calculating the checksum.
    pub(in super::super) checksum: bool,
    /// Dividing large TCP segments, for IPv4 and for IPv6.
    pub(in super::super) tcp4: bool,
    pub(in super::super) tcp6: bool,
}

impl Offloads {
    pub(in super::super) const ALL: Self = Self {
        checksum: true,
        tcp4: true,
        tcp6: true,
    };

    /// A segment that is divided needs new checksums (virtio 1.3, 5.1.3.1).
    pub(super) fn is_possible(self) -> bool {
        self.checksum || !(self.tcp4 || self.tcp6)
    }

    /// What both allow.
    pub(super) fn common(self, other: Self) -> Self {
        Self {
            checksum: self.checksum && other.checksum,
            tcp4: self.tcp4 && other.tcp4,
            tcp6: self.tcp6 && other.tcp6,
        }
    }

    pub(super) fn has_large_frames(self) -> bool {
        self.tcp4 || self.tcp6
    }
}

/// Checks a header. Returns a new one with nothing but what was checked, or `None` if the frame
/// has to be dropped. `len` is the length of the frame without the header.
///
/// Flags that the specification does not define are removed, but are no reason to drop the
/// frame.
fn check(header: &Header, len: usize, allowed: Offloads) -> Option<Header> {
    let field = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    if !(MIN_FRAME..=MAX_FRAME).contains(&len) {
        return None;
    }
    let mut checked = [0; HEADER_LEN];
    let mut set = |at: usize, value: u16| {
        checked[at..at + 2].copy_from_slice(&value.to_le_bytes());
    };
    let needs_checksum = header[0] & NEEDS_CHECKSUM != 0;
    if needs_checksum {
        let (start, offset) = (field(6), field(8));
        // The checksum itself has 2 bytes.
        if !allowed.checksum || usize::from(start) + usize::from(offset) + 2 > len {
            return None;
        }
        set(6, start);
        set(8, offset);
    }
    let segments = header[1];
    if segments != WHOLE {
        let is_allowed = match segments {
            TCP4 => allowed.tcp4,
            TCP6 => allowed.tcp6,
            _ => false,
        };
        let segment_len = field(4);
        // No IP packet has room for a TCP segment of the longest value.
        if !is_allowed || !needs_checksum || matches!(segment_len, 0 | u16::MAX) {
            return None;
        }
        // Only a hint, and not longer than the frame.
        let headers_len = field(2).min(len.try_into().unwrap_or(u16::MAX));
        set(2, headers_len);
        set(4, segment_len);
        checked[1] = segments;
    }
    if needs_checksum {
        checked[0] = NEEDS_CHECKSUM;
    }
    Some(checked)
}

/// As [`check`], for a frame that comes from the guest.
///
/// Frames for the guest have no limit for the segments. The host puts short ones together that
/// it has received, and it does nothing more with them.
///
/// Also returns the number of segments.
pub(super) fn check_sent(
    header: &Header,
    len: usize,
    allowed: Offloads,
) -> Option<(Header, usize)> {
    let checked = check(header, len, allowed)?;
    let segments = if is_large(&checked) {
        // A bit too many, because the headers of the frame are not divided. How long they are is
        // only known from the frame, which the guest can change.
        len.div_ceil(u16::from_le_bytes([checked[4], checked[5]]).into())
    } else {
        1
    };
    (segments <= MAX_SEGMENTS).then_some((checked, segments))
}

/// As [`check`], for a frame that goes to the guest.
pub(in super::super) fn check_received(
    header: &Header,
    len: usize,
    allowed: Offloads,
) -> Option<Header> {
    let mut checked = check(header, len, allowed)?;
    if allowed.checksum {
        checked[0] |= header[0] & CHECKSUM_IS_VALID;
    }
    Some(checked)
}

/// Whether the frame has to be divided before it is sent over a network.
pub(in super::super) fn is_large(header: &Header) -> bool {
    header[1] != WHOLE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtqueue::Random;

    const NOTHING: Offloads = Offloads {
        checksum: false,
        tcp4: false,
        tcp6: false,
    };
    const CHECKSUM: Offloads = Offloads {
        checksum: true,
        ..NOTHING
    };

    #[derive(Clone, Copy, Default)]
    struct Fields {
        flags: u8,
        segments: u8,
        headers_len: u16,
        segment_len: u16,
        start: u16,
        offset: u16,
        buffers: u16,
    }

    fn header(fields: Fields) -> Header {
        let mut header = [0; HEADER_LEN];
        header[0] = fields.flags;
        header[1] = fields.segments;
        for (at, value) in [
            (2, fields.headers_len),
            (4, fields.segment_len),
            (6, fields.start),
            (8, fields.offset),
            (10, fields.buffers),
        ] {
            header[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        header
    }

    /// A TCP segment for IPv4 that has to be divided.
    const LARGE: Fields = Fields {
        flags: 1,
        segments: 1,
        headers_len: 54,
        segment_len: 1448,
        start: 34,
        offset: 16,
        buffers: 0,
    };

    #[test]
    fn the_length_of_a_frame_has_limits() {
        for (len, expected) in [
            (0, false),
            (13, false),
            (14, true),
            (65553, true),
            (65554, false),
            (usize::MAX, false),
        ] {
            let result = check(&[0; 12], len, Offloads::ALL);
            assert_eq!(result.is_some(), expected, "{len}");
        }
    }

    #[test]
    fn a_checksum_must_be_negotiated_and_inside_the_frame() {
        let fields = Fields {
            flags: 1,
            start: 34,
            offset: 16,
            ..Fields::default()
        };
        let valid = header(fields);
        assert_eq!(check(&valid, 60, CHECKSUM), Some(valid));
        assert_eq!(check(&valid, 60, NOTHING), None);
        assert_eq!(check(&valid, 52, CHECKSUM), Some(valid));
        assert_eq!(check(&valid, 51, CHECKSUM), None);
        // The sum does not wrap.
        let far = Fields {
            start: 0xffff,
            offset: 0xffff,
            ..fields
        };
        assert_eq!(check(&header(far), 60, CHECKSUM), None);
        // Without the flag, the positions have no meaning.
        let unused = Fields { flags: 0, ..far };
        assert_eq!(check(&header(unused), 60, NOTHING), Some([0; 12]));
    }

    #[test]
    fn a_large_segment_must_be_negotiated_and_complete() {
        let large = header(LARGE);
        let for_ipv6 = header(Fields {
            segments: 4,
            ..LARGE
        });
        let only = |tcp4, tcp6| Offloads {
            tcp4,
            tcp6,
            ..CHECKSUM
        };
        assert_eq!(check(&large, 3000, only(true, false)), Some(large));
        assert_eq!(check(&large, 3000, only(false, true)), None);
        assert_eq!(check(&for_ipv6, 3000, only(false, true)), Some(for_ipv6));
        assert_eq!(check(&for_ipv6, 3000, only(true, false)), None);
        for wrong in [
            // UDP, the new form of it, congestion notification, and an unknown value.
            Fields {
                segments: 3,
                ..LARGE
            },
            Fields {
                segments: 5,
                ..LARGE
            },
            Fields {
                segments: 0x81,
                ..LARGE
            },
            Fields {
                segments: 2,
                ..LARGE
            },
            Fields { flags: 0, ..LARGE },
            Fields {
                segment_len: 0,
                ..LARGE
            },
            Fields {
                segment_len: 0xffff,
                ..LARGE
            },
        ] {
            assert_eq!(check(&header(wrong), 3000, Offloads::ALL), None);
        }
        let long_hint = Fields {
            headers_len: 0xffff,
            ..LARGE
        };
        let limited = Fields {
            headers_len: 3000,
            ..LARGE
        };
        let result = check(&header(long_hint), 3000, Offloads::ALL);
        assert_eq!(result, Some(header(limited)));
    }

    /// Each segment costs the host time.
    #[test]
    fn a_frame_from_the_guest_has_a_limit_for_its_segments() {
        for (len, segment_len, expected) in [
            (2048, 1, true),
            (2049, 1, false),
            (65_536, 32, true),
            (65_537, 32, false),
            // The smallest segments that Linux was seen to send.
            (MAX_FRAME, 36, true),
            (MAX_FRAME, 1, false),
            (MAX_FRAME, 0xfffe, true),
        ] {
            let frame = header(Fields {
                segment_len,
                ..LARGE
            });
            let sent = check_sent(&frame, len, Offloads::ALL);
            let segments = len.div_ceil(segment_len.into());
            let expected = expected.then_some((frame, segments));
            assert_eq!(sent, expected, "{len} {segment_len}");
            // The host can have received such segments, and they are no work for it.
            assert_eq!(check_received(&frame, len, Offloads::ALL), Some(frame));
        }
        // Without segments, the value means nothing.
        let whole = [0; HEADER_LEN];
        let sent = check_sent(&whole, MAX_FRAME, Offloads::ALL);
        assert_eq!(sent, Some((whole, 1)));
    }

    #[test]
    fn nothing_that_was_not_checked_remains() {
        let all = Fields {
            flags: 0xfe,
            segments: 0,
            headers_len: 1,
            segment_len: 2,
            start: 3,
            offset: 4,
            buffers: 5,
        };
        assert_eq!(check(&header(all), 60, Offloads::ALL), Some([0; 12]));
        // The guest learns that the host has checked the checksum, if it understands that.
        let mut valid = [0; 12];
        assert_eq!(check_received(&header(all), 60, NOTHING), Some(valid));
        valid[0] = 2;
        assert_eq!(check_received(&header(all), 60, CHECKSUM), Some(valid));
    }

    #[test]
    fn random_headers_keep_the_rules() {
        let mut random = Random(33);
        let mut accepted = [0; 2];
        for _ in 0..200_000 {
            let mut bytes = [0; HEADER_LEN];
            let value = u128::from(random.next()) << 64 | u128::from(random.next());
            bytes.copy_from_slice(&value.to_le_bytes()[..HEADER_LEN]);
            if random.one_in(2) {
                bytes[0] &= 3;
                bytes[1] &= 7;
                (bytes[7], bytes[9]) = (0, 0);
            }
            let len = random.within(0..70_000) as usize;
            let allowed = Offloads {
                checksum: random.one_in(2),
                tcp4: random.one_in(2),
                tcp6: random.one_in(2),
            };
            let Some(result) = check(&bytes, len, allowed) else {
                continue;
            };
            accepted[usize::from(is_large(&result))] += 1;
            let field = |at: usize| usize::from(u16::from_le_bytes([result[at], result[at + 1]]));
            assert!((MIN_FRAME..=MAX_FRAME).contains(&len));
            assert!(result[0] <= 1);
            if result[0] == 1 {
                assert!(allowed.checksum && field(6) + field(8) + 2 <= len);
            } else {
                assert_eq!(result, [0; HEADER_LEN]);
            }
            match result[1] {
                0 => assert_eq!((field(2), field(4)), (0, 0)),
                1 => assert!(allowed.tcp4),
                4 => assert!(allowed.tcp6),
                other => panic!("{other}"),
            }
            if result[1] != 0 {
                assert!(result[0] == 1 && field(4) != 0 && field(2) <= len);
            }
            assert_eq!(field(BUFFERS), 0);
            // Nothing changes the second time.
            assert_eq!(check(&result, len, allowed), Some(result));
        }
        assert!(accepted.iter().all(|&count| count > 100), "{accepted:?}");
    }
}
