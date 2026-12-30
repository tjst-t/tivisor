//! Checks that the host provides everything TiVisor needs (S-G1, D-12).
//!
//! A [`Host`] can only be obtained by passing the check, so code that takes a
//! `&Host` cannot run on a host that lacks a required feature.
//!
//! The list covers what every VM needs with the current implementation. Add an
//! entry together with the code that starts to depend on a KVM feature. Features
//! that only some configurations need must be checked where they are enabled.

use std::ffi::{CStr, c_ulong};
use std::fmt;
use std::sync::Arc;

use kvm_bindings::{
    CpuId, KVM_API_VERSION, KVM_CAP_ADJUST_CLOCK, KVM_CAP_DEBUGREGS, KVM_CAP_EXCEPTION_PAYLOAD,
    KVM_CAP_EXT_CPUID, KVM_CAP_GET_MSR_FEATURES, KVM_CAP_GET_TSC_KHZ, KVM_CAP_IMMEDIATE_EXIT,
    KVM_CAP_IOEVENTFD, KVM_CAP_IRQ_ROUTING, KVM_CAP_IRQFD, KVM_CAP_MP_STATE, KVM_CAP_READONLY_MEM,
    KVM_CAP_SET_IDENTITY_MAP_ADDR, KVM_CAP_SET_TSS_ADDR, KVM_CAP_SIGNAL_MSI, KVM_CAP_SPLIT_IRQCHIP,
    KVM_CAP_SREGS2, KVM_CAP_USER_MEMORY, KVM_CAP_VCPU_ATTRIBUTES, KVM_CAP_VCPU_EVENTS,
    KVM_CAP_X2APIC_API, KVM_CAP_X86_TRIPLE_FAULT_EVENT, KVM_CAP_XCRS, KVM_CAP_XSAVE,
    KVM_CAP_XSAVE2, KVM_CLOCK_HOST_TSC, KVM_CLOCK_REALTIME, KVM_CLOCK_TSC_STABLE,
    KVM_MAX_CPUID_ENTRIES, KVM_X2APIC_API_DISABLE_BROADCAST_QUIRK, KVM_X2APIC_API_USE_32BIT_IDS,
};
use kvm_ioctls::Kvm;

use crate::cpuid::{self, HiddenFeatures};
use crate::host_files::HostFiles;
use crate::isolation;
use crate::memory::{HugePageSize, PoolFiles};
use crate::vm::{VmError, kvm_error};

const KVM_PATH: &CStr = c"/dev/kvm";
const OS_RELEASE_PATH: &str = "/proc/sys/kernel/osrelease";

/// Oldest supported host kernel (D-12).
const MIN_KERNEL: (u32, u32) = (6, 12);

/// What `KVM_CHECK_EXTENSION` must return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Any positive value.
    Present,
    /// A positive value with all of these bits set.
    Flags(u32),
}

impl Expect {
    fn is_met_by(self, value: i32) -> bool {
        // A negative value is an ioctl error, never a set of flags.
        let Ok(value) = u32::try_from(value) else {
            return false;
        };
        match self {
            Self::Present => value > 0,
            Self::Flags(flags) => value & flags == flags,
        }
    }
}

struct Requirement {
    name: &'static str,
    /// `KVM_CAP_*`.
    cap: u32,
    expect: Expect,
    purpose: &'static str,
}

const fn present(name: &'static str, cap: u32, purpose: &'static str) -> Requirement {
    Requirement {
        name,
        cap,
        expect: Expect::Present,
        purpose,
    }
}

