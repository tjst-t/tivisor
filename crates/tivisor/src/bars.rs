//! Where the BARs of all PCI functions are (S-E4, S-F4, D-27).
//!
//! Nothing here changes the VM. `place` decides from the registers of all functions
//! which BARs respond, and `assign` chooses first addresses for guests without
//! firmware. `pci_layout` applies the result.

use std::collections::BTreeMap;
use std::fmt;

use crate::address_map::PciWindows;
use crate::bus::Space;
use crate::config_space::{Bar, BarKind};
use crate::pci::PciSlot;
use crate::range_map::AddressRange;

/// Names a BAR. The order decides which of several hidden BARs appears first, so it
/// must depend only on the configuration of the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BarId {
    /// Device number on bus 0.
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
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted<'a> {
    pub(crate) id: BarId,
    pub(crate) space: Space,
    pub(crate) address: u64,
    pub(crate) size: u64,
    /// The ranges that reach the bus of the function. The BAR must be completely inside
    /// one of them. On bus 0 these are the windows of the address map. Behind a bridge
    /// they are the parts of them that the bridge passes on.
    pub(crate) windows: &'a [AddressRange],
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
    /// The device that needs the most of them.
    pub slot: PciSlot,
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
        if matches!(self.kind, BarKind::Memory64 { .. }) {
            // The window can grow when RAM leaves more of the address space (S-F4).
            write!(f, " or give the VM less RAM")?;
        }
        Ok(())
    }
}

impl std::error::Error for BarsDoNotFit {}

/// Chooses an address for every BAR on bus 0, or tells why that is not possible (S-F4).
///
/// Each kind of BAR has its own window. The largest BARs come first, so that there are
/// no gaps between them.
pub(crate) fn assign(
    bars: &[(BarId, Bar)],
    windows: &PciWindows,
) -> Result<Vec<(BarId, u64)>, BarsDoNotFit> {
    let is_64 = |kind| matches!(kind, BarKind::Memory64 { .. });
    let mut addresses = Vec::new();
    for (window, belongs) in [
        (
            windows.memory_32,
            &(|kind| kind == BarKind::Memory32) as &dyn Fn(BarKind) -> bool,
        ),
        (windows.memory_64, &is_64),
        (Some(windows.ports), &|kind| kind == BarKind::Ports),
    ] {
        let mut bars: Vec<_> = bars.iter().filter(|(_, bar)| belongs(bar.kind)).collect();
        bars.sort_by_key(|(id, bar)| (std::cmp::Reverse(bar.size), *id));
        let Some((_, largest)) = bars.first() else {
            continue;
        };
        // 128 bits are enough for the sum of any number of BARs that can exist.
        let (start, end) = window.map_or((0, 0), |w| (w.start(), w.end()));
        let mut next = u128::from(start).next_multiple_of(largest.size.into());
        for (id, bar) in &bars {
            // Only used if everything is below the end of the window.
            addresses.push((*id, next as u64));
            next += u128::from(bar.size);
        }
        if next > u128::from(end) {
            let mut needs = BTreeMap::<PciSlot, u128>::new();
            for (id, bar) in &bars {
                *needs.entry(id.slot).or_default() += u128::from(bar.size);
            }
            let most = needs
                .iter()
                .max_by_key(|&(&slot, &size)| (size, std::cmp::Reverse(slot)));
            return Err(BarsDoNotFit {
                kind: largest.kind,
                missing: next - u128::from(end),
                slot: *most.expect("there is a BAR").0,
            });
        }
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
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
            windows: &WINDOWS,
        }
    }

    fn ports(slot: u8, address: u64, size: u64) -> Wanted<'static> {
        Wanted {
            space: Space::Ports,
            windows: &PORTS,
            ..memory(slot, address, size)
        }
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
                windows: &everything,
                ..memory(1, address, size)
            };
            let placement = place(&[bar], &Placement::default());
            assert_eq!(placement.state(bar.id), Some(BarState::Hidden));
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
        assert_eq!(step(&mut placement, &[large]), [(2, LOW)]);
        assert_eq!(step(&mut placement, &[small, large]), [(2, LOW)]);
        assert_eq!(step(&mut placement, &[small]), [(1, LOW + 5 * MIB)]);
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
            windows: &everything,
            ..memory(1, 0x1000, 0x100)
        };
        let placed = place_new(&[bar, ports(2, 0x1000, 0x100)]);
        assert_eq!(placed, [(1, 0x1000), (2, 0x1000)]);
    }

    #[test]
    fn a_bar_that_the_host_refused_stays_away_until_it_moves() {
        let mut placement = Placement::default();
        let (one, two) = (memory(1, LOW, MIB), memory(2, LOW, MIB));
        assert_eq!(step(&mut placement, &[one, two]), [(1, LOW)]);
        placement.set_failed(one.id);
        // It does not keep others away either.
        assert_eq!(step(&mut placement, &[one, two]), [(2, LOW)]);
        assert_eq!(step(&mut placement, &[one]), []);
        assert_eq!(placement.state(one.id), Some(BarState::Failed(LOW)));
        assert_eq!(
            placement.hidden().count(),
            0,
            "it does not wait for a place"
        );
        let moved = memory(1, HIGH, MIB);
        assert_eq!(step(&mut placement, &[moved]), [(1, HIGH)]);
        // Neither does the refusal come back.
        assert_eq!(step(&mut placement, &[one]), [(1, LOW)]);
        placement.set_failed(one.id);
        assert_eq!(step(&mut placement, &[]), []);
        assert_eq!(step(&mut placement, &[one]), [(1, LOW)]);
    }

    #[test]
    fn a_bridge_can_limit_what_reaches_a_bar() {
        // A bridge that passes on 2 MiB, and one that passes on nothing.
        let passed = [range(LOW + 2 * MIB, 2 * MIB)];
        let behind = |windows, address| Wanted {
            windows,
            ..memory(1, address, MIB)
        };
        assert_eq!(place_new(&[behind(&passed, LOW)]), []);
        let inside = LOW + 3 * MIB;
        assert_eq!(place_new(&[behind(&passed, inside)]), [(1, inside)]);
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
            assign(&bars, &windows).unwrap(),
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
                slot: 2.into()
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
