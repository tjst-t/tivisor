//! The few parts of AML that the DSDT needs, encoded as in chapters 6.4 and 20 of the
//! ACPI specification.

use crate::range_map::AddressRange;

/// A scope or a device contains other definitions.
fn block(op: &[u8], start: &[u8], content: &[Vec<u8>]) -> Vec<u8> {
    let content = [start, &content.concat()].concat();
    [op, &length(content.len()), &content].concat()
}

/// Encodes the length of what follows. The length itself is included in the number.
fn length(content: usize) -> Vec<u8> {
    if content + 1 < 1 << 6 {
        return vec![content as u8 + 1];
    }
    // The first byte has the number of bytes after it and the lowest 4 bits.
    let more = (1..=3)
        .find(|more| content + 1 + more < 1 << (4 + 8 * more))
        .expect("a DSDT is smaller than 256 MiB");
    let total = content + 1 + more;
    let mut bytes = vec![(more << 6 | total & 0xf) as u8];
    bytes.extend(&(total >> 4).to_le_bytes()[..more]);
    bytes
}

/// `Scope (\name) {content}`.
pub(crate) fn scope(name: &[u8; 4], content: &[Vec<u8>]) -> Vec<u8> {
    block(&[0x10], &[b"\\", &name[..]].concat(), content)
}

/// `Device (name) {content}`.
pub(crate) fn device(name: &[u8; 4], content: &[Vec<u8>]) -> Vec<u8> {
    block(&[0x5b, 0x82], name, content)
}

/// `Name (name, value)`.
pub(crate) fn name(name: &[u8; 4], value: &[u8]) -> Vec<u8> {
    [&[0x08], &name[..], value].concat()
}

/// `Package () {elements}`.
pub(crate) fn package<const N: usize>(elements: [Vec<u8>; N]) -> Vec<u8> {
    const { assert!(N <= 255) };
    block(&[0x12], &[N as u8], &elements)
}

/// An integer in its shortest form.
pub(crate) fn integer(value: u64) -> Vec<u8> {
    let (prefix, len) = match value {
        0 | 1 => return vec![value as u8],
        2..=0xff => (0x0a, 1),
        0x100..=0xffff => (0x0b, 2),
        0x1_0000..=0xffff_ffff => (0x0c, 4),
        _ => (0x0e, 8),
    };
    [&[prefix], &value.to_le_bytes()[..len]].concat()
}

/// A string without special characters.
pub(crate) fn string(text: &str) -> Vec<u8> {
    debug_assert!(text.bytes().all(|b| (0x20..0x7f).contains(&b)));
    [&[0x0d], text.as_bytes(), &[0]].concat()
}

/// `Method (name, 0, NotSerialized) {content}`.
pub(crate) fn method(name: &[u8; 4], content: &[Vec<u8>]) -> Vec<u8> {
    Method::new(name).with(content)
}

/// `Method (name, args, serialized) {content}`.
pub(crate) struct Method {
    name: [u8; 4],
    flags: u8,
}

impl Method {
    pub(crate) fn new(name: &[u8; 4]) -> Self {
        let (name, flags) = (*name, 0);
        Self { name, flags }
    }

    /// It gets this many values, at most 7.
    pub(crate) fn args(self, count: u8) -> Self {
        debug_assert!(count <= 7);
        let flags = self.flags | count;
        Self { flags, ..self }
    }

    /// Only one thread runs it at a time. A method that creates names needs this.
    pub(crate) fn serialized(self) -> Self {
        let flags = self.flags | 1 << 3;
        Self { flags, ..self }
    }

    pub(crate) fn with(&self, content: &[Vec<u8>]) -> Vec<u8> {
        let Self { name, flags } = self;
        block(&[0x14], &[&name[..], &[*flags]].concat(), content)
    }
}

// The values that a method gets.
pub(crate) const ARG0: &[u8] = &[0x68];
pub(crate) const ARG1: &[u8] = &[0x69];
pub(crate) const ARG3: &[u8] = &[0x6b];
// Variables of a method.
pub(crate) const LOCAL0: &[u8] = &[0x60];
pub(crate) const LOCAL1: &[u8] = &[0x61];

