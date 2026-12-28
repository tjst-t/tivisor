//! Opens the tap interfaces for `tivisor run`, or takes those that whoever has started this process has
//! opened.

use std::fmt;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use tivisor::received;
use tivisor::virtio::{Nic, NicError, NicOptions, OffloadLimit};

/// The longest name of an interface.
const NAME_LEN: usize = libc::IFNAMSIZ - 1;

/// A network interface on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicArgument {
    tap: Tap,
    mac: [u8; 6],
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tap {
    /// This process opens the one with this name.
    Name(String),
    /// This process has inherited it open.
    Descriptor {
        number: RawFd,
        /// What the user says. The tap can be in another network namespace, where this process cannot
        /// ask for it.
        mtu: u16,
    },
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
        Ok(Self {
            mac: check_mac(mac).map_err(wrong)?,
            tap: Tap::Name(name.into()),
        })
    }

    /// Reads `mac=MAC,mtu=N,fd=N`. The error is a message for the user.
    pub fn parse_with_options(value: &str) -> Result<Self, String> {
        let wrong = |problem: &str| format!("--nic-with {value:?}: {problem}");
        let (mut mac, mut mtu) = (None, None);
        let mut rest = value;
        let number = loop {
            // The last one, as for a disk.
            if let Some(number) = rest.strip_prefix("fd=") {
                break received::parse_number(number.as_bytes()).ok_or_else(|| {
                    wrong(&format!(
                        "fd= has to be the last option, with the number of a descriptor that is \
                         not a standard stream (0 to 2), and not {number:?}"
                    ))
                })?;
            }
            let (option, others) = rest
                .split_once(',')
                .ok_or_else(|| wrong("fd=N is missing; it has to be the last option"))?;
            rest = others;
            let is_new = if let Some(text) = option.strip_prefix("mac=") {
                mac.replace(check_mac(text).map_err(wrong)?).is_none()
            } else if let Some(text) = option.strip_prefix("mtu=") {
                mtu.replace(parse_mtu(text).map_err(|e| wrong(&e))?)
                    .is_none()
            } else {
                return Err(wrong(&format!("unknown option {option:?}")));
            };
            if !is_new {
                return Err(wrong(&format!("{} is given twice", &option[..3])));
            }
        };
        Ok(Self {
            mac: mac.ok_or_else(|| wrong("mac= is missing: the MAC address for the guest"))?,
            tap: Tap::Descriptor {
                number,
                mtu: mtu.ok_or_else(|| wrong("mtu= is missing: the MTU that the tap has"))?,
            },
        })
    }

    /// The number of the descriptor that this process has inherited for the tap.
    pub fn descriptor(&self) -> Option<RawFd> {
        match self.tap {
            Tap::Name(_) => None,
            Tap::Descriptor { number, .. } => Some(number),
        }
    }

    /// Opens the tap, which must exist. `inherited` are the descriptors that were not closed. For a VM
    /// that is restored, this does not change the tap. The error is a message for the user.
    pub fn open(
        &self,
        inherited: &[OwnedFd],
        limit: OffloadLimit,
        is_restored: bool,
    ) -> Result<Nic, String> {
        match &self.tap {
            Tap::Name(name) => self.open_name(name, limit, is_restored),
            &Tap::Descriptor { number, mtu } => {
                let failed = |e: &dyn fmt::Display| {
                    format!("cannot use the network interface fd={number}: {e}")
                };
                let tap = received::duplicate(inherited, number).map_err(|e| failed(&e))?;
                let options = NicOptions { mac: self.mac, mtu };
                Nic::receive(tap, options, limit, is_restored).map_err(|e| failed(&e))
            }
        }
    }

    fn open_name(&self, name: &str, limit: OffloadLimit, is_restored: bool) -> Result<Nic, String> {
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

/// Refuses network interfaces that have the same open tap: the guest would get each frame with only one of
/// them. A tap that this process opens itself cannot be in use yet. The first error is a message for the
/// user, and the second one is why the host does not tell that.
pub fn check_different(arguments: &[NicArgument], nics: &[Nic]) -> Result<io::Result<()>, String> {
    let mut before: Vec<(RawFd, &Nic)> = Vec::new();
    for (argument, nic) in arguments.iter().zip(nics) {
        let Some(number) = argument.descriptor() else {
            continue;
        };
        for &(other, other_nic) in &before {
            match nic.has_same_tap(other_nic) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(format!(
                        "cannot use the network interface fd={number}: it is the same tap as fd={other}"
                    ));
                }
                Err(e) => return Ok(Err(e)),
            }
        }
        before.push((number, nic));
    }
    Ok(Ok(()))
}

