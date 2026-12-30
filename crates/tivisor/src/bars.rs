//! Where the BARs of all PCI functions are (S-E4, S-F4, D-27).
//!
//! Nothing here changes the VM. `place` decides from the registers of all functions
//! which BARs respond, and `pci_layout` applies the result. `assign` chooses first addresses for
//! guests without firmware, and tells before the start of the others whether firmware can.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use crate::address_map::{PAGE_SIZE, PciWindows};
use crate::bus::Space;
use crate::config_space::{Bar, BarKind, BridgeWindows};
use crate::pci_slot::PciSlot;
use crate::range_map::AddressRange;

/// Names a BAR. The order decides which of several hidden BARs appears first, so it
/// must depend only on the configuration of the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BarId {
    /// The place of its function.
    pub slot: PciSlot,
    /// Index of its first register, from 0 to 5.
    pub bar: u8,
}

impl fmt::Display for BarId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BAR {} of PCI slot {}", self.bar, self.slot)
    }
}

/// An enabled BAR, as the registers describe it.
#[derive(Debug, Clone)]
pub(crate) struct Wanted<'a> {
    pub(crate) id: BarId,
    pub(crate) space: Space,
    pub(crate) address: u64,
    pub(crate) size: u64,
    /// The ranges that reach the bus of the function. The BAR must be completely inside
    /// one of them. On bus 0 these are the windows of the address map. Behind a bridge
    /// they are the parts of them that the bridge passes on.
    pub(crate) windows: Cow<'a, [AddressRange]>,
}

/// What became of an enabled BAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarState {
    /// It responds at this range.
    Visible(AddressRange),
    /// It is outside the windows, or a visible BAR is in the way.
    Hidden,
    /// The host refused to register it at this address. It stays away until the guest
    /// chooses another address or disables it.
    Failed(u64),
}

/// The state of every enabled BAR.
///
/// The visible ranges never overlap. Together with the registers this is all that has
/// to be saved with a VM: [`place`] then gives the same result again (S-E6). A refused BAR
/// must stay [`BarState::Failed`] for that.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Placement(BTreeMap<BarId, (Space, BarState)>);

impl Placement {
    pub(crate) fn state(&self, id: BarId) -> Option<BarState> {
        Some(self.0.get(&id)?.1)
    }

    /// The BARs that respond, in the order of their IDs.
    pub(crate) fn visible(&self) -> impl Iterator<Item = (BarId, Space, AddressRange)> {
        self.0.iter().filter_map(|(&id, &(space, state))| {
            let BarState::Visible(range) = state else {
                return None;
            };
            Some((id, space, range))
        })
    }

    /// The BARs that respond here, but not at the same range in `other`.
    pub(crate) fn visible_only_here(&self, other: &Self) -> Vec<(BarId, Space, AddressRange)> {
        let differs = |id, range| other.state(id) != Some(BarState::Visible(range));
        let changed = self.visible().filter(|&(id, _, range)| differs(id, range));
        changed.collect()
    }

    /// The BARs that the guest enabled but that cannot respond.
    pub(crate) fn hidden(&self) -> impl Iterator<Item = BarId> {
        let bars = self.0.iter();
        bars.filter_map(|(&id, (_, state))| (*state == BarState::Hidden).then_some(id))
    }

    /// The BARs that the host refused.
    pub(crate) fn failed(&self) -> impl Iterator<Item = BarId> {
        let bars = self.0.iter();
        bars.filter_map(|(&id, (_, state))| matches!(state, BarState::Failed(_)).then_some(id))
    }

    /// Adds a BAR of a saved VM.
    pub(crate) fn insert(&mut self, id: BarId, space: Space, state: BarState) {
        self.0.insert(id, (space, state));
    }

    /// The first BAR whose state is another one in `other`.
    pub(crate) fn first_difference(&self, other: &Self) -> Option<BarId> {
        let ids = self.0.keys().chain(other.0.keys()).copied();
        ids.filter(|&id| self.state(id) != other.state(id)).min()
    }

    /// Records that the host refused to register a visible BAR.
    pub(crate) fn set_failed(&mut self, id: BarId) {
        if let Some((_, state)) = self.0.get_mut(&id)
            && let BarState::Visible(range) = *state
        {
            *state = BarState::Failed(range.start());
        }
    }
}

/// Decides which BARs respond (S-E4).
///
/// A BAR that responded at the same address in `previous` has priority over those that
/// moved, and then the order of the IDs counts. Because every BAR is aligned to its
/// size, one of two overlapping BARs contains the other, so there are no BARs of which
/// only a part responds.
pub(crate) fn place(wanted: &[Wanted], previous: &Placement) -> Placement {
    let mut order: Vec<_> = wanted
        .iter()
        .map(|bar| {
            let range = AddressRange::new(bar.address, bar.size).ok();
            let state = previous.state(bar.id);
            let stays = range.is_some_and(|r| state == Some(BarState::Visible(r)));
            (!stays, bar.id, bar, range)
        })
        .collect();
    order.sort_by_key(|&(moved, id, ..)| (moved, id));

    let mut taken: Vec<(Space, AddressRange)> = Vec::new();
    let mut states = BTreeMap::new();
    for (_, id, bar, range) in order {
        let fits = |range: &AddressRange| {
            let contains = |window: &AddressRange| window.contains(range.start(), range.len());
            let conflicts =
                |&(space, other): &(_, AddressRange)| space == bar.space && other.overlaps(*range);
            bar.windows.iter().any(contains) && !taken.iter().any(conflicts)
        };
        let state = if previous.state(id) == Some(BarState::Failed(bar.address)) {
            BarState::Failed(bar.address)
        } else if let Some(range) = range.filter(fits) {
            taken.push((bar.space, range));
            BarState::Visible(range)
        } else {
            BarState::Hidden
        };
        states.insert(id, (bar.space, state));
    }
    Placement(states)
}

