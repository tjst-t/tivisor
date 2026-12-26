//! The commands with which firmware puts the ACPI tables into RAM (S-A1).
//!
//! Firmware decides where the tables are. It gets them as files of the configuration device
//! ([`crate::fw_cfg`]), and this list as another file. It runs the commands in their order: it
//! loads the files, turns offsets in them into addresses and calculates checksums. Every table
//! that a changed address points to is then offered to the guest.
//!
//! No document that defines the format was found. What shows that it is right is that the firmware
//! of `scripts/build-firmware.sh` puts the tables into RAM with it. Firmware does not report a wrong
//! list, so the tests search for the tables there.

/// The name of the file with the commands.
pub(crate) const FILE: &str = "etc/table-loader";

/// Every command has this size. What it does not need is zero.
const COMMAND: usize = 128;
/// Size of a field with a name. The last byte is always zero.
const NAME: usize = 56;

/// The list. All numbers in it are in little-endian order.
#[derive(Default)]
pub(crate) struct Commands(Vec<[u8; COMMAND]>);

impl Commands {
    /// Loads `file` at a multiple of `alignment`. This comes before all commands that use the
    /// file.
    pub(crate) fn load(&mut self, file: &str, alignment: u32) {
        // The other kind is for files that the guest searches for in the first MiB.
        const ANY_RAM: u8 = 1;
        self.add(
            1,
            &[
                (4, &name(file)),
                (60, &alignment.to_le_bytes()),
                (64, &[ANY_RAM]),
            ],
        );
    }

    /// Adds the address of `target` to the number with `width` bytes at `offset` in `file`.
    pub(crate) fn add_address(&mut self, file: &str, offset: u32, width: u8, target: &str) {
        self.add(
            2,
            &[
                (4, &name(file)),
                (60, &name(target)),
                (116, &offset.to_le_bytes()),
                (120, &[width]),
            ],
        );
    }

    /// Changes the byte at `offset` in `file`, so that the sum of `len` bytes from `start` is
    /// zero. The byte must be zero before.
    pub(crate) fn set_checksum(&mut self, file: &str, offset: u32, start: u32, len: u32) {
        self.add(
            3,
            &[
                (4, &name(file)),
                (60, &offset.to_le_bytes()),
                (64, &start.to_le_bytes()),
                (68, &len.to_le_bytes()),
            ],
        );
    }

    fn add(&mut self, number: u32, fields: &[(usize, &[u8])]) {
        let mut command = [0; COMMAND];
        command[..4].copy_from_slice(&number.to_le_bytes());
        for (offset, data) in fields {
            command[*offset..offset + data.len()].copy_from_slice(data);
        }
        self.0.push(command);
    }

    /// The content of [`FILE`].
    pub(crate) fn finish(self) -> Vec<u8> {
        self.0.concat()
    }
}

/// Panics if the name is too long.
fn name(file: &str) -> [u8; NAME] {
    assert!(file.len() < NAME, "the name {file:?} is too long");
    let mut field = [0; NAME];
    field[..file.len()].copy_from_slice(file.as_bytes());
    field
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks these fields, and that everything else is zero.
    fn check(command: &[u8], fields: &[(usize, &[u8])]) {
        let mut rest = command.to_vec();
        for (offset, data) in fields {
            let field = &mut rest[*offset..offset + data.len()];
            assert_eq!(field, *data, "offset {offset}");
            field.fill(0);
        }
        assert_eq!(rest, [0; 128]);
    }

    #[test]
    fn commands_have_the_layout_that_firmware_expects() {
        let mut commands = Commands::default();
        commands.load("a/file", 0x0102_0304);
        commands.add_address("a/file", 0x0506_0708, 8, "another");
        commands.set_checksum("a/file", 0x1112_1314, 0x2122_2324, 0x3132_3334);
        let list = commands.finish();
        assert_eq!(list.len(), 3 * 128);
        let command = |i: usize| &list[i * 128..][..128];
        check(
            command(0),
            &[(0, &[1]), (4, b"a/file"), (60, &[4, 3, 2, 1]), (64, &[1])],
        );
        check(
            command(1),
            &[
                (0, &[2]),
                (4, b"a/file"),
                (60, b"another"),
                (116, &[8, 7, 6, 5]),
                (120, &[8]),
            ],
        );
        check(
            command(2),
            &[
                (0, &[3]),
                (4, b"a/file"),
                (60, &[0x14, 0x13, 0x12, 0x11]),
                (64, &[0x24, 0x23, 0x22, 0x21]),
                (68, &[0x34, 0x33, 0x32, 0x31]),
            ],
        );
    }

    #[test]
    fn names_end_with_a_zero() {
        let longest = "n".repeat(55);
        let field = name(&longest);
        assert_eq!((&field[..55], field[55]), (longest.as_bytes(), 0));
        assert!(std::panic::catch_unwind(|| name(&"n".repeat(56))).is_err());
    }
}
