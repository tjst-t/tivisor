//! The packets of which a message consists (3.1). **The header must never change**, not even with
//! another version of the messages: it is needed to tell that the versions do not fit.

/// The most bytes of a message in one packet.
pub const MAX_CONTENT: usize = 32 << 10;
pub(super) const HEADER_LEN: usize = 24;
pub(super) const MAX_PACKET: usize = HEADER_LEN + MAX_CONTENT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    kind: u16,
    /// The length of the whole message, without any header.
    total: u32,
    /// Which request it is or belongs to.
    number: u64,
    /// Where the content of this packet is in the message.
    position: u32,
    /// The length of this content.
    len: u32,
}

impl Header {
    fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut bytes = [0; HEADER_LEN];
        bytes[..2].copy_from_slice(&self.kind.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.total.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.number.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.position.to_le_bytes());
        bytes[20..].copy_from_slice(&self.len.to_le_bytes());
        bytes
    }

    /// Returns the content too. Whatever this accepts is a possible part of a message with `total`
    /// bytes.
    fn parse(packet: &[u8]) -> Result<(Self, &[u8]), &'static str> {
        let too_short = "a packet is shorter than its header";
        let (header, content) = packet.split_first_chunk::<HEADER_LEN>().ok_or(too_short)?;
        let u32_at = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|i| header[at + i]));
        let header = Self {
            kind: u16::from_le_bytes([header[0], header[1]]),
            total: u32_at(4),
            number: u64::from(u32_at(8)) | u64::from(u32_at(12)) << 32,
            position: u32_at(16),
            len: u32_at(20),
        };
        if packet[2..4] != [0, 0] {
            return Err("a part of the header that must be zero is not");
        }
        if header.len as usize != content.len() {
            return Err("a packet does not have the length in its header");
        }
        // Nobody can waste time with many small packets. This also refuses an empty packet, except in
        // an empty message, and one that is outside of its message.
        let left = header.total.checked_sub(header.position);
        let left = left.ok_or("a packet is behind the end of its message")?;
        if left == 0 && header.total != 0 {
            return Err("a packet is behind the end of its message");
        }
        if content.len() != MAX_CONTENT.min(left as usize) {
            return Err("a message is not divided into the largest packets");
        }
        Ok((header, content))
    }
}

/// A whole message, whose content was not looked at yet.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Message {
    pub(super) kind: u16,
    pub(super) number: u64,
    pub(super) content: Vec<u8>,
}

/// Puts messages together from their packets.
#[derive(Debug, Default)]
pub(super) struct Incoming {
    /// The header of the last packet, and all content until now.
    begun: Option<(Header, Vec<u8>)>,
}

impl Incoming {
    /// Whether there is a part of a message.
    pub(super) fn has_begun(&self) -> bool {
        self.begun.is_some()
    }

    /// Adds the next packet. `check` gets the kind, the number and the length of a new message, before
    /// there is memory for it.
    pub(super) fn add(
        &mut self,
        packet: &[u8],
        check: impl FnOnce(u16, u64, usize) -> Result<(), &'static str>,
    ) -> Result<Option<Message>, &'static str> {
        let (header, content) = Header::parse(packet)?;
        let mut all = match self.begun.take() {
            None => {
                if header.position != 0 {
                    return Err("a message does not begin at its beginning");
                }
                check(header.kind, header.number, header.total as usize)?;
                Vec::with_capacity(header.total as usize)
            }
            Some((last, all)) => {
                let expected = Header {
                    position: last.position + last.len,
                    len: header.len,
                    ..last
                };
                if header != expected {
                    return Err("a packet does not continue its message");
                }
                all
            }
        };
        all.extend_from_slice(content);
        if all.len() == header.total as usize {
            return Ok(Some(Message {
                kind: header.kind,
                number: header.number,
                content: all,
            }));
        }
        self.begun = Some((header, all));
        Ok(None)
    }
}

/// A message that is not sent completely.
#[derive(Debug)]
pub(super) struct Outgoing {
    message: Message,
    sent: usize,
    is_done: bool,
}

impl Outgoing {
    /// The messages are far shorter than what a `u32` can tell.
    pub(super) fn new(message: Message) -> Self {
        Self {
            message,
            sent: 0,
            is_done: false,
        }
    }

    /// Gives the packets to `send`, until it returns false.
    pub(super) fn send<E>(
        &mut self,
        mut send: impl FnMut(&[u8]) -> Result<bool, E>,
    ) -> Result<bool, E> {
        while !self.is_done {
            let Message {
                kind,
                number,
                content,
            } = &self.message;
            let left = &content[self.sent..];
            let part = &left[..left.len().min(MAX_CONTENT)];
            let header = Header {
                kind: *kind,
                total: content.len() as u32,
                number: *number,
                position: self.sent as u32,
                len: part.len() as u32,
            };
            if !send(&[&header.to_bytes(), part].concat())? {
                return Ok(false);
            }
            self.sent += part.len();
            self.is_done = self.sent == content.len();
        }
        Ok(true)
    }
}

impl Outgoing {
    /// Whether nothing is left.
    pub(super) fn is_sent(&self) -> bool {
        self.is_done
    }
}