/// The name of an object. With one part, it is searched from the scope of the user up to the root. With
/// more, it begins at the root.
pub(crate) fn path(parts: &[&[u8; 4]]) -> Vec<u8> {
    let prefix: &[u8] = match parts.len() {
        1 => &[],
        2 => &[b'\\', 0x2e],
        count => &[b'\\', 0x2f, count as u8],
    };
    let parts = parts.iter().flat_map(|part| part.iter());
    prefix.iter().chain(parts).copied().collect()
}

/// `Notify (device, value)`.
pub(crate) fn notify(device: &[u8], value: u8) -> Vec<u8> {
    [&[0x86], device, &integer(value.into())].concat()
}

/// `OperationRegion (name, SystemIO, start, len)`.
pub(crate) fn io_region(name: &[u8; 4], start: u16, len: u8) -> Vec<u8> {
    let range = [integer(start.into()), integer(len.into())];
    [&[0x5b, 0x80], &name[..], &[1], &range.concat()].concat()
}

/// `Field (region, DWordAcc, NoLock, WriteAsZeros) {fields}`, each with 32 bits.
pub(crate) fn fields_of_32_bits(region: &[u8; 4], fields: &[&[u8; 4]]) -> Vec<u8> {
    const FLAGS: u8 = 3 | 2 << 5;
    // The number of bits has the same encoding as a length, but does not include itself.
    let fields = fields.iter().map(|name| [&name[..], &[0x40, 2]].concat());
    let fields: Vec<_> = fields.collect();
    block(&[0x5b, 0x81], &[&region[..], &[FLAGS]].concat(), &fields)
}

/// `If (condition) {content}`. The condition is true if it is not 0.
pub(crate) fn if_(condition: &[u8], content: &[Vec<u8>]) -> Vec<u8> {
    block(&[0xa0], condition, content)
}

/// `Else {content}`, right after an [`if_`].
pub(crate) fn else_(content: &[Vec<u8>]) -> Vec<u8> {
    block(&[0xa1], &[], content)
}

/// `And (a, b)`.
pub(crate) fn and(a: &[u8], b: &[u8]) -> Vec<u8> {
    const NO_TARGET: &[u8] = &[0];
    [&[0x7b], a, b, NO_TARGET].concat()
}

/// `Or (a, b, target)`.
pub(crate) fn or(a: &[u8], b: &[u8], target: &[u8]) -> Vec<u8> {
    [&[0x7d], a, b, target].concat()
}

/// `LEqual (a, b)`.
pub(crate) fn equal(a: &[u8], b: &[u8]) -> Vec<u8> {
    [&[0x93], a, b].concat()
}

/// `LLess (a, b)`.
pub(crate) fn less(a: &[u8], b: &[u8]) -> Vec<u8> {
    [&[0x95], a, b].concat()
}

/// `SizeOf (object)`.
pub(crate) fn size_of(object: &[u8]) -> Vec<u8> {
    [&[0x87], object].concat()
}

/// `Store (value, target)`.
pub(crate) fn store(value: &[u8], target: &[u8]) -> Vec<u8> {
    [&[0x70], value, target].concat()
}

/// `Return (value)`.
pub(crate) fn return_(value: &[u8]) -> Vec<u8> {
    [&[0xa4], value].concat()
}

/// `Buffer () {bytes}`.
pub(crate) fn buffer(bytes: &[u8]) -> Vec<u8> {
    block(&[0x11], &integer(bytes.len() as u64), &[bytes.to_vec()])
}

/// `CreateDWordField (buffer, offset, name)`.
pub(crate) fn dword_field(buffer: &[u8], offset: u64, name: &[u8; 4]) -> Vec<u8> {
    [&[0x8a], buffer, &integer(offset), name].concat()
}

/// `EisaId ("PNPxxxx")`. The number is the hexadecimal part.
pub(crate) fn pnp_id(number: u16) -> Vec<u8> {
    // Each letter has 5 bits, and the bytes are in the opposite order.
    const PNP: u32 = 16 << 10 | 14 << 5 | 16;
    integer((PNP << 16 | u32::from(number)).swap_bytes().into())
}

/// `ResourceTemplate () {resources}`.
pub(crate) fn resources(resources: &[Vec<u8>]) -> Vec<u8> {
    // The end tag has no checksum.
    buffer(&[&resources.concat()[..], &[0x79, 0]].concat())
}