/// The comment of each entry tells the sections of the specification that need it.
const REQUIREMENTS: &[Requirement] = &[
    // 1.1, S-M1
    present(
        "KVM_CAP_SET_TSS_ADDR",
        KVM_CAP_SET_TSS_ADDR,
        "place the TSS region",
    ),
    // 1.1, S-M1
    present(
        "KVM_CAP_SET_IDENTITY_MAP_ADDR",
        KVM_CAP_SET_IDENTITY_MAP_ADDR,
        "place the identity map page",
    ),
    // 1.1, S-I1, D-1
    present(
        "KVM_CAP_SPLIT_IRQCHIP",
        KVM_CAP_SPLIT_IRQCHIP,
        "LAPIC in KVM, IOAPIC in the VMM",
    ),
    // 1.1, S-I6
    Requirement {
        name: "KVM_CAP_X2APIC_API",
        cap: KVM_CAP_X2APIC_API,
        expect: Expect::Flags(
            KVM_X2APIC_API_USE_32BIT_IDS | KVM_X2APIC_API_DISABLE_BROADCAST_QUIRK,
        ),
        purpose: "32-bit APIC IDs",
    },
    // 1.1, S-M4
    present(
        "KVM_CAP_USER_MEMORY",
        KVM_CAP_USER_MEMORY,
        "register guest RAM",
    ),
    // S-V1
    present("KVM_CAP_EXT_CPUID", KVM_CAP_EXT_CPUID, "read and set CPUID"),
    // S-V1
    present(
        "KVM_CAP_GET_MSR_FEATURES",
        KVM_CAP_GET_MSR_FEATURES,
        "read the feature MSRs of the host",
    ),
    // S-V2
    present(
        "KVM_CAP_MP_STATE",
        KVM_CAP_MP_STATE,
        "INIT/SIPI state of vCPUs",
    ),
    // S-V3, S-V4
    present(
        "KVM_CAP_IMMEDIATE_EXIT",
        KVM_CAP_IMMEDIATE_EXIT,
        "finish pending I/O and stop vCPUs",
    ),
    // S-I3, D-2
    present(
        "KVM_CAP_SIGNAL_MSI",
        KVM_CAP_SIGNAL_MSI,
        "deliver interrupts as MSIs",
    ),
    // S-I3, S-I4
    present(
        "KVM_CAP_IRQ_ROUTING",
        KVM_CAP_IRQ_ROUTING,
        "interrupt routes",
    ),
    // S-I4
    present("KVM_CAP_IRQFD", KVM_CAP_IRQFD, "interrupts from eventfds"),
    // S-M5
    present(
        "KVM_CAP_IOEVENTFD",
        KVM_CAP_IOEVENTFD,
        "device notifications through eventfds",
    ),
    // S-L1
    present("KVM_CAP_SREGS2", KVM_CAP_SREGS2, "save the PDPTRs"),
    // S-L2
    present("KVM_CAP_XSAVE", KVM_CAP_XSAVE, "restore the XSAVE data"),
    // S-L1
    present("KVM_CAP_XSAVE2", KVM_CAP_XSAVE2, "save the XSAVE data"),
    // S-L1
    present("KVM_CAP_XCRS", KVM_CAP_XCRS, "save XCR0"),
    // S-L1
    present(
        "KVM_CAP_DEBUGREGS",
        KVM_CAP_DEBUGREGS,
        "save the debug registers",
    ),
    // S-L1
    present(
        "KVM_CAP_VCPU_EVENTS",
        KVM_CAP_VCPU_EVENTS,
        "save pending events",
    ),
    // 1.1, S-L1
    present(
        "KVM_CAP_EXCEPTION_PAYLOAD",
        KVM_CAP_EXCEPTION_PAYLOAD,
        "save the details of exceptions",
    ),
    // 1.1, S-L1
    present(
        "KVM_CAP_X86_TRIPLE_FAULT_EVENT",
        KVM_CAP_X86_TRIPLE_FAULT_EVENT,
        "save a pending triple fault",
    ),
    // S-T2
    present(
        "KVM_CAP_GET_TSC_KHZ",
        KVM_CAP_GET_TSC_KHZ,
        "read the TSC frequency",
    ),
    // S-T1
    present(
        "KVM_CAP_VCPU_ATTRIBUTES",
        KVM_CAP_VCPU_ATTRIBUTES,
        "the same TSC in all vCPUs",
    ),
    // S-T1, S-L1
    Requirement {
        name: "KVM_CAP_ADJUST_CLOCK",
        cap: KVM_CAP_ADJUST_CLOCK,
        expect: Expect::Flags(KVM_CLOCK_TSC_STABLE | KVM_CLOCK_REALTIME | KVM_CLOCK_HOST_TSC),
        purpose: "one clock for all vCPUs",
    },
];

/// Without this, [`crate::firmware`] is not possible (S-F1), but everything else is.
const READ_ONLY_MEMORY: Requirement = present(
    "KVM_CAP_READONLY_MEM",
    KVM_CAP_READONLY_MEM,
    "only for starting from UEFI firmware",
);

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    /// Name of the feature.
    pub name: &'static str,
    /// What it is used for.
    pub purpose: &'static str,
    /// What the host reported.
    pub found: String,
    /// Whether the requirement is met.
    pub ok: bool,
    /// Whether nothing works without it.
    pub required: bool,
}

/// Result of checking every requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostReport {
    /// All requirements, met or not, and what is only better to have.
    pub items: Vec<CheckItem>,
}

