//! Opens the tap interfaces for `tivisor run`.
//!
//! As with the disks, this process does that itself only until there is a management API.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;

use tivisor::virtio::{Nic, NicError, NicOptions, OffloadLimit};

/// The longest name of an interface.
const NAME_LEN: usize = libc::IFNAMSIZ - 1;

/// A network interface on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicArgument {
    /// The name of the tap.
    name: String,
    mac: [u8; 6],
}

impl NicArgument {
    /// Reads `NAME,MAC`. The error is a message for the user.
    pub fn parse(value: &str) -> Result<Self, String> {
        let wrong = |problem: &str| format!("--nic {value:?}: {problem}");
        // The name could have a comma too.
        let (name, mac) = value
            .rsplit_once(',')
            .ok_or_else(|| wrong("write the name of the tap, a comma and the MAC address"))?;
        // The host would replace a percent sign by a number, and create an interface.
        let is_wrong = |c: char| c.is_whitespace() || c.is_control() || "/:%".contains(c);
        if name.is_empty() || name.len() > NAME_LEN || name.contains(is_wrong) {
            return Err(wrong("this cannot be the name of a tap"));
        }
        let mac = parse_mac(mac).ok_or_else(|| {
            wrong("the MAC address must have six bytes, for example 52:54:00:12:34:56")
        })?;
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(wrong(
                "the MAC address must be the one of a single interface, so its first byte must be \
                 even, and it must not be 0",
            ));
        }
        Ok(Self {
            name: name.into(),
            mac,
        })
    }

    /// Opens the tap, which must exist. For a VM that is restored, this does not change the tap. The
    /// error is a message for the user.
    pub fn open(&self, limit: OffloadLimit, is_restored: bool) -> Result<Nic, String> {
        let name = &self.name;
        let failed =
            |e: &dyn fmt::Display| format!("cannot use the network interface {name:?}: {e}");
        let (tap, mtu) = open(name).map_err(|e| match e.raw_os_error() {
            Some(libc::ENODEV) => failed(&format!(
                "{e}\nhint: create it with 'ip tuntap add NAME mode tap user USER vnet_hdr'"
            )),
            Some(libc::EPERM) => failed(&format!("{e}\nhint: it must belong to the user")),
            Some(libc::EBUSY) => failed(&format!(
                "{e}\nhint: another program uses it, probably another VM, or it is given twice"
            )),
            _ => failed(&e),
        })?;
        let options = NicOptions { mac: self.mac, mtu };
        let new = match is_restored {
            true => Nic::for_restore,
            false => Nic::new,
        };
        new(tap, options, limit).map_err(|e| failed(&e))
    }
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        let part = parts.next()?;
        // The conversion alone would accept a plus sign.
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Opens an existing tap. Returns it with its MTU.
fn open(name: &str) -> io::Result<(OwnedFd, u16)> {
    let network = Network::new()?;
    let index = network.index(name)?;
    if !network.is_tap(name)? {
        return Err(io::Error::other(NicError::NotATap));
    }
    let mut options = OpenOptions::new();
    let options = options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK);
    let tap = options.open("/dev/net/tun")?;
    let mut request = request(name);
    let flags = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
    request.ifr_ifru.ifru_flags = flags as libc::c_short;
    // SAFETY: the kernel uses only the structure.
    check(unsafe { libc::ioctl(tap.as_raw_fd(), libc::TUNSETIFF, &raw mut request) })?;
    // With the permission to do that, the call creates an interface that does not exist. It ends
    // with this function then.
    if network.index(name)? != index {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    let mtu = network.mtu(name)?;
    Ok((tap.into(), mtu))
}

/// For questions about interfaces.
struct Network(OwnedFd);

impl Network {
    fn new() -> io::Result<Self> {
        let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
        // SAFETY: the call has no memory operand.
        let socket = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
        check(socket)?;
        // SAFETY: `socket` was just created and has no other owner.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(socket) }))
    }

    fn ask(&self, operation: libc::Ioctl, request: &mut libc::ifreq) -> io::Result<()> {
        // SAFETY: the operations below use only the structure and what it points to.
        check(unsafe { libc::ioctl(self.0.as_raw_fd(), operation, &raw mut *request) })
    }

    /// A number that no other interface gets later.
    fn index(&self, name: &str) -> io::Result<libc::c_int> {
        let mut request = request(name);
        self.ask(libc::SIOCGIFINDEX, &mut request)?;
        // SAFETY: the kernel has set this field.
        Ok(unsafe { request.ifr_ifru.ifru_ifindex })
    }