fn parse_mtu(text: &str) -> Result<u16, String> {
    // The conversion alone would accept a plus sign.
    let digits = Some(text).filter(|text| text.bytes().all(|b| b.is_ascii_digit()));
    let mtu = digits.and_then(|text| text.parse().ok());
    // Every IPv4 host accepts 68 bytes.
    mtu.filter(|&mtu| mtu >= 68)
        .ok_or_else(|| format!("mtu must be a whole number from 68 to 65535, not {text:?}"))
}

/// The error is a part of a message for the user.
fn check_mac(text: &str) -> Result<[u8; 6], &'static str> {
    let mac = parse_mac(text)
        .ok_or("the MAC address must have six bytes, for example 52:54:00:12:34:56")?;
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return Err(
            "the MAC address must be the one of a single interface, so its first byte must be \
             even, and it must not be 0",
        );
    }
    Ok(mac)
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
            let tap = Tap::Name(name.into());
            assert_eq!(NicArgument::parse(value), Ok(NicArgument { tap, mac }));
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

    #[test]
    fn a_descriptor_needs_the_address_and_the_mtu() {
        const MAC: &str = "mac=52:54:00:12:34:56";
        let mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
        for (value, number, mtu) in [
            (format!("{MAC},mtu=1500,fd=3"), 3, 1500),
            (format!("mtu=68,{MAC},fd=1000"), 1000, 68),
            (format!("{MAC},mtu=65535,fd=4"), 4, 65535),
        ] {
            let tap = Tap::Descriptor { number, mtu };
            let argument = NicArgument::parse_with_options(&value).unwrap();
            assert_eq!(argument.descriptor(), Some(number));
            assert_eq!(argument, NicArgument { tap, mac });
        }
        for (value, expected) in [
            (String::new(), "fd=N is missing"),
            (format!("{MAC},mtu=1500"), "fd=N is missing"),
            ("mtu=1500,fd=3".into(), "mac= is missing"),
            (format!("{MAC},fd=3"), "mtu= is missing"),
            ("fd=3".into(), "is missing"),
            (format!("{MAC},mtu=1500,fd=2"), "fd= has to be the last"),
            (format!("fd=3,{MAC},mtu=1500"), "fd= has to be the last"),
            (format!("{MAC},mtu=67,fd=3"), "from 68 to 65535"),
            (format!("{MAC},mtu=65536,fd=3"), "from 68 to 65535"),
            (format!("{MAC},mtu=+1500,fd=3"), "from 68 to 65535"),
            (format!("{MAC},mtu=,fd=3"), "from 68 to 65535"),
            (format!("{MAC},{MAC},mtu=1500,fd=3"), "mac is given twice"),
            (
                format!("mtu=1500,mtu=1500,{MAC},fd=3"),
                "mtu is given twice",
            ),
            ("mac=01:00:5e:00:00:01,fd=3".into(), "a single interface"),
            ("mac=52:54,fd=3".into(), "six bytes"),
            (format!("tap0,{MAC},fd=3"), "unknown option \"tap0\""),
            // A name is only for the other argument.
            (format!("name=tap0,{MAC},mtu=1500"), "unknown option"),
        ] {
            let error = NicArgument::parse_with_options(&value).unwrap_err();
            assert!(error.starts_with("--nic-with "), "{error}");
            assert!(error.contains(expected), "{error}");
        }
        // This is the name of a tap.
        let name = NicArgument::parse("fd=3,52:54:00:12:34:56").unwrap();
        assert_eq!(name.descriptor(), None);
    }

    /// Nothing is created, also with the permission for it.
    #[test]
    fn only_a_tap_that_exists_is_opened() {
        let error = |name| {
            let value = format!("{name},52:54:00:12:34:56");
            let argument = NicArgument::parse(&value).unwrap();
            argument.open(&[], OffloadLimit::new(), false).unwrap_err()
        };
        let missing = error("tivisor-missing");
        assert!(missing.contains("hint: create it"), "{missing}");
        // The loopback interface.
        let other = error("lo");
        assert!(other.contains("it is not a tap interface"), "{other}");
        assert!(Network::new().unwrap().index("tivisor-missing").is_err());
    }
}