impl HostReport {
    /// Evaluates the requirements. `check_extension` returns the value of
    /// `KVM_CHECK_EXTENSION`, which lets tests run without KVM.
    fn evaluate(
        kernel_release: &str,
        api_version: i32,
        check_extension: impl Fn(u32) -> i32,
    ) -> Self {
        let mut items = vec![
            CheckItem {
                name: "Linux 6.12 or newer",
                purpose: "oldest supported host kernel",
                found: kernel_release.to_owned(),
                ok: parse_kernel_version(kernel_release).is_some_and(|v| v >= MIN_KERNEL),
                required: true,
            },
            CheckItem {
                name: "KVM API version 12",
                purpose: "stable KVM API",
                found: api_version.to_string(),
                ok: u32::try_from(api_version) == Ok(KVM_API_VERSION),
                required: true,
            },
        ];
        let requirements = REQUIREMENTS.iter().map(|r| (r, true));
        items.extend(
            requirements
                .chain([(&READ_ONLY_MEMORY, false)])
                .map(|(r, required)| {
                    let value = check_extension(r.cap);
                    CheckItem {
                        name: r.name,
                        purpose: r.purpose,
                        found: match r.expect {
                            Expect::Present => value.to_string(),
                            Expect::Flags(flags) => format!("{value:#x} (needs {flags:#x})"),
                        },
                        ok: r.expect.is_met_by(value),
                        required,
                    }
                }),
        );
        Self { items }
    }

    /// Requirements that the host does not meet.
    pub fn missing(&self) -> impl Iterator<Item = &CheckItem> {
        self.items.iter().filter(|i| i.required && !i.ok)
    }

    /// Whether every requirement is met.
    pub fn is_ok(&self) -> bool {
        self.missing().next().is_none()
    }
}

impl fmt::Display for HostReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{:<8} {:<30} {:<37} FOUND",
            "STATUS", "FEATURE", "PURPOSE"
        )?;
        for i in &self.items {
            let status = match (i.ok, i.required) {
                (true, _) => "ok",
                (false, true) => "MISSING",
                (false, false) => "absent",
            };
            writeln!(
                f,
                "{status:<8} {:<30} {:<37} {}",
                i.name, i.purpose, i.found
            )?;
        }
        Ok(())
    }
}