/// `IO (Decode16, start, start, 1, len)`: ports that the device itself uses.
pub(crate) fn ports(start: u16, len: u8) -> Vec<u8> {
    let [low, high] = start.to_le_bytes();
    vec![0x47, 1, low, high, low, high, 1, len]
}

/// `Memory32Fixed (ReadWrite, start, len)`, or `QWordMemory` above 4 GiB: addresses that
/// the device itself uses.
pub(crate) fn fixed_memory(range: AddressRange) -> Vec<u8> {
    let (Ok(start), Ok(len)) = (u32::try_from(range.start()), u32::try_from(range.len())) else {
        return address_space(Window::Memory, range, FIXED | CONSUMER);
    };
    [
        &[0x86, 9, 0, 1][..],
        &start.to_le_bytes(),
        &len.to_le_bytes(),
    ]
    .concat()
}

/// What a bridge passes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Window {
    Memory,
    Ports,
    Buses,
}

/// `WordBusNumber`, `WordIO`, `DWordMemory` or `QWordMemory`: a range that a bridge
/// passes on to the devices behind it.
pub(crate) fn window(kind: Window, range: AddressRange) -> Vec<u8> {
    address_space(kind, range, FIXED)
}

/// The range can neither move nor change its size.
const FIXED: u8 = 1 << 2 | 1 << 3;
/// The device uses the range itself instead of passing it on.
const CONSUMER: u8 = 1 << 0;