/// The BARs of the VM need more addresses than there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarsDoNotFit {
    /// The kind of BARs for which there is no room.
    pub kind: BarKind,
    /// How many addresses are missing.
    pub missing: u128,
    /// The device that needs the most of them. That can be a port for hotplug, because of what it has
    /// for a device that comes later.
    pub slot: PciSlot,
    /// Whether some of them are for such ports.
    pub is_for_hotplug: bool,
    /// The most bytes of RAM with which all BARs would fit, if less RAM than now helps.
    pub most_ram: Option<u64>,
}

impl fmt::Display for BarsDoNotFit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let window = match self.kind {
            BarKind::Memory32 => "32-bit memory",
            BarKind::Memory64 { .. } => "64-bit memory",
            BarKind::Ports => "I/O port",
        };
        write!(
            f,
            "the PCI devices need {:#x} more {window} addresses than there are; the device in \
             slot {} needs the most; remove devices",
            self.missing, self.slot
        )?;
        if self.is_for_hotplug {
            write!(f, " or ports for hotplug")?;
        }
        match self.most_ram {
            Some(bytes) => write!(f, " or give the VM at most {} MiB of RAM", bytes >> 20),
            None => Ok(()),
        }
    }
}

impl std::error::Error for BarsDoNotFit {}

/// An address for every BAR.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Assignment {
    /// The address of each BAR.
    pub(crate) bars: Vec<(BarId, u64)>,
    /// The windows of the root ports that have any, by their device numbers.
    pub(crate) ports: BTreeMap<u8, BridgeWindows>,
}

/// What needs addresses in a VM.
#[derive(Debug, Clone, Default)]
pub(crate) struct Requirements {
    pub(crate) bars: Vec<(BarId, Bar)>,
    /// The device numbers of the root ports for hotplug. Each has windows also without a device.
    pub(crate) hotplug_ports: Vec<u8>,
}

/// How many addresses below 4 GiB a port for hotplug has at least, for BARs that are not prefetchable.
/// The firmware uses the same number (S-W2).
pub(crate) const RESERVED_32: u64 = 2 << 20;

/// The same for prefetchable BARs, in a VM with this window for them. The firmware calculates it from the
/// number of address bits, which is what the length of the window depends on (S-W2).
fn reserved_64(window: Option<AddressRange>) -> u64 {
    /// With this length and less, there is nothing.
    const NOT_ENOUGH: u64 = 32 << 30;
    let len = window.map_or(0, |window| window.len());
    match len.checked_next_power_of_two() {
        Some(len) if len > NOT_ENOUGH => len / 256,
        _ => 0,
    }
}

/// Whether a device with these BARs can come behind every port for hotplug that is empty.
///
/// All of them must fit into [`RESERVED_32`], also the prefetchable ones: some VMs have no window for
/// those, and a prefetchable BAR may be in the other window, but not the other way round.
pub(crate) fn fit_behind_empty_port(bars: impl Iterator<Item = Bar>) -> bool {
    // Powers of two leave no gaps, from the largest to the smallest.
    bars.map(|bar| u128::from(space_of(bar))).sum::<u128>() <= RESERVED_32.into()
}

/// Something that needs a part of a window of the VM: a BAR on bus 0, or a window of a root port.
#[derive(Debug, Default)]
struct Block {
    /// The BARs, from the largest to the smallest. Behind a port for hotplug, there can be none.
    bars: Vec<(BarId, Bar)>,
    /// The device number of the root port.
    port: Option<u8>,
    size: u128,
    alignment: u64,
    /// The size comes from the port, and not from its BARs.
    is_reserved: bool,
}

impl Block {
    /// `bars` has one BAR unless this is for a port. That gets at least `reserved` addresses, which are 0
    /// or a power of two. Either this or `bars` is not empty.
    ///
    /// Not the sum of both: the firmware uses the larger one (S-F4).
    fn new(port: Option<u8>, mut bars: Vec<(BarId, Bar)>, reserved: u64) -> Self {
        bars.sort_by_key(|(id, bar)| (std::cmp::Reverse(bar.size), *id));
        // 128 bits are enough for the sum of any number of BARs that can exist.
        let of_bars: u128 = bars.iter().map(|&(_, bar)| u128::from(space_of(bar))).sum();
        let mut size = of_bars.max(reserved.into());
        let largest = bars.first().map_or(0, |&(_, bar)| space_of(bar));
        let mut alignment = largest.max(reserved);
        if port.is_some() {
            size = u128::next_multiple_of(size, BridgeWindows::UNIT.into());
            alignment = alignment.max(BridgeWindows::UNIT);
        }
        Self {
            bars,
            port,
            size,
            alignment,
            is_reserved: of_bars < reserved.into(),
        }
    }

    /// Its largest BAR, or where that would be.
    fn first(&self) -> (PciSlot, u8) {
        match (self.bars.first(), self.port) {
            (Some((id, _)), _) => (id.slot, id.bar),
            (None, port) => (PciSlot::behind_port(port.unwrap_or_default(), 0), 0),
        }
    }

    /// How much is free behind it if the next one has the same alignment.
    fn gap(&self) -> u128 {
        self.size.next_multiple_of(self.alignment.into()) - self.size
    }
}

/// How many addresses a BAR takes. No other BAR shares a page of memory with it, as firmware does it
/// (S-F4).
fn space_of(bar: Bar) -> u64 {
    match bar.kind {
        BarKind::Ports => bar.size,
        BarKind::Memory32 | BarKind::Memory64 { .. } => bar.size.max(PAGE_SIZE),
    }
}