/// Extracts major and minor from a release such as `6.12.0-55-generic`.
fn parse_kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.trim().split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Why the host cannot be used.
#[derive(Debug)]
pub enum HostError {
    /// `/dev/kvm` could not be opened.
    OpenKvm(kvm_ioctls::Error),
    /// The kernel version could not be read.
    KernelRelease(std::io::Error),
    /// Some requirements are not met.
    Missing(HostReport),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenKvm(e) => {
                write!(f, "cannot open {}: {e}", KVM_PATH.to_string_lossy())?;
                f.write_str(match e.errno() {
                    libc::EACCES => {
                        "\nhint: on most systems, this needs the group kvm: run \
                         `sudo usermod -aG kvm USER`, log out and log in again. If the user is in \
                         this group already, the security settings of the host (an LSM, such as \
                         AppArmor or SELinux) can be the reason"
                    }
                    // The mode of the file causes the other error.
                    libc::EPERM => {
                        "\nhint: a service or a container can restrict which devices it uses. Check \
                         whether it allows /dev/kvm, for example with DeviceAllow= of systemd"
                    }
                    libc::ENOENT | libc::ENODEV | libc::ENXIO => {
                        "\nhint: turn on the virtualization of the CPU (Intel VT-x) in the setup of \
                         the machine, or nested virtualization if this is a VM, and load the \
                         module kvm_intel"
                    }
                    _ => "",
                })
            }
            Self::KernelRelease(e) => write!(f, "cannot read {OS_RELEASE_PATH}: {e}"),
            Self::Missing(report) => {
                write!(f, "this host lacks required features:")?;
                for i in report.missing() {
                    write!(f, "\n  {} ({}): found {}", i.name, i.purpose, i.found)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for HostError {}

/// A host that passed every check.
#[derive(Debug)]
pub struct Host {
    kvm: Kvm,
    report: HostReport,
    files: Arc<HostFiles>,
    /// Changes what [`Self::supported_cpuid`] returns, as if this were another host.
    #[cfg(test)]
    change_cpuid: Option<fn(&mut CpuId)>,
}

impl Host {
    /// Opens `/dev/kvm` and checks every requirement. Also opens the other files that VMs need, so
    /// that nothing opens a file when the first of them is created or after that.
    pub fn open() -> Result<Self, HostError> {
        Self::open_at(KVM_PATH)
    }

    fn open_at(kvm_path: &CStr) -> Result<Self, HostError> {
        let kvm = Kvm::new_with_path(kvm_path).map_err(HostError::OpenKvm)?;
        let release = std::fs::read_to_string(OS_RELEASE_PATH).map_err(HostError::KernelRelease)?;
        let mut report = HostReport::evaluate(release.trim(), kvm.get_api_version(), |cap| {
            kvm.check_extension_raw(c_ulong::from(cap))
        });
        report.items.extend(isolation::check_host());
        if report.is_ok() {
            Ok(Self {
                kvm,
                report,
                files: Arc::new(HostFiles::open()),
                #[cfg(test)]
                change_cpuid: None,
            })
        } else {
            Err(HostError::Missing(report))
        }
    }

    pub(crate) fn kvm(&self) -> &Kvm {
        &self.kvm
    }

    pub(crate) fn files(&self) -> &Arc<HostFiles> {
        &self.files
    }

    /// Opens the file about the pages of this process again, with the privileges that it has now.
    /// Only for the time before the first VM.
    pub(crate) fn open_page_map(&mut self) {
        let files = Arc::get_mut(&mut self.files).expect("no VM uses the files yet");
        files.pagemap = HostFiles::open_page_map();
    }

    /// Opens the files that tell how many pages of this size the host has reserved.
    ///
    /// VMs with [`RamAllocation::Reserved`](crate::vm::RamAllocation::Reserved) do not need them,
    /// but an error can then tell the numbers, and RAM is refused if the host would have to add pages
    /// and has too little memory for that. The error tells why the numbers cannot be read. VMs can still
    /// be created then.
    ///
    /// # Panics
    ///
    /// If this host has VMs already.
    pub fn open_huge_page_counters(&mut self, page: HugePageSize) -> std::io::Result<()> {
        let files = Arc::get_mut(&mut self.files).expect("no VM uses the files yet");
        files.huge_pages = Some(PoolFiles::open(page));
        files.huge_page_pool(page).map(|_| ())
    }

    /// Bytes that this host could give to a VM in reserved pages of this size now, with those that the
    /// kernel may add, as far as the host has memory for them. A cgroup can have a lower limit.
    ///
    /// This needs [`Self::open_huge_page_counters`] for the same size. The kind of the error is
    /// `NotFound` if the host does not have such pages.
    pub fn available_huge_pages(&self, page: HugePageSize) -> std::io::Result<u64> {
        let pool = self.files.huge_page_pool(page)?;
        let memory = || {
            let memory = self.available_memory();
            memory.map_err(|e| std::io::Error::other(format!("/proc/meminfo: {e}")))
        };
        pool.available_with(page, memory)
    }

    /// Lets the next VMs use other files.
    #[cfg(test)]
    pub(crate) fn replace_files(&mut self, files: HostFiles) {
        self.files = Arc::new(files);
    }

    /// Bytes of memory that this host could give to processes now. It is only an estimate, and a
    /// cgroup can have a lower limit.
    pub fn available_memory(&self) -> std::io::Result<u64> {
        crate::memory::available_memory(&self.files)
    }

    /// Number of physical address bits that guests can use on this host.
    pub fn guest_address_bits(&self) -> Result<u32, VmError> {
        Ok(cpuid::physical_address_bits(&self.supported_cpuid()?))
    }

    /// As [`Self::guest_address_bits`], for a VM that starts from firmware. Fails if such a VM is
    /// not possible on this host.
    pub(crate) fn uefi_address_bits(&self) -> Result<u32, VmError> {
        self.check_read_only_memory()?;
        cpuid::uefi_address_bits(&self.supported_cpuid()?).ok_or(VmError::AddressBitsUnknown)
    }

    /// Fails if this host cannot protect the image of the firmware from the guest.
    pub(crate) fn check_read_only_memory(&self) -> Result<(), VmError> {
        let is_ok = |item: &CheckItem| item.ok && item.name == READ_ONLY_MEMORY.name;
        if !self.report.items.iter().any(is_ok) {
            return Err(VmError::NoReadOnlyMemory);
        }
        Ok(())
    }

    /// Pretends that KVM supports something else.
    #[cfg(test)]
    pub(crate) fn change_cpuid(&mut self, change: fn(&mut CpuId)) {
        self.change_cpuid = Some(change);
    }

    /// Pretends that the host cannot protect the image of the firmware.
    #[cfg(test)]
    pub(crate) fn lose_read_only_memory(&mut self) {
        let mut items = self.report.items.iter_mut();
        let item = items.find(|item| item.name == READ_ONLY_MEMORY.name);
        item.unwrap().ok = false;
    }

    /// What KVM supports and guests do not see, because its state may not be saved (S-V1).
    pub fn hidden_features(&self) -> Result<HiddenFeatures, VmError> {
        Ok(cpuid::hidden_features(&self.supported_cpuid()?))
    }

    /// What KVM can give to guests.
    pub(crate) fn supported_cpuid(&self) -> Result<CpuId, VmError> {
        let supported = self.kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES);
        let supported = supported.map_err(kvm_error("read the supported CPUID"))?;
        #[cfg(test)]
        let supported = {
            let mut supported = supported;
            if let Some(change) = self.change_cpuid {
                change(&mut supported);
            }
            supported
        };
        Ok(supported)
    }

    /// The report of the check that this host passed.
    pub fn report(&self) -> &HostReport {
        &self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_KERNEL: &str = "6.12.0";
    const GOOD_API: i32 = 12;

    /// Every capability reported with all flags.
    fn all_present(_: u32) -> i32 {
        i32::MAX
    }

    fn missing_names(report: &HostReport) -> Vec<&str> {
        report.missing().map(|i| i.name).collect()
    }

    #[test]
    fn complete_host_passes() {
        let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, all_present);
        assert!(report.is_ok());
        assert_eq!(report.items.len(), REQUIREMENTS.len() + 3);
    }

    #[test]
    fn each_missing_capability_is_reported_alone() {
        for r in REQUIREMENTS {
            let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, |cap| {
                if cap == r.cap { 0 } else { i32::MAX }
            });
            assert!(!report.is_ok());
            assert_eq!(missing_names(&report), [r.name]);

            let message = HostError::Missing(report).to_string();
            assert!(message.contains(r.name) && message.contains(r.purpose));
        }
    }

    /// Only VMs with firmware need it, so the others can still start.
    #[test]
    fn read_only_memory_is_not_required_for_every_vm() {
        for value in [0, -1] {
            let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, |cap| {
                if cap == KVM_CAP_READONLY_MEM {
                    value
                } else {
                    i32::MAX
                }
            });
            assert!(report.is_ok());
            let text = report.to_string();
            let mut lines = text.lines();
            let line = lines.find(|l| l.contains("KVM_CAP_READONLY_MEM")).unwrap();
            assert!(line.starts_with("absent"), "{line}");
            assert!(line.contains("only for starting from UEFI"), "{line}");
        }
    }