fn address_space(kind: Window, range: AddressRange, flags: u8) -> Vec<u8> {
    let (kind, kind_flags) = match kind {
        Window::Memory => (0, 1), // read-write, not cacheable
        Window::Ports => (1, 3),  // the entire range
        Window::Buses => (2, 0),
    };
    let last = range.end() - 1;
    let (tag, width) = match last.max(range.len()) {
        ..=0xffff if kind != 0 => (0x88, 2),
        ..=0xffff_ffff => (0x87, 4),
        _ => (0x8a, 8),
    };
    let mut descriptor = vec![tag, 3 + 5 * width as u8, 0, kind, flags, kind_flags];
    // Granularity, first, last, translation and length.
    for value in [0, range.start(), last, 0, range.len()] {
        descriptor.extend(&value.to_le_bytes()[..width]);
    }
    descriptor
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u64, len: u64) -> AddressRange {
        AddressRange::new(start, len).unwrap()
    }

    #[test]
    fn lengths_include_themselves() {
        for (content, encoded) in [
            (0, &[1][..]),
            (62, &[63]),
            (63, &[0x41, 0x04]),
            (4093, &[0x4f, 0xff]),
            (4094, &[0x81, 0x00, 0x01]),
            (0xf_fffc, &[0x8f, 0xff, 0xff]),
            (0xf_fffd, &[0xc1, 0x00, 0x00, 0x01]),
        ] {
            assert_eq!(length(content), encoded, "{content}");
        }
    }

    #[test]
    fn integers_use_the_shortest_form() {
        for (value, encoded) in [
            (0, &[0][..]),
            (1, &[1]),
            (2, &[0x0a, 2]),
            (0xff, &[0x0a, 0xff]),
            (0x100, &[0x0b, 0, 1]),
            (0x1_0000, &[0x0c, 0, 0, 1, 0]),
            (0x1_0000_0000, &[0x0e, 0, 0, 0, 0, 1, 0, 0, 0]),
        ] {
            assert_eq!(integer(value), encoded, "{value:#x}");
        }
    }

    #[test]
    fn definitions_contain_their_content() {
        // "PNP" becomes 41 D0, and the number follows with its high byte first.
        assert_eq!(pnp_id(0x0c09), [0x0c, 0x41, 0xd0, 0x0c, 0x09]);
        let uid = name(b"_UID", &integer(1));
        assert_eq!(uid, *b"\x08_UID\x01");
        let device = device(b"DEV0", &[uid]);
        assert_eq!(device, *b"\x5b\x82\x0bDEV0\x08_UID\x01");
        assert_eq!(
            scope(b"_SB_", &[device]),
            *b"\x10\x13\\_SB_\x5b\x82\x0bDEV0\x08_UID\x01"
        );
        assert_eq!(
            package([integer(0), integer(7)]),
            b"\x12\x05\x02\x00\x0a\x07"
        );
        assert_eq!(resources(&[]), [0x11, 5, 0x0a, 2, 0x79, 0]);
    }

    #[test]
    fn methods_can_notify_a_device() {
        assert_eq!(string("AB c"), *b"\x0dAB c\0");
        let notify = notify(&path(&[b"_SB_", b"DEV0"]), 0x80);
        assert_eq!(notify, *b"\x86\\\x2e_SB_DEV0\x0a\x80");
        assert_eq!(
            method(b"_E1F", &[notify]),
            *b"\x14\x13_E1F\0\x86\\\x2e_SB_DEV0\x0a\x80"
        );
    }

    #[test]
    fn methods_can_use_registers_and_buffers() {
        assert_eq!(path(&[b"ABCD"]), *b"ABCD");
        let long = path(&[b"_SB_", b"PCI0", b"DEV0"]);
        assert_eq!(long, *b"\\\x2f\x03_SB_PCI0DEV0");
        let region = io_region(b"REGS", 0x640, 16);
        assert_eq!(region, *b"\x5b\x80REGS\x01\x0b\x40\x06\x0a\x10");
        let fields = fields_of_32_bits(b"REGS", &[b"AAAA", b"BBBB"]);
        assert_eq!(fields, *b"\x5b\x81\x12REGS\x43AAAA\x40\x02BBBB\x40\x02");
        let field = dword_field(ARG3, 8, b"CDW3");
        assert_eq!(field, *b"\x8a\x6b\x0a\x08CDW3");
        assert_eq!(buffer(&[7, 8]), [0x11, 5, 0x0a, 2, 7, 8]);

        let is_set = and(LOCAL0, &integer(4));
        assert_eq!(is_set, [0x7b, 0x60, 0x0a, 4, 0]);
        let shorter = less(&size_of(ARG3), &integer(12));
        assert_eq!(shorter, [0x95, 0x87, 0x6b, 0x0a, 12]);
        let same = if_(&equal(ARG0, ARG1), &[return_(LOCAL1)]);
        assert_eq!(same, [0xa0, 6, 0x93, 0x68, 0x69, 0xa4, 0x61]);
        let other = else_(&[store(ARG0, LOCAL0), or(ARG0, ARG1, LOCAL0)]);
        assert_eq!(other, [0xa1, 8, 0x70, 0x68, 0x60, 0x7d, 0x68, 0x69, 0x60]);
        let method = Method::new(b"MTHD").args(4).serialized();
        assert_eq!(method.with(&[return_(ARG0)]), *b"\x14\x08MTHD\x0c\xa4\x68");
    }

    #[test]
    fn fixed_memory_can_be_above_4_gib() {
        assert_eq!(
            fixed_memory(range(0xe000_0000, 0x1000_0000)),
            b"\x86\x09\0\x01\0\0\0\xe0\0\0\0\x10"
        );
        let high = fixed_memory(range(0xfd_0000_0000, 0x3_0000_0000));
        assert_eq!(high[..6], [0x8a, 43, 0, 0, 0b1101, 1]);
        assert_eq!(high.len(), 46);
        assert_eq!(high[14..22], 0xfd_0000_0000_u64.to_le_bytes());
        assert_eq!(high[22..30], 0xff_ffff_ffff_u64.to_le_bytes());
    }

    #[test]
    fn windows_are_as_wide_as_needed() {
        assert_eq!(
            window(Window::Buses, range(0, 0x100)),
            [0x88, 13, 0, 2, 12, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 1]
        );
        // The length of all ports does not fit in 16 bits.
        let tag = |kind, start, len| window(kind, range(start, len))[..2].to_vec();
        assert_eq!(tag(Window::Ports, 0x1000, 0xf000), [0x88, 13]);
        assert_eq!(tag(Window::Ports, 0, 0x1_0000), [0x87, 23]);
        assert_eq!(tag(Window::Memory, 0xffff_f000, 0x1000), [0x87, 23]);
        assert_eq!(tag(Window::Memory, 0xffff_f000, 0x2000), [0x8a, 43]);
        for (kind, start, len) in [
            (Window::Buses, 0, 0x100),
            (Window::Memory, 0xc000_0000, 0x1000),
            (Window::Memory, 1 << 40, 1 << 38),
        ] {
            let descriptor = window(kind, range(start, len));
            assert_eq!(descriptor.len(), usize::from(descriptor[1]) + 3);
        }
    }
}