/// The windows of the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    Memory32,
    Memory64,
    Ports,
}

impl Window {
    /// Where a BAR has to be, for the rules of the firmware (S-F4): behind a root port, only a
    /// prefetchable one can be above 4 GiB.
    fn of(id: BarId, bar: Bar) -> Self {
        let is_on_bus_0 = id.slot.function().is_none();
        match bar.kind {
            BarKind::Ports => Self::Ports,
            BarKind::Memory64 { prefetchable } if prefetchable || is_on_bus_0 => Self::Memory64,
            BarKind::Memory32 | BarKind::Memory64 { .. } => Self::Memory32,
        }
    }
}

/// Chooses an address for every BAR, and the windows of all root ports, or tells why that is not
/// possible (S-F4). Each port for hotplug gets its addresses too, or nothing does. There are no I/O ports
/// behind a root port.
///
/// UEFI firmware chooses the addresses itself. For such a VM, only the question whether there is a
/// result counts, and the firmware must find one too then. `windows` are those that it uses, see
/// `Firmware::windows_for_bars`. An error never has
/// [`BarsDoNotFit::most_ram`].
///
/// Each kind of BAR has its own window. What has the largest alignment comes first, and of those with
/// the same one, what leaves the smallest gap. Without root ports there are no gaps.
///
/// If the reservations of the ports do not fit, the firmware would go on without them, and no device
/// could come later. So that is an error here (D-29).
pub(crate) fn assign(
    Requirements {
        bars,
        hotplug_ports,
    }: &Requirements,
    windows: &PciWindows,
) -> Result<Assignment, BarsDoNotFit> {
    let mut result = Assignment::default();
    for (window, which) in [
        (windows.memory_32, Window::Memory32),
        (windows.memory_64, Window::Memory64),
        (Some(windows.ports), Window::Ports),
    ] {
        let mut blocks = Vec::new();
        let mut behind_ports = BTreeMap::<u8, Vec<_>>::new();
        for &(id, bar) in bars
            .iter()
            .filter(|&&(id, bar)| Window::of(id, bar) == which)
        {
            match id.slot.function() {
                None => blocks.push(Block::new(None, vec![(id, bar)], 0)),
                Some(_) => behind_ports
                    .entry(id.slot.device())
                    .or_default()
                    .push((id, bar)),
            }
        }
        let reserved = match which {
            Window::Memory32 => RESERVED_32,
            Window::Memory64 => reserved_64(window),
            Window::Ports => 0,
        };
        if reserved != 0 {
            for &port in hotplug_ports {
                behind_ports.entry(port).or_default();
            }
        }
        let behind_ports = behind_ports.into_iter();
        blocks.extend(behind_ports.map(|(port, bars)| {
            let is_for_hotplug = hotplug_ports.contains(&port);
            Block::new(Some(port), bars, if is_for_hotplug { reserved } else { 0 })
        }));
        blocks.sort_by_key(|block| {
            (
                std::cmp::Reverse(block.alignment),
                block.gap(),
                block.first(),
            )
        });

        let (start, end) = window.map_or((0, 0), |w| (w.start(), w.end()));
        let mut next = u128::from(start);
        let mut ports = Vec::new();
        for block in &blocks {
            next = next.next_multiple_of(block.alignment.into());
            if let Some(port) = block.port {
                ports.push((port, next, block.size));
            }
            let mut address = next;
            for (id, bar) in &block.bars {
                // Only used if everything is below the end of the window.
                result.bars.push((*id, address as u64));
                address += u128::from(space_of(*bar));
            }
            next += block.size;
        }
        if next > u128::from(end) {
            let mut needs = BTreeMap::<PciSlot, u128>::new();
            for block in &blocks {
                if let Some(port) = block.port.filter(|_| block.is_reserved) {
                    needs.insert(PciSlot::on_bus_0(port), block.size);
                    continue;
                }
                for &(id, bar) in &block.bars {
                    *needs.entry(id.slot).or_default() += u128::from(space_of(bar));
                }
            }
            let most = needs
                .iter()
                .max_by_key(|&(&slot, &size)| (size, std::cmp::Reverse(slot)));
            let kind = match which {
                // Behind a root port, a 64-bit BAR can need such an address too.
                Window::Memory32 => BarKind::Memory32,
                Window::Memory64 => {
                    let first = blocks.first().and_then(|block| block.bars.first());
                    first.map_or(BarKind::Memory64 { prefetchable: true }, |(_, bar)| {
                        bar.kind
                    })
                }
                Window::Ports => BarKind::Ports,
            };
            return Err(BarsDoNotFit {
                kind,
                missing: next - u128::from(end),
                slot: *most.expect("something needs addresses").0,
                is_for_hotplug: blocks.iter().any(|block| block.is_reserved),
                most_ram: None,
            });
        }
        for (port, start, size) in ports {
            let range = AddressRange::new(start as u64, size as u64).ok();
            let of_port = result.ports.entry(port).or_default();
            match which {
                Window::Memory32 => of_port.memory_32 = range,
                Window::Memory64 => of_port.memory_64 = range,
                Window::Ports => {}
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::slice;

    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn range(start: u64, len: u64) -> AddressRange {
        AddressRange::new(start, len).unwrap()
    }

    fn id(slot: u8, bar: u8) -> BarId {
        let slot = slot.into();
        BarId { slot, bar }
    }

    const LOW: u64 = 0xc000_0000;
    const HIGH: u64 = 0x3000_0000_0000;
    const WINDOWS: [AddressRange; 2] = [
        AddressRange::constant(LOW, 512 * MIB),
        AddressRange::constant(HIGH, 1 << 44),
    ];
    const PORTS: [AddressRange; 1] = [AddressRange::constant(0x1000, 0xf000)];

    fn memory(slot: u8, address: u64, size: u64) -> Wanted<'static> {
        Wanted {
            id: id(slot, 0),
            space: Space::Memory,
            address,
            size,
            windows: Cow::Borrowed(&WINDOWS),
        }
    }

    fn ports(slot: u8, address: u64, size: u64) -> Wanted<'static> {
        Wanted {
            space: Space::Ports,
            windows: Cow::Borrowed(&PORTS),
            ..memory(slot, address, size)
        }
    }

    /// Without ports for hotplug.
    fn assign(bars: &[(BarId, Bar)], windows: &PciWindows) -> Result<Assignment, BarsDoNotFit> {
        assign_with(bars, &[], windows)
    }

    fn assign_with(
        bars: &[(BarId, Bar)],
        hotplug_ports: &[u8],
        windows: &PciWindows,
    ) -> Result<Assignment, BarsDoNotFit> {
        let needs = Requirements {
            bars: bars.to_vec(),
            hotplug_ports: hotplug_ports.to_vec(),
        };
        super::assign(&needs, windows)
    }

    /// Places the BARs. Returns the first address of those that respond.
    fn step(placement: &mut Placement, wanted: &[Wanted]) -> Vec<(u8, u64)> {
        *placement = place(wanted, placement);
        assert_eq!(place(wanted, placement), *placement, "it is stable");
        let visible = placement.visible();
        visible
            .map(|(id, _, r)| (id.slot.device(), r.start()))
            .collect()
    }

    fn place_new(wanted: &[Wanted]) -> Vec<(u8, u64)> {
        step(&mut Placement::default(), wanted)
    }

    #[test]
    fn a_bar_responds_only_if_a_window_contains_all_of_it() {
        let responds = |bar: Wanted| !place_new(&[bar]).is_empty();
        for (start, end) in [(LOW, LOW + 512 * MIB), (HIGH, HIGH + (1 << 44))] {
            assert!(responds(memory(1, start, MIB)));
            assert!(responds(memory(1, end - MIB, MIB)));
            assert!(!responds(memory(1, start - MIB, MIB)));
            assert!(!responds(memory(1, end, MIB)));
            assert!(!responds(memory(1, start - MIB, 2 * MIB)), "over the start");
            assert!(!responds(memory(1, end - MIB, 2 * MIB)), "over the end");
        }
        assert!(!responds(memory(1, 0, MIB)), "RAM");
        assert!(!responds(memory(1, 0xe000_0000, MIB)), "MMCONFIG");
        // Neither end of the BAR shows that it is larger than the window.
        assert!(!responds(memory(1, 0, 1 << 47)));

        assert!(responds(ports(1, 0x1000, 8)));
        assert!(responds(ports(1, 0xfff8, 8)));
        for address in [0, 0xcf8, 0xff8, 0x1_0000, 0xffff_fff8] {
            assert!(!responds(ports(1, address, 8)), "{address:#x}");
        }
    }

    #[test]
    fn an_address_that_overflows_is_hidden() {
        for (address, size) in [(u64::MAX - 0xfff, 0x1000), (1 << 63, 1 << 63)] {
            let everything = [range(0, u64::MAX)];
            let bar = Wanted {
                windows: Cow::Borrowed(&everything),
                ..memory(1, address, size)
            };
            let id = bar.id;
            let placement = place(&[bar], &Placement::default());
            assert_eq!(placement.state(id), Some(BarState::Hidden));
        }
    }

    #[test]
    fn two_bars_can_be_swapped() {
        let (a, b) = (LOW, LOW + MIB);
        let mut placement = Placement::default();
        let mut step = |x, y| step(&mut placement, &[memory(1, x, MIB), memory(2, y, MIB)]);
        assert_eq!(step(a, b), [(1, a), (2, b)]);
        // The BAR that stays has priority, whatever its slot is.
        assert_eq!(step(b, b), [(2, b)]);
        assert_eq!(step(b, a), [(1, b), (2, a)]);
        assert_eq!(step(b, b), [(1, b)]);
        assert_eq!(step(a, b), [(1, a), (2, b)]);
    }

    #[test]
    fn hidden_bars_appear_in_the_order_of_the_slots() {
        let mut placement = Placement::default();
        let bars = |four| {
            [
                memory(4, four, MIB),
                memory(3, LOW, MIB),
                memory(2, LOW, MIB),
            ]
        };
        assert_eq!(step(&mut placement, &bars(LOW)[..1]), [(4, LOW)]);
        assert_eq!(step(&mut placement, &bars(LOW)), [(4, LOW)]);
        assert_eq!(placement.hidden().count(), 2);
        assert_eq!(
            step(&mut placement, &bars(HIGH)),
            [(2, LOW), (4, HIGH)],
            "slot 2 is before slot 3"
        );
        // A disabled BAR is not in the list, and makes room.
        assert_eq!(
            step(&mut placement, &bars(HIGH)[..2]),
            [(3, LOW), (4, HIGH)]
        );
        assert_eq!(placement.hidden().count(), 0);
    }

    #[test]
    fn a_large_bar_and_a_small_one_inside_it_exclude_each_other() {
        let small = memory(1, LOW + 5 * MIB, MIB);
        let large = memory(2, LOW, 16 * MIB);
        let mut placement = Placement::default();
        assert_eq!(step(&mut placement, slice::from_ref(&large)), [(2, LOW)]);
        assert_eq!(
            step(&mut placement, &[small.clone(), large.clone()]),
            [(2, LOW)]
        );
        assert_eq!(
            step(&mut placement, slice::from_ref(&small)),
            [(1, LOW + 5 * MIB)]
        );
        assert_eq!(
            step(&mut placement, &[small, large]),
            [(1, LOW + 5 * MIB)],
            "the large one is hidden completely"
        );
    }

    #[test]
    fn memory_and_ports_do_not_conflict() {
        let everything = [range(0, 1 << 32)];
        let bar = Wanted {
            windows: Cow::Borrowed(&everything),
            ..memory(1, 0x1000, 0x100)
        };
        let placed = place_new(&[bar, ports(2, 0x1000, 0x100)]);
        assert_eq!(placed, [(1, 0x1000), (2, 0x1000)]);
    }

    #[test]
    fn a_bar_that_the_host_refused_stays_away_until_it_moves() {
        let mut placement = Placement::default();
        let (one, two) = (memory(1, LOW, MIB), memory(2, LOW, MIB));
        assert_eq!(
            step(&mut placement, &[one.clone(), two.clone()]),
            [(1, LOW)]
        );
        placement.set_failed(one.id);
        // It does not keep others away either.
        assert_eq!(
            step(&mut placement, &[one.clone(), two.clone()]),
            [(2, LOW)]
        );
        assert_eq!(step(&mut placement, slice::from_ref(&one)), []);
        assert_eq!(placement.state(one.id), Some(BarState::Failed(LOW)));
        assert_eq!(
            placement.hidden().count(),
            0,
            "it does not wait for a place"
        );
        let moved = memory(1, HIGH, MIB);
        assert_eq!(step(&mut placement, &[moved]), [(1, HIGH)]);
        // Neither does the refusal come back.
        assert_eq!(step(&mut placement, slice::from_ref(&one)), [(1, LOW)]);
        placement.set_failed(one.id);
        assert_eq!(step(&mut placement, &[]), []);
        assert_eq!(step(&mut placement, slice::from_ref(&one)), [(1, LOW)]);
    }

    #[test]
    fn a_bridge_can_limit_what_reaches_a_bar() {
        // A bridge that passes on 2 MiB, and one that passes on nothing.
        let passed = [range(LOW + 2 * MIB, 2 * MIB)];
        let behind = |windows, address| Wanted {
            windows: Cow::Borrowed(windows),
            ..memory(1, address, MIB)
        };
        assert_eq!(place_new(&[behind(&passed[..], LOW)]), []);
        let inside = LOW + 3 * MIB;
        assert_eq!(place_new(&[behind(&passed[..], inside)]), [(1, inside)]);
        assert_eq!(place_new(&[behind(&[], inside)]), []);
    }

    /// The rules of S-E4, checked on the result for arbitrary registers.
    #[test]
    fn random_placements_follow_the_rules() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        let sizes: Vec<u64> = (0..8).map(|_| MIB << random(4)).collect();
        let mut addresses = [LOW; 8];
        let mut placement = Placement::default();
        let mut hidden = 0;
        for _ in 0..20_000 {
            let changed = random(8) as usize;
            let base = [LOW - 8 * MIB, LOW, LOW + 504 * MIB, HIGH][random(4) as usize];
            addresses[changed] = (base + random(16) * MIB) & !(sizes[changed] - 1);
            let disabled = random(16) as usize;
            let wanted: Vec<_> = (0..8)
                .filter(|&i| i != disabled)
                .map(|i| memory(i as u8, addresses[i], sizes[i]))
                .collect();
            let before = placement.clone();
            step(&mut placement, &wanted);

            let visible: Vec<_> = placement.visible().map(|(id, _, r)| (id, r)).collect();
            for (n, (id, range)) in visible.iter().enumerate() {
                let slot = usize::from(id.slot.device());
                assert_eq!((range.start(), range.len()), (addresses[slot], sizes[slot]));
                assert!(
                    WINDOWS
                        .iter()
                        .any(|w| w.contains(range.start(), range.len()))
                );
                assert!(
                    visible[n + 1..]
                        .iter()
                        .all(|(_, other)| !range.overlaps(*other))
                );
            }
            for bar in &wanted {
                let range = range(bar.address, bar.size);
                let is_visible = visible.contains(&(bar.id, range));
                if before.state(bar.id) == Some(BarState::Visible(range)) {
                    assert!(is_visible, "a BAR that did not move keeps its place");
                }
                if !is_visible {
                    hidden += 1;
                    let in_window = WINDOWS.iter().any(|w| w.contains(bar.address, bar.size));
                    let blocked = visible.iter().any(|(_, other)| range.overlaps(*other));
                    assert!(!in_window || blocked, "nothing hides {bar:?}");
                }
            }
        }
        assert!(hidden > 1000, "the sequence is too tame");
    }

    fn windows(memory_64: Option<AddressRange>) -> PciWindows {
        PciWindows {
            memory_32: Some(range(LOW, 512 * MIB)),
            memory_64,
            ports: PORTS[0],
        }
    }

    fn bar(kind: BarKind, size: u64) -> Bar {
        Bar { kind, size }
    }

    const MEMORY_64: BarKind = BarKind::Memory64 { prefetchable: true };

    #[test]
    fn every_kind_of_bar_is_assigned_in_its_window() {
        let bars = [
            (id(1, 0), bar(BarKind::Memory32, 0x1000)),
            (id(1, 1), bar(BarKind::Ports, 8)),
            (id(1, 2), bar(MEMORY_64, GIB)),
            (id(2, 0), bar(BarKind::Memory32, 0x2000)),
            (id(2, 1), bar(BarKind::Ports, 0x100)),
            (
                id(2, 2),
                bar(
                    BarKind::Memory64 {
                        prefetchable: false,
                    },
                    16 * GIB,
                ),
            ),
            (id(3, 0), bar(BarKind::Memory32, 0x1000)),
        ];
        // The window begins at a multiple of 32 GiB only.
        let start = 32 * GIB;
        let windows = windows(Some(range(start, 32 * GIB - 0x1_0000)));
        assert_eq!(
            assign(&bars, &windows).unwrap().bars,
            [
                (id(2, 0), LOW),
                (id(1, 0), LOW + 0x2000),
                (id(3, 0), LOW + 0x3000),
                (id(2, 2), start),
                (id(1, 2), start + 16 * GIB),
                (id(2, 1), 0x1000),
                (id(1, 1), 0x1100),
            ]
        );
    }

    fn behind(port: u8, function: u8, bar: u8) -> BarId {
        let slot = PciSlot::behind_port(port, function);
        BarId { slot, bar }
    }

    /// The windows of a port are around the BARs of all its functions, and nothing else is in them.
    #[test]
    fn root_ports_get_windows_of_whole_mebibytes() {
        let not_prefetchable = BarKind::Memory64 {
            prefetchable: false,
        };
        let bars = [
            (id(1, 0), bar(BarKind::Memory32, 0x1000)),
            (id(1, 1), bar(MEMORY_64, MIB)),
            (behind(4, 0, 0), bar(BarKind::Memory32, 0x1000)),
            (behind(4, 0, 2), bar(MEMORY_64, 4 * MIB)),
            (behind(4, 1, 0), bar(not_prefetchable, MIB)),
            (behind(4, 1, 2), bar(MEMORY_64, 0x4000)),
            (behind(9, 0, 0), bar(BarKind::Memory32, 0x2000)),
            (behind(10, 0, 0), bar(BarKind::Memory32, 0x2000)),
        ];
        let result = assign(&bars, &windows(Some(range(32 * GIB, GIB)))).unwrap();
        let start = 32 * GIB;
        assert_eq!(
            result.bars,
            [
                // Two windows with the same alignment and gap, and then one with 2 MiB.
                (behind(4, 1, 0), LOW),
                (behind(4, 0, 0), LOW + MIB),
                (behind(9, 0, 0), LOW + 2 * MIB),
                (behind(10, 0, 0), LOW + 3 * MIB),
                (id(1, 0), LOW + 4 * MIB),
                (behind(4, 0, 2), start),
                (behind(4, 1, 2), start + 4 * MIB),
                (id(1, 1), start + 5 * MIB),
            ]
        );
        let low = |start, len| Some(range(LOW + start, len));
        let expected = [
            (
                4,
                BridgeWindows {
                    memory_32: low(0, 2 * MIB),
                    memory_64: Some(range(start, 5 * MIB)),
                },
            ),
            (
                9,
                BridgeWindows {
                    memory_32: low(2 * MIB, MIB),
                    memory_64: None,
                },
            ),
            (
                10,
                BridgeWindows {
                    memory_32: low(3 * MIB, MIB),
                    memory_64: None,
                },
            ),
        ];
        assert_eq!(result.ports, BTreeMap::from(expected));
        // The order in which the BARs are given makes no difference.
        let mut other = bars;
        other.reverse();
        assert_eq!(
            assign(&other, &windows(Some(range(start, GIB)))).unwrap(),
            result
        );
    }

    /// Also if a BAR on bus 0 is larger than those behind the port.
    #[test]
    fn a_window_begins_at_a_whole_mebibyte() {
        let on_bus_0 = (id(1, 0), bar(BarKind::Memory32, 0x2000));
        let port = (behind(4, 0, 0), bar(BarKind::Memory32, 0x1000));
        let result = assign(&[on_bus_0, port], &windows(None)).unwrap();
        assert_eq!(result.bars, [(port.0, LOW), (on_bus_0.0, LOW + MIB)]);
        assert_eq!(result.ports[&4].memory_32, Some(range(LOW, MIB)));
    }

    /// Another BAR in the same page could not be given to the guest without this one.
    #[test]
    fn each_bar_of_memory_has_its_own_pages() {
        let small = [(id(1, 0), 0x10), (id(2, 0), 0x800), (id(3, 0), 0x2000)];
        let bars = small.map(|(id, size)| (id, bar(BarKind::Memory32, size)));
        let start = |id: BarId| match id.slot.device() {
            3 => LOW,
            1 => LOW + 0x2000,
            _ => LOW + 0x3000,
        };
        let expected = [id(3, 0), id(1, 0), id(2, 0)].map(|id| (id, start(id)));
        assert_eq!(assign(&bars, &windows(None)).unwrap().bars, expected);
        // Behind a port too, and all of them count.
        let functions = (0..8).flat_map(|f| (0..6).map(move |b| behind(4, f, b)));
        let bars: Vec<_> = functions
            .map(|id| (id, bar(BarKind::Memory32, 0x100)))
            .collect();
        let result = assign(&bars, &windows(None)).unwrap().bars;
        let addresses: Vec<_> = result.into_iter().map(|(_, address)| address).collect();
        let pages: Vec<_> = (0..48).map(|page| LOW + page * 0x1000).collect();
        assert_eq!(addresses, pages);
        let large = (id(1, 0), bar(BarKind::Memory32, 512 * MIB));
        let error = assign(&[bars[0], large], &windows(None)).unwrap_err();
        assert_eq!(error.missing, MIB.into());
        // Ports have no pages.
        let bars = [(1, 8), (2, 8)].map(|(slot, size)| (id(slot, 1), bar(BarKind::Ports, size)));
        let result = assign(&bars, &windows(None)).unwrap().bars;
        assert_eq!(result, [(id(1, 1), 0x1000), (id(2, 1), 0x1008)]);
    }

    #[test]
    fn the_advice_about_ram_comes_only_if_it_helps() {
        let not_enough = BarsDoNotFit {
            kind: MEMORY_64,
            missing: 1,
            slot: 5.into(),
            is_for_hotplug: false,
            most_ram: None,
        };
        let error = not_enough;
        assert!(error.to_string().ends_with("; remove devices"), "{error}");
        let most_ram = Some(2 * GIB);
        let error = BarsDoNotFit { most_ram, ..error }.to_string();
        let advice = "; remove devices or give the VM at most 2048 MiB of RAM";
        assert!(error.ends_with(advice), "{error}");
        let error = BarsDoNotFit {
            is_for_hotplug: true,
            ..not_enough
        };
        let advice = "; remove devices or ports for hotplug";
        assert!(error.to_string().ends_with(advice), "{error}");
    }

    /// Each port for hotplug has windows for a device that comes later, and those of a device that is
    /// there already count in them.
    #[test]
    fn ports_for_hotplug_have_windows_without_devices() {
        let start = 512 * GIB;
        let windows = |len| windows(Some(range(start, len - 0x1_0000)));
        // 7 and 8 are empty, 9 needs less than it has, and 10 more. 4 is another kind of port.
        let bars = [
            (behind(9, 0, 0), bar(BarKind::Memory32, 0x1000)),
            (behind(9, 0, 2), bar(MEMORY_64, 0x1_0000)),
            (behind(10, 0, 0), bar(BarKind::Memory32, 4 * MIB)),
            (behind(10, 0, 1), bar(BarKind::Memory32, 0x1000)),
            (behind(10, 0, 2), bar(MEMORY_64, 4 * GIB)),
            (behind(4, 0, 2), bar(MEMORY_64, 0x1_0000)),
        ];
        let ports = [7, 8, 9, 10];
        // 256 GiB, so 1 GiB for each.
        let result = assign_with(&bars, &ports, &windows(256 * GIB)).unwrap();
        let low = |offset, len| Some(range(LOW + offset * MIB, len * MIB));
        let high = |offset, len| Some(range(start + offset, len));
        let expected = [
            (4, None, high(7 * GIB, MIB)),
            (7, low(6, 2), high(4 * GIB, GIB)),
            (8, low(8, 2), high(5 * GIB, GIB)),
            (9, low(10, 2), high(6 * GIB, GIB)),
            (10, low(0, 5), high(0, 4 * GIB)),
        ];
        let expected = expected.map(|(port, memory_32, memory_64)| {
            let windows = BridgeWindows {
                memory_32,
                memory_64,
            };
            (port, windows)
        });
        assert_eq!(result.ports, BTreeMap::from(expected));
        assert!(result.bars.contains(&(behind(9, 0, 2), start + 6 * GIB)));

        // With 32 GiB and less, there are no windows for 64-bit BARs that come later (S-W2).
        for (len, reserved) in [
            (32 * GIB, None),
            (64 * GIB, Some(256 * MIB)),
            (1 << 44, Some(64 * GIB)),
        ] {
            let result = assign_with(&[], &ports, &windows(len)).unwrap();
            assert_eq!(result.ports.len(), ports.len());
            for (i, windows) in result.ports.into_values().enumerate() {
                assert_eq!(windows.memory_32, low(i as u64 * 2, 2));
                assert_eq!(
                    windows.memory_64,
                    reserved.and_then(|len| high(i as u64 * len, len))
                );
            }
        }
        // No window at all.
        let result = assign_with(&[], &[7], &self::windows(None)).unwrap();
        assert_eq!(result.ports[&7].memory_64, None);
    }

    /// The firmware would leave the reservations out and go on. So they count here, whatever else is the
    /// largest.
    #[test]
    fn what_ports_for_hotplug_reserve_must_fit() {
        let fill = |sizes: &[u64]| -> Vec<_> {
            let bars = (0..).zip(sizes);
            bars.map(|(i, &size)| (id(1 + i / 6, i % 6), bar(BarKind::Memory32, size * MIB)))
                .collect()
        };
        // Below 4 GiB are 512 MiB. The ports take the last 4 of them, and everything is full.
        let largest = vec![256, 128, 64, 32, 16, 8, 4];
        let smallest = vec![1; 60];
        let mut rest = largest[..3].to_vec();
        rest.extend(&smallest);
        let same = [&[256, 128, 64][..], &[2; 30]].concat();
        for sizes in [largest, rest, same] {
            let bars = fill(&sizes);
            let taken: u64 = sizes.iter().sum();
            assert_eq!(taken % 4, 0);
            assert!(assign_with(&bars, &[30, 29], &windows(None)).is_ok());
            // One more port, although all BARs fit.
            let ports: Vec<_> = (0..=(512 - taken) / 2).map(|i| 30 - i as u8).collect();
            assert!(assign_with(&bars, &ports[1..], &windows(None)).is_ok());
            assert!(assign(&bars, &windows(None)).is_ok());
            let error = assign_with(&bars, &ports, &windows(None)).unwrap_err();
            assert_eq!(
                (error.kind, error.missing),
                (BarKind::Memory32, (2 * MIB).into())
            );
            assert!(error.is_for_hotplug);
            assert_eq!(error.slot, 1.into());
        }
        // Only small BARs: the port is what needs the most.
        let bars: Vec<_> = (1..=30)
            .flat_map(|slot| {
                (0..6).map(move |index| (id(slot, index), bar(BarKind::Memory32, 0x1000)))
            })
            .collect();
        let small = PciWindows {
            memory_32: Some(range(LOW, 2 * MIB)),
            ..windows(None)
        };
        assert!(assign(&bars, &small).is_ok());
        assert!(assign_with(&[], &[31], &small).is_ok());
        let error = assign_with(&bars, &[31], &small).unwrap_err();
        assert_eq!(
            (error.slot, error.missing),
            (31.into(), (180 * 0x1000_u32).into())
        );

        // The same above 4 GiB, where 256 GiB have 1 GiB for each port.
        let high = windows(Some(range(512 * GIB, 256 * GIB)));
        for size in [128 * GIB, GIB, MIB] {
            let place = id(1, 0);
            let mut bars = vec![(place, bar(MEMORY_64, size))];
            // Everything but this BAR and one port.
            let rest = 256 * GIB - GIB - size.next_multiple_of(GIB);
            let rest = (0..64).map(|bit| 1 << bit).filter(|size| rest & size != 0);
            bars.extend(
                (2..)
                    .zip(rest)
                    .map(|(slot, size)| (id(slot, 0), bar(MEMORY_64, size))),
            );
            assert!(assign_with(&bars, &[30], &high).is_ok(), "{size:#x}");
            assert!(assign(&bars, &high).is_ok());
            let error = assign_with(&bars, &[30, 29], &high).unwrap_err();
            assert!(error.is_for_hotplug);
            assert_eq!(error.kind, MEMORY_64);
        }
    }

    #[test]
    fn a_device_that_comes_later_must_fit_behind_every_port() {
        let fit = |bars: &[Bar]| fit_behind_empty_port(bars.iter().copied());
        assert!(fit(&[]));
        assert!(fit(&[bar(MEMORY_64, 0x1_0000)]));
        assert!(fit(&[bar(MEMORY_64, MIB), bar(BarKind::Memory32, MIB)]));
        assert!(!fit(&[
            bar(MEMORY_64, 2 * MIB),
            bar(BarKind::Memory32, 0x10)
        ]));
        // Each has pages of its own.
        assert!(fit(&[
            bar(BarKind::Memory32, MIB),
            bar(BarKind::Memory32, 0x10)
        ]));
        assert!(!fit(&[bar(MEMORY_64, 4 * MIB)]));
        assert!(!fit(&[bar(MEMORY_64, 1 << 63), bar(MEMORY_64, 1 << 63)]));
    }

    /// What a port rounds up needs addresses, too.
    #[test]
    fn windows_of_root_ports_must_fit() {
        let bars = |size| {
            [
                (behind(4, 0, 0), bar(BarKind::Memory32, 0x1000)),
                (behind(9, 1, 2), bar(BarKind::Memory32, size)),
            ]
        };
        assert!(assign(&bars(256 * MIB), &windows(None)).is_ok());
        let error = assign(&bars(512 * MIB), &windows(None)).unwrap_err();
        let expected = BarsDoNotFit {
            kind: BarKind::Memory32,
            missing: MIB.into(),
            slot: PciSlot::behind_port(9, 1),
            is_for_hotplug: false,
            most_ram: None,
        };
        assert_eq!(error, expected);
        // A 64-bit BAR that is not prefetchable needs a low address behind a port, but not on bus 0.
        let kind = BarKind::Memory64 {
            prefetchable: false,
        };
        let high = windows(Some(range(32 * GIB, 32 * GIB)));
        assert!(assign(&[(id(1, 0), bar(kind, GIB))], &high).is_ok());
        let error = assign(&[(behind(1, 0, 0), bar(kind, GIB))], &high).unwrap_err();
        assert_eq!(error.kind, BarKind::Memory32);
        // The sum of everything that can exist does not overflow.
        let all = (1..32).flat_map(|port| (0..8).map(move |function| (port, function)));
        let all: Vec<_> = all
            .flat_map(|(port, function)| [0, 2, 4].map(|bar| behind(port, function, bar)))
            .map(|id| (id, bar(MEMORY_64, 1 << 63)))
            .collect();
        let error = assign(&all, &high).unwrap_err();
        // The first one cannot begin at the start of the window.
        let end = (1 + 31 * 24_u128) << 63;
        assert_eq!(error.missing, end - u128::from(64 * GIB));
    }

    #[test]
    fn bars_must_fit_exactly() {
        let small = (id(1, 0), bar(BarKind::Memory32, 0x1000));
        let large = |size| (id(2, 0), bar(BarKind::Memory32, size));
        let windows = windows(None);
        assert!(assign(&[large(512 * MIB)], &windows).is_ok());
        assert_eq!(
            assign(&[small, large(512 * MIB)], &windows).unwrap_err(),
            BarsDoNotFit {
                kind: BarKind::Memory32,
                missing: 0x1000,
                slot: 2.into(),
                is_for_hotplug: false,
                most_ram: None,
            }
        );
        // The window does not begin at a multiple of 2 GiB, so it has no use for this.
        let error = assign(&[large(2 * GIB)], &windows).unwrap_err();
        assert_eq!(error.missing, u128::from(6 * GIB - 0xe000_0000));

        // The BAR would end at the last address of the address space.
        let top = range(48 << 40, (16 << 40) - 0x1_0000);
        let bars = [(id(7, 2), bar(MEMORY_64, 16 << 40))];
        let error = assign(&bars, &self::windows(Some(top))).unwrap_err();
        assert_eq!((error.missing, error.slot), (0x1_0000, 7.into()));

        let bars = [(id(7, 2), bar(MEMORY_64, GIB))];
        let error = assign(&bars, &windows).unwrap_err();
        assert_eq!(error.missing, GIB.into(), "there is no window at all");
        assert!(error.to_string().contains("slot 7"), "{error}");
    }

    #[test]
    fn huge_bars_do_not_overflow_the_check() {
        let bars: Vec<_> = (1..32)
            .map(|slot| (id(slot, 0), bar(MEMORY_64, 1 << 63)))
            .collect();
        let windows = windows(Some(range(32 * GIB, 32 * GIB)));
        let error = assign(&bars, &windows).unwrap_err();
        assert_eq!(error.missing, (32_u128 << 63) - u128::from(64 * GIB));
        assert_eq!(error.slot, 1.into());
    }
}