    fn mtu(&self, name: &str) -> io::Result<u16> {
        let mut request = request(name);
        self.ask(libc::SIOCGIFMTU, &mut request)?;
        // SAFETY: the kernel has set this field.
        let mtu = unsafe { request.ifr_ifru.ifru_mtu };
        mtu.try_into()
            .map_err(|_| io::Error::other(format!("its MTU of {mtu} is too large")))
    }

    /// Whether it is a tap, and not a tun or another kind of interface.
    fn is_tap(&self, name: &str) -> io::Result<bool> {
        /// `ETHTOOL_GDRVINFO` in `linux/ethtool.h`.
        const GET_DRIVER: u32 = 3;
        /// `struct ethtool_drvinfo` in the same file.
        #[repr(C)]
        struct Driver {
            command: u32,
            driver: [u8; 32],
            _versions: [u8; 64],
            bus: [u8; 32],
            _others: [u8; 64],
        }
        let mut driver = Driver {
            command: GET_DRIVER,
            driver: [0; 32],
            _versions: [0; 64],
            bus: [0; 32],
            _others: [0; 64],
        };
        let mut request = request(name);
        request.ifr_ifru.ifru_data = (&raw mut driver).cast();
        match self.ask(libc::SIOCETHTOOL, &mut request) {
            // An interface without this information.
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => return Ok(false),
            result => result?,
        }
        Ok(driver.driver.starts_with(b"tun\0") && driver.bus.starts_with(b"tap\0"))
    }
}

/// A request for the interface with this name, which was checked.
fn request(name: &str) -> libc::ifreq {
    // SAFETY: all bytes of this structure can be zero.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = name.bytes().take(NAME_LEN);
    for (to, from) in request.ifr_name.iter_mut().zip(name) {
        *to = from as libc::c_char;
    }
    request
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_and_the_address_are_read() {
        for (value, name, mac) in [
            (
                "tap0,52:54:00:12:34:56",
                "tap0",
                [0x52, 0x54, 0, 0x12, 0x34, 0x56],
            ),
            (
                "a,b,02:aB:Cd:ef:00:ff",
                "a,b",
                [2, 0xab, 0xcd, 0xef, 0, 0xff],
            ),
            (
                "fifteen-letters,02:00:00:00:00:00",
                "fifteen-letters",
                [2, 0, 0, 0, 0, 0],
            ),
        ] {
            let name = name.into();
            assert_eq!(NicArgument::parse(value), Ok(NicArgument { name, mac }));
        }
    }

    #[test]
    fn wrong_values_are_refused() {
        const MAC: &str = "52:54:00:12:34:56";
        for (value, expected) in [
            ("tap0".to_string(), "a comma and the MAC address"),
            (String::new(), "a comma and the MAC address"),
            (format!(",{MAC}"), "the name of a tap"),
            (format!("sixteen-letters1,{MAC}"), "the name of a tap"),
            (format!("tap%d,{MAC}"), "the name of a tap"),
            (format!("../tap,{MAC}"), "the name of a tap"),
            (format!("tap 0,{MAC}"), "the name of a tap"),
            (format!("tap0:1,{MAC}"), "the name of a tap"),
            ("tap0,".into(), "six bytes"),
            ("tap0,52:54:00:12:34".into(), "six bytes"),
            ("tap0,52:54:00:12:34:56:78".into(), "six bytes"),
            ("tap0,52:54:00:12:34:5".into(), "six bytes"),
            ("tap0,52:54:00:12:34:+5".into(), "six bytes"),
            ("tap0,52-54-00-12-34-56".into(), "six bytes"),
            ("tap0,00:00:00:00:00:00".into(), "a single interface"),
            ("tap0,ff:ff:ff:ff:ff:ff".into(), "a single interface"),
            ("tap0,01:00:5e:00:00:01".into(), "a single interface"),
        ] {
            let error = NicArgument::parse(&value).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    /// Nothing is created, also with the permission for it.
    #[test]
    fn only_a_tap_that_exists_is_opened() {
        let error = |name| {
            let value = format!("{name},52:54:00:12:34:56");
            let argument = NicArgument::parse(&value).unwrap();
            argument.open(OffloadLimit::new(), false).unwrap_err()
        };
        let missing = error("tivisor-missing");
        assert!(missing.contains("hint: create it"), "{missing}");
        // The loopback interface.
        let other = error("lo");
        assert!(other.contains("it is not a tap interface"), "{other}");
        assert!(Network::new().unwrap().index("tivisor-missing").is_err());
    }
}