    #[test]
    fn ioctl_error_is_not_a_capability() {
        let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, |_| -1);
        assert_eq!(report.missing().count(), REQUIREMENTS.len());
    }

    #[test]
    fn partial_flags_are_missing() {
        let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, |_| 1);
        assert_eq!(
            missing_names(&report),
            ["KVM_CAP_X2APIC_API", "KVM_CAP_ADJUST_CLOCK"]
        );
    }

    #[test]
    fn wrong_api_version_is_missing() {
        for version in [-1, 0, 11, 13] {
            let report = HostReport::evaluate(GOOD_KERNEL, version, all_present);
            assert_eq!(missing_names(&report), ["KVM API version 12"]);
        }
    }

    #[test]
    fn kernel_version_boundary() {
        for (release, ok) in [
            ("6.12.0", true),
            ("6.12-rc1", true),
            ("6.18.3-1-generic", true),
            ("7.0.0-48-generic\n", true),
            ("6.11.11", false),
            ("5.15.0-100-generic", false),
            ("", false),
            ("unknown", false),
        ] {
            let report = HostReport::evaluate(release, GOOD_API, all_present);
            assert_eq!(report.is_ok(), ok, "{release:?}");
        }
    }

    #[test]
    fn absent_kvm_device_is_an_error() {
        let error = Host::open_at(c"/nonexistent/kvm").unwrap_err();
        assert!(matches!(error, HostError::OpenKvm(_)));
        let text = error.to_string();
        assert!(text.starts_with("cannot open /dev/kvm"), "{text}");
        assert!(text.contains("hint: turn on the virtualization"), "{text}");
    }

    #[test]
    fn a_kvm_device_without_permission_names_the_group() {
        let text = HostError::OpenKvm(kvm_ioctls::Error::new(libc::EACCES)).to_string();
        assert!(text.contains("the group kvm"), "{text}");
        let text = HostError::OpenKvm(kvm_ioctls::Error::new(libc::EMFILE)).to_string();
        assert!(!text.contains("hint"), "{text}");
    }

    #[test]
    fn report_shows_missing_items() {
        let report = HostReport::evaluate(GOOD_KERNEL, GOOD_API, |_| 0);
        let text = report.to_string();
        assert_eq!(text.matches("MISSING").count(), REQUIREMENTS.len());
        assert!(text.contains("finish pending I/O and stop vCPUs"));
        // The numbers of the specification mean nothing to the user.
        assert!(!text.contains("S-V4") && !text.contains("SPEC"), "{text}");
    }
}
