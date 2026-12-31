//! Power management with the fixed registers of ACPI (S-A2, S-A4, D-17).
//!
//! The register layout comes from the ACPI specification, chapter 4.8.3. The machine is
//! always in ACPI mode, so there is no SMI command port and SCI_EN always reads as 1.
//! The register block for general-purpose events comes from chapter 4.8.4.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::device_state::InvalidState;
use crate::hotplug_registers::HotplugRegisters;
use crate::interrupts::{Interrupts, IrqLine};
use crate::pm_timer::{self, PmTimer};
use crate::saved::format::record;

/// Ports of the status register and, after it, the enable register.
pub(crate) const PM1_EVENT: u16 = 0x600;
pub(crate) const PM1_EVENT_LEN: u8 = 4;
/// Port of the control register.
pub(crate) const PM1_CONTROL: u16 = PM1_EVENT + PM1_EVENT_LEN as u16;
pub(crate) const PM1_CONTROL_LEN: u8 = 2;
/// Port of the timer. Firmware does not look for it elsewhere (S-F2).
pub(crate) const PM_TIMER: u16 = 0x608;
/// Ports of the status register for general-purpose events and, after it, the enable
/// register. Firmware expects no other registers here.
pub(crate) const EVENT_BLOCK: u16 = 0x620;
pub(crate) const EVENT_BLOCK_LEN: u8 = 4;
/// Command port of the keyboard controller. There is none, but its command to reset the
/// machine works (S-F2).
const KEYBOARD_COMMAND: u16 = 0x64;
/// Interrupt input of the SCI, which is level-triggered.
pub(crate) const SCI_INPUT: u8 = 9;
/// Sleep type that turns the power off. The ACPI tables tell it to the guest.
pub(crate) const SLEEP_TYPE_S5: u8 = 0;

/// Size of all registers.
const LEN: usize = (PM1_EVENT_LEN + PM1_CONTROL_LEN) as usize;

// Bits of the status and enable registers.
const GLOBAL_LOCK: u16 = 1 << 5;
const POWER_BUTTON: u16 = 1 << 8;
const REAL_TIME_CLOCK: u16 = 1 << 10;
/// Events that can be enabled. Only the power button raises one: no firmware shares the
/// global lock, and the clock has no alarm. But guests check that they can enable them,
/// Linux even though the ACPI tables say that the clock has no event.
const EVENTS: u16 = GLOBAL_LOCK | POWER_BUTTON | REAL_TIME_CLOCK;

// Bits of the control register.
const SCI_ENABLE: u16 = 1 << 0;
const BUS_MASTER_RELOAD: u16 = 1 << 1;
const SLEEP_TYPE_SHIFT: u32 = 10;
const SLEEP_TYPE: u16 = 0b111 << SLEEP_TYPE_SHIFT;
/// The bits that keep what the guest writes.
const CONTROL_STORED: u16 = BUS_MASTER_RELOAD | SLEEP_TYPE;
/// Always reads as 0.
const SLEEP_ENABLE: u16 = 1 << 13;

/// A reason to tell the guest something through the ACPI tables. The value is the number of
/// the event, which guests see: it is the bit in the registers and in the name of the AML
/// method. S-A2 has the list of all numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum GeneralEvent {
    /// The VM Generation ID has changed.
    GenerationId = 0,
    /// A device has come, or shall go. Only a VM with a root port for hotplug has this event.
    Hotplug = 1,
}

impl GeneralEvent {
    pub(crate) const fn bit(self) -> u16 {
        1 << self as u8
    }
}

/// The bits of the events that every VM has. The guest cannot enable others.
const COMMON_EVENTS: u16 = GeneralEvent::GenerationId.bit();
/// The bits of the events that a VM can have.
const POSSIBLE_EVENTS: u16 = COMMON_EVENTS | GeneralEvent::Hotplug.bit();

/// The state of the power management, for saving and restoring a VM. The timer belongs to the
/// clocks of the VM ([`Vm::clocks`](crate::vm::Vm::clocks)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerState {
    /// The PM1 registers.
    pub pm1: Pm1State,
    /// The registers for general-purpose events.
    pub general: GeneralEventState,
}

record!(PowerState {
    pm1: Pm1State,
    general: GeneralEventState,
});

/// The registers for general-purpose events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeneralEventState {
    /// The events that have happened.
    pub status: u16,
    /// The events that cause an interrupt.
    pub enable: u16,
}

record!(GeneralEventState {
    status: u16,
    enable: u16,
} check |state: &GeneralEventState| GeneralRegisters::from_state(state, POSSIBLE_EVENTS).map(drop));

/// The state of the PM1 registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pm1State {
    /// The events that have happened.
    pub status: u16,
    /// The events that cause an interrupt.
    pub enable: u16,
    /// The control register, without the bits that are always 0 or 1.
    pub control: u16,
}

record!(Pm1State {
    status: u16,
    enable: u16,
    control: u16,
} check |state: &Pm1State| Registers::from_state(state).map(drop));

/// What the guest asked for with a write.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    PowerOff,
    /// A sleep type that is not offered (S-A5). It has no effect.
    Unsupported(u8),
}

/// The PM1 registers.
#[derive(Debug, Default)]
struct Registers {
    status: u16,
    enable: u16,
    control: u16,
}

impl Registers {
    fn state(&self) -> Pm1State {
        // Names all fields, so that none can be forgotten.
        let &Self {
            status,
            enable,
            control,
        } = self;
        Pm1State {
            status,
            enable,
            control,
        }
    }

    fn from_state(state: &Pm1State) -> Result<Self, InvalidState> {
        // Names all fields, so that none can be forgotten.
        let &Pm1State {
            status,
            enable,
            control,
        } = state;
        InvalidState::check(
            "power management",
            &[
                // Nothing raises another event.
                (status & !POWER_BUTTON == 0, "status"),
                (enable & !EVENTS == 0, "enabled events"),
                (control & !CONTROL_STORED == 0, "control"),
            ],
        )?;
        Ok(Self {
            status,
            enable,
            control,
        })
    }

    fn read(&self, offset: usize, data: &mut [u8]) {
        let control = self.control | SCI_ENABLE;
        read_words(&[self.status, self.enable, control], offset, data);
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Option<Request> {
        // Bytes that are not written keep their value. For the status, where writing 1
        // clears a bit, that is 0.
        let words = [0, self.enable, self.control];
        let [cleared, enable, control] = write_words(words, offset, data);
        self.status &= !cleared;
        self.enable = enable & EVENTS;
        self.control = control & CONTROL_STORED;
        // No other bit matters, not even SCI_EN, which firmware can write as 0.
        let sleep_type = ((control & SLEEP_TYPE) >> SLEEP_TYPE_SHIFT) as u8;
        (control & SLEEP_ENABLE != 0).then_some(match sleep_type {
            SLEEP_TYPE_S5 => Request::PowerOff,
            other => Request::Unsupported(other),
        })
    }

    fn sci(&self) -> bool {
        self.status & self.enable != 0
    }
}

/// The registers for general-purpose events. They work like the first two PM1 registers.
#[derive(Debug, Default)]
struct GeneralRegisters {
    status: u16,
    enable: u16,
}

impl GeneralRegisters {
    fn state(&self) -> GeneralEventState {
        // Names all fields, so that none can be forgotten.
        let &Self { status, enable } = self;
        GeneralEventState { status, enable }
    }

    /// `events` are those that the VM has.
    fn from_state(state: &GeneralEventState, events: u16) -> Result<Self, InvalidState> {
        // Names all fields, so that none can be forgotten.
        let &GeneralEventState { status, enable } = state;
        InvalidState::check(
            "general-purpose events",
            &[
                (status & !events == 0, "status"),
                (enable & !events == 0, "enabled events"),
            ],
        )?;
        Ok(Self { status, enable })
    }

    fn read(&self, offset: usize, data: &mut [u8]) {
        read_words(&[self.status, self.enable], offset, data);
    }

    fn write(&mut self, offset: usize, data: &[u8], events: u16) {
        let [cleared, enable] = write_words([0, self.enable], offset, data);
        self.status &= !cleared;
        self.enable = enable & events;
    }

    fn sci(&self) -> bool {
        self.status & self.enable != 0
    }
}

/// Reads registers of 16 bits with an access of any width.
fn read_words(words: &[u16], offset: usize, data: &mut [u8]) {
    let bytes = words.iter().flat_map(|word| word.to_le_bytes());
    for (to, from) in data.iter_mut().zip(bytes.skip(offset)) {
        *to = from;
    }
}

/// The registers after an access of any width. Bytes that are not written keep their value.
fn write_words<const N: usize>(words: [u16; N], offset: usize, data: &[u8]) -> [u16; N] {
    let mut bytes = words.map(u16::to_le_bytes);
    let changed = bytes.as_flattened_mut().iter_mut().skip(offset);
    for (to, from) in changed.zip(data) {
        *to = *from;
    }
    bytes.map(u16::from_le_bytes)
}

struct State {
    registers: Registers,
    general: GeneralRegisters,
    /// The bits of the general-purpose events that this VM has.
    general_events: u16,
    /// The guest has asked for a sleep type that is not offered. The operator knows it.
    sleep_reported: bool,
    sci: IrqLine,
}

/// The power management of a VM.
///
/// It keeps the VM alive like every device with an [`IrqLine`], so whoever controls the
/// VM has to drop it when the VM ends.
pub struct PowerManagement {
    state: Mutex<State>,
    timer: Arc<PmTimer>,
    /// Only a VM with a root port for hotplug has these. Weak, because they have this value too.
    hotplug: OnceLock<Weak<HotplugRegisters>>,
}

impl fmt::Debug for PowerManagement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PowerManagement").finish_non_exhaustive()
    }
}

impl PowerManagement {
    /// Creates the registers, the timer and the port 0x64, and makes them available to the
    /// guest. Every VM needs this once, because the ACPI tables describe them.
    pub fn attach(interrupts: &Interrupts, editor: &mut BusEditor) -> Result<Arc<Self>, BusError> {
        let sci = interrupts
            .line(SCI_INPUT)
            .expect("the IOAPIC has an input for the SCI");
        let device = Arc::new(Self::new(sci, interrupts.pm_timer()));
        editor.add_ports(PM1_EVENT, LEN as u32, Arc::<Self>::clone(&device))?;
        let general = Arc::new(GeneralEventBlock(Arc::clone(&device)));
        editor.add_ports(EVENT_BLOCK, EVENT_BLOCK_LEN.into(), general)?;
        // A device of its own, so that reading it never waits for the lock above (S-A2).
        editor.add_ports(PM_TIMER, pm_timer::LEN.into(), device.timer())?;
        editor.add_ports(KEYBOARD_COMMAND, 1, Arc::new(KeyboardReset))?;
        editor.power = Arc::downgrade(&device);
        Ok(device)
    }

    fn new(sci: IrqLine, timer: Arc<PmTimer>) -> Self {
        Self {
            state: Mutex::new(State {
                registers: Registers::default(),
                general: GeneralRegisters::default(),
                general_events: COMMON_EVENTS,
                sci,
                sleep_reported: false,
            }),
            timer,
            hotplug: OnceLock::new(),
        }
    }

    /// Lets the guest use the event for hotplug, before any vCPU has run.
    pub(crate) fn connect_hotplug(&self, registers: Weak<HotplugRegisters>) {
        if self.hotplug.set(registers).is_ok() {
            self.lock().general_events |= GeneralEvent::Hotplug.bit();
        }
    }

    fn hotplug(&self) -> Option<Arc<HotplugRegisters>> {
        self.hotplug.get()?.upgrade()
    }

    /// The timer. It belongs to the clocks of the VM ([`Vm::clocks`](crate::vm::Vm::clocks)).
    fn timer(&self) -> Arc<PmTimer> {
        Arc::clone(&self.timer)
    }

    /// Takes the state while all vCPUs are stopped. Events can still happen afterwards, for
    /// example the power button, which are then not part of the state.
    pub fn state(&self) -> PowerState {
        let state = self.lock();
        PowerState {
            pm1: state.registers.state(),
            general: state.general.state(),
        }
    }

    /// Continues with a state, before any vCPU has run. This also sets the interrupt line. The registers
    /// for hotplug must have their state already.
    pub fn set_state(&self, state: &PowerState) -> Result<(), InvalidState> {
        let PowerState { pm1, general } = state;
        let registers = Registers::from_state(pm1)?;
        let mut state = self.lock();
        let general = GeneralRegisters::from_state(general, state.general_events)?;
        // Whoever allows the event has allowed it once.
        let is_enabled = general.enable & GeneralEvent::Hotplug.bit() != 0;
        let was_ready = self.hotplug().is_some_and(|h| h.guest_was_ready());
        InvalidState::check(
            "general-purpose events",
            &[(was_ready || !is_enabled, "the event for hotplug")],
        )?;
        state.registers = registers;
        state.general = general;
        state.update_sci();
        Ok(())
    }

    /// Presses the power button, which asks the guest to shut down.
    ///
    /// The guest decides what it does and when. The request is lost if the guest is not
    /// ready for it, for example early during boot, and pressing again before the guest
    /// has noticed the first time has no effect.
    pub fn press_power_button(&self) {
        let mut state = self.lock();
        state.registers.status |= POWER_BUTTON;
        state.update_sci();
    }

    /// Presses the power button if the guest has enabled its event. Returns whether it has. If
    /// not, nothing changes, and the guest does not find an old request later.
    pub(crate) fn press_enabled_power_button(&self) -> bool {
        let mut state = self.lock();
        let is_enabled = state.registers.enable & POWER_BUTTON != 0;
        if is_enabled {
            state.registers.status |= POWER_BUTTON;
            state.update_sci();
        }
        is_enabled
    }

    /// Tells the guest about an event. If the guest has not noticed the last one of the same
    /// kind yet, it only sees one. It sees an event that is not enabled when it enables it,
    /// unless it clears it first.
    pub(crate) fn raise(&self, event: GeneralEvent) {
        self.raise_if(event, || true);
    }

    /// Raises the event if `change` returns true. The guest cannot clear or enable an event meanwhile, so
    /// what `change` does and the event are one step for it. `change` must not lock anything here.
    pub(crate) fn raise_if(&self, event: GeneralEvent, change: impl FnOnce() -> bool) -> bool {
        let mut state = self.lock();
        let is_raised = change();
        if is_raised {
            state.general.status |= event.bit();
            state.update_sci();
        }
        is_raised
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Until the result is dropped, no event can happen.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> impl Drop + '_ {
        self.lock()
    }
}

impl State {
    fn update_sci(&mut self) {
        self.sci.set(self.registers.sci() || self.general.sci());
    }
}

impl Device for PowerManagement {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.lock().registers.read(offset as usize, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut state = self.lock();
        let request = state.registers.write(offset as usize, data);
        state.update_sci();
        match request? {
            Request::PowerOff => Some(ConfigChange::PowerOff),
            Request::Unsupported(sleep_type) => {
                let reported = std::mem::replace(&mut state.sleep_reported, true);
                (!reported).then_some(ConfigChange::IgnoredSleep(sleep_type))
            }
        }
    }
}

/// The registers for general-purpose events. They share the interrupt with the PM1 registers,
/// and therefore the lock.
struct GeneralEventBlock(Arc<PowerManagement>);

impl Device for GeneralEventBlock {
    fn read(&self, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        self.0.lock().general.read(offset as usize, data);
        None
    }

    fn write(&self, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        const HOTPLUG: u16 = GeneralEvent::Hotplug.bit();
        let mut state = self.0.lock();
        let was_enabled = state.general.enable & HOTPLUG != 0;
        let events = state.general_events;
        state.general.write(offset as usize, data, events);
        if state.general.enable & HOTPLUG != 0
            && let Some(hotplug) = self.0.hotplug()
        {
            // A guest usually clears all events before it enables one, and with them those that it has
            // not seen. So what it has to do is an event again.
            let is_pending = hotplug.guest_is_ready();
            if is_pending && !was_enabled {
                state.general.status |= HOTPLUG;
            }
        }
        state.update_sci();
        None
    }
}

/// The port of a keyboard controller that does not exist. It reads as all ones, as
/// without a device. It has no state.
struct KeyboardReset;

impl Device for KeyboardReset {
    fn read(&self, _: u64, _: &mut [u8]) -> Option<ConfigChange> {
        None
    }

    fn write(&self, _: u64, data: &[u8]) -> Option<ConfigChange> {
        /// Pulses the output that is connected to the reset input of the CPU.
        const PULSE_RESET: u8 = 0xfe;
        (data == [PULSE_RESET]).then_some(ConfigChange::Reset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address_map::AddressMap;
    use crate::bus::{Bus, DeviceBus};
    use crate::host::Host;
    use crate::topology::Topology;
    use crate::vm::VmBuilder;

    const STATUS: usize = 0;
    const ENABLE: usize = 2;
    const CONTROL: usize = 4;
    const POWER_OFF: u16 = SLEEP_ENABLE | (SLEEP_TYPE_S5 as u16) << 10;

    fn read(registers: &Registers, offset: usize) -> u16 {
        let mut data = [0xff; 2];
        registers.read(offset, &mut data);
        u16::from_le_bytes(data)
    }

    fn write(registers: &mut Registers, offset: usize, value: u16) -> Option<Request> {
        registers.write(offset, &value.to_le_bytes())
    }

    /// Registers after the button was pressed, with the event enabled or not.
    fn pressed(enable: u16) -> Registers {
        Registers {
            status: POWER_BUTTON,
            enable,
            control: 0,
        }
    }

    #[test]
    fn the_sci_needs_the_status_and_the_enable_bit() {
        let mut registers = Registers::default();
        assert_eq!(write(&mut registers, ENABLE, POWER_BUTTON), None);
        assert!(!registers.sci());
        registers.status |= POWER_BUTTON;
        assert!(registers.sci());
        write(&mut registers, ENABLE, GLOBAL_LOCK);
        assert!(!registers.sci(), "another event is enabled");
        assert_eq!(read(&registers, STATUS), POWER_BUTTON, "still pending");
        write(&mut registers, ENABLE, POWER_BUTTON);
        assert!(registers.sci());
    }

    #[test]
    fn writing_ones_clears_the_status() {
        let mut registers = pressed(POWER_BUTTON);
        for value in [0, !POWER_BUTTON] {
            write(&mut registers, STATUS, value);
            assert_eq!(read(&registers, STATUS), POWER_BUTTON);
        }
        write(&mut registers, STATUS, POWER_BUTTON);
        assert_eq!(read(&registers, STATUS), 0);
        assert!(!registers.sci());
        // The guest cannot raise an event itself.
        write(&mut registers, STATUS, 0xffff);
        assert_eq!(read(&registers, STATUS), 0);
        assert_eq!(read(&registers, ENABLE), POWER_BUTTON, "unchanged");
    }

    #[test]
    fn only_existing_events_can_be_enabled() {
        let mut registers = Registers::default();
        write(&mut registers, ENABLE, 0xffff);
        assert_eq!(read(&registers, ENABLE), 0x0520);
        write(&mut registers, ENABLE, 0);
        assert_eq!(read(&registers, ENABLE), 0);
    }

    #[test]
    fn the_clock_event_can_be_enabled_but_never_happens() {
        let mut registers = Registers::default();
        write(&mut registers, ENABLE, REAL_TIME_CLOCK);
        assert_eq!(read(&registers, ENABLE), REAL_TIME_CLOCK);
        for value in [0, REAL_TIME_CLOCK, 0xffff] {
            write(&mut registers, STATUS, value);
            assert_eq!(read(&registers, STATUS), 0);
            assert!(!registers.sci());
        }
        // The button does not cause an interrupt through this bit either.
        registers.status |= POWER_BUTTON;
        assert!(!registers.sci());
    }

    #[test]
    fn acpi_mode_cannot_be_left() {
        let mut registers = Registers::default();
        assert_eq!(read(&registers, CONTROL), 1);
        write(&mut registers, CONTROL, 0);
        assert_eq!(read(&registers, CONTROL), 1);
        // The sleep type and the bus master bit are stored, the others are not.
        write(&mut registers, CONTROL, !SLEEP_ENABLE);
        assert_eq!(read(&registers, CONTROL), 0x1c03);
    }

    #[test]
    fn only_the_sleep_type_of_s5_turns_the_power_off() {
        for sleep_type in 0..8 {
            let mut registers = Registers::default();
            let value = u16::from(sleep_type) << 10;
            assert_eq!(write(&mut registers, CONTROL, value), None, "not enabled");
            let request = write(&mut registers, CONTROL, value | SLEEP_ENABLE);
            let expected = match sleep_type {
                0 => Request::PowerOff,
                other => Request::Unsupported(other),
            };
            assert_eq!(request, Some(expected));
            assert_eq!(read(&registers, CONTROL), value | 1);
        }
    }

    #[test]
    fn both_firmware_sequences_turn_the_power_off() {
        // UEFI changes the register in two steps and keeps the other bits.
        let mut registers = Registers::default();
        write(&mut registers, CONTROL, 0x1c02);
        let value = read(&registers, CONTROL) & !(SLEEP_TYPE | SLEEP_ENABLE);
        assert_eq!(write(&mut registers, CONTROL, value), None);
        let value = read(&registers, CONTROL);
        assert_eq!(value, 0x0003, "the other bits are kept");
        let request = write(&mut registers, CONTROL, value | SLEEP_ENABLE);
        assert_eq!(request, Some(Request::PowerOff));

        // The BIOS writes once, with SCI_EN as 0.
        let mut registers = Registers::default();
        let request = write(&mut registers, CONTROL, 0x2000);
        assert_eq!(request, Some(Request::PowerOff));
        assert_eq!(read(&registers, CONTROL), 1, "SLP_EN reads as 0");
    }

    #[test]
    fn accesses_of_other_widths_work_on_bytes() {
        let mut registers = pressed(0);
        // One byte of a register leaves the other one alone.
        registers.write(ENABLE + 1, &[1]);
        registers.write(ENABLE, &[0x20]);
        assert_eq!(read(&registers, ENABLE), 0x0120);
        registers.write(STATUS, &[0xff]);
        assert_eq!(read(&registers, STATUS), POWER_BUTTON);
        let high = [(POWER_OFF >> 8) as u8];
        assert_eq!(registers.write(CONTROL + 1, &high), Some(Request::PowerOff));

        let mut data = [0xff; 4];
        registers.read(STATUS, &mut data);
        assert_eq!(data, [0, 1, 0x20, 1]);
        let mut data = [0xff; 3];
        registers.read(STATUS + 1, &mut data);
        assert_eq!(data, [1, 0x20, 1]);

        // All registers at once: clear the event, disable everything, turn off.
        let mut all = [0xff, 0xff, 0, 0, 0, 0];
        all[CONTROL..].copy_from_slice(&POWER_OFF.to_le_bytes());
        assert_eq!(registers.write(0, &all), Some(Request::PowerOff));
        assert_eq!([read(&registers, STATUS), read(&registers, ENABLE)], [0; 2]);
    }

    #[test]
    fn the_timer_can_be_read_while_the_registers_are_in_use() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let (bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        // Waiting for this lock would never end.
        let _in_use = power.lock();
        let mut data = [[0xff; 4]; 2];
        for data in &mut data {
            assert_eq!(bus.port_read(PM_TIMER, data), None);
        }
        let [first, second] = data.map(u32::from_le_bytes);
        // The timer began at 0 just now, and a wrap-around would take 20 minutes.
        assert!(first <= second && second < u32::MAX, "{first} {second}");
    }

    /// Each request needs the control thread, and the operator is told only once.
    #[test]
    fn a_sleep_type_that_is_not_offered_is_reported_once() {
        const OTHER: u8 = 1;
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1))
            .unwrap()
            .build();
        let (_bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        let write = |value: u16| Device::write(&*power, CONTROL as u64, &value.to_le_bytes());
        let other = SLEEP_ENABLE | u16::from(OTHER) << 10;
        assert_eq!(write(other), Some(ConfigChange::IgnoredSleep(OTHER)));
        for value in [other, SLEEP_ENABLE | 2 << 10, other] {
            assert_eq!(write(value), None);
        }
        assert_eq!(write(POWER_OFF), Some(ConfigChange::PowerOff));
    }

    #[test]
    fn no_access_panics_or_creates_an_event() {
        for offset in 0..LEN + 2 {
            for len in 0..=LEN + 2 {
                for value in [0, 1, 0x20, 0x55, 0xaa, 0xff] {
                    let mut registers = Registers::default();
                    registers.write(offset, &vec![value; len]);
                    let mut data = vec![value; len];
                    registers.read(offset, &mut data);
                    assert!(!registers.sci());
                    assert_eq!(read(&registers, STATUS), 0);
                    assert_eq!(read(&registers, CONTROL) & 1, 1);
                }
            }
        }
    }

    /// Two devices of one VM. Each has an interrupt input of its own, so that they do not
    /// disturb each other.
    fn two_devices() -> [Arc<PowerManagement>; 2] {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        [SCI_INPUT, 10].map(|input| {
            let interrupts = vm.interrupts();
            let sci = interrupts.line(input).unwrap();
            Arc::new(PowerManagement::new(sci, interrupts.pm_timer()))
        })
    }

    fn general(power: &Arc<PowerManagement>) -> GeneralEventBlock {
        GeneralEventBlock(Arc::clone(power))
    }

    fn sci_is_active(power: &PowerManagement) -> bool {
        power.lock().sci.is_active()
    }

    fn read_all(power: &Arc<PowerManagement>) -> ([u8; LEN], [u8; 4]) {
        let (mut pm1, mut events) = ([0xff; LEN], [0xff; 4]);
        assert_eq!(power.read(0, &mut pm1), None);
        assert_eq!(general(power).read(0, &mut events), None);
        (pm1, events)
    }

    fn random_access(power: &Arc<PowerManagement>, bits: u64) -> Option<ConfigChange> {
        let len = 1 + (bits >> 3 & 1) as usize;
        let data = &bits.to_le_bytes()[4..4 + len];
        match bits >> 4 & 7 {
            0 => power.press_power_button(),
            1 => power.raise(GeneralEvent::GenerationId),
            2 | 3 => return general(power).write(bits & 3, data),
            _ => return power.write((bits & 7) % 6, data),
        }
        None
    }

    /// The registers of general-purpose events after a write.
    fn write_general(power: &Arc<PowerManagement>, offset: u64, data: &[u8]) -> [u8; 4] {
        assert_eq!(general(power).write(offset, data), None);
        read_all(power).1
    }

    #[test]
    fn a_general_event_is_there_until_the_guest_clears_it() {
        let [power, _] = two_devices();
        power.raise(GeneralEvent::GenerationId);
        assert!(!sci_is_active(&power), "not enabled");
        // Nothing but the event that exists can be enabled.
        assert_eq!(write_general(&power, 2, &[0xff, 0xff]), [1, 0, 1, 0]);
        assert!(sci_is_active(&power));
        // Writing 0 or another bit clears nothing.
        assert_eq!(write_general(&power, 0, &[0xfe, 0xff]), [1, 0, 1, 0]);
        assert!(sci_is_active(&power));
        assert_eq!(write_general(&power, 0, &[1]), [0, 0, 1, 0]);
        assert!(!sci_is_active(&power));
        // The guest cannot raise an event itself.
        assert_eq!(write_general(&power, 0, &[0xff; 4]), [0, 0, 1, 0]);
        // It can clear and disable at once.
        power.raise(GeneralEvent::GenerationId);
        assert!(sci_is_active(&power));
        assert_eq!(write_general(&power, 0, &[1, 0, 0, 0]), [0; 4]);
        power.raise(GeneralEvent::GenerationId);
        assert!(!sci_is_active(&power));
    }

    #[test]
    fn both_kinds_of_events_share_the_interrupt() {
        let [power, _] = two_devices();
        let write = |offset: usize| power.write(offset as u64, &POWER_BUTTON.to_le_bytes());
        assert_eq!(write(ENABLE), None);
        write_general(&power, 2, &[1]);
        let clear_button = || write(STATUS);
        let clear_general = || general(&power).write(0, &[1]);
        for general_first in [false, true] {
            power.press_power_button();
            power.raise(GeneralEvent::GenerationId);
            assert!(sci_is_active(&power));
            // Clearing one of them must not hide the other one.
            if general_first {
                clear_general();
            } else {
                clear_button();
            }
            assert!(sci_is_active(&power));
            clear_general();
            clear_button();
            assert!(!sci_is_active(&power));
        }
        // An event that has happened but is not enabled hides nothing.
        assert_eq!(power.write(ENABLE as u64, &[0, 0]), None);
        power.press_power_button();
        assert!(!sci_is_active(&power));
        power.raise(GeneralEvent::GenerationId);
        assert!(sci_is_active(&power));
        write_general(&power, 2, &[0]);
        assert!(!sci_is_active(&power));
        assert_eq!(write(ENABLE), None);
        assert!(sci_is_active(&power));
    }

    #[test]
    fn the_guest_finds_the_event_registers_at_their_ports() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        let (bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        power.raise(GeneralEvent::GenerationId);
        assert_eq!(bus.port_write(EVENT_BLOCK + 2, &[1]), None);
        assert!(sci_is_active(&power));
        let mut data = [0xff; 4];
        assert_eq!(bus.port_read(EVENT_BLOCK, &mut data), None);
        assert_eq!(data, [1, 0, 1, 0]);
    }

    #[test]
    fn a_restored_device_behaves_like_the_saved_one() {
        let [saved, restored] = two_devices();
        let mut active = 0;
        for seed in 0..1000 {
            let mut random = crate::device_state::random_numbers(seed);
            saved.set_state(&PowerState::default()).unwrap();
            // What this one has now must not matter.
            for _ in 0..random() % 50 {
                random_access(&saved, random());
            }
            let state = saved.state();
            restored.set_state(&state).unwrap();
            assert_eq!(restored.state(), state);
            active += u32::from(sci_is_active(&saved));
            for _ in 0..20 {
                assert_eq!(read_all(&restored), read_all(&saved), "{state:x?}");
                assert_eq!(
                    sci_is_active(&restored),
                    sci_is_active(&saved),
                    "{state:x?}"
                );
                let access = random();
                // What the operator knows is not a part of the state.
                for power in [&saved, &restored] {
                    power.lock().sleep_reported = false;
                }
                assert_eq!(
                    random_access(&restored, access),
                    random_access(&saved, access)
                );
            }
        }
        assert!((50..950).contains(&active), "{active}");
    }

    #[test]
    fn a_state_that_the_registers_can_never_have_is_refused() {
        let [power, _] = two_devices();
        let good = Pm1State {
            status: POWER_BUTTON,
            enable: EVENTS,
            control: CONTROL_STORED,
        };
        let good_events = GeneralEventState {
            status: 1,
            enable: 1,
        };
        let all_good = PowerState {
            pm1: good,
            general: good_events,
        };
        power.set_state(&all_good).unwrap();
        for bit in (0..16).map(|bit| 1 << bit) {
            let mut wrong = Vec::new();
            if bit != POWER_BUTTON {
                wrong.push((
                    "status",
                    Pm1State {
                        status: bit,
                        ..good
                    },
                ));
            }
            if bit & EVENTS == 0 {
                wrong.push((
                    "enabled events",
                    Pm1State {
                        enable: bit,
                        ..good
                    },
                ));
            }
            if bit & CONTROL_STORED == 0 {
                wrong.push((
                    "control",
                    Pm1State {
                        control: bit,
                        ..good
                    },
                ));
            }
            for (item, state) in wrong {
                let device = "power management";
                let state = PowerState {
                    pm1: state,
                    ..all_good
                };
                assert_eq!(power.set_state(&state), Err(InvalidState { device, item }));
                assert_eq!(power.state(), all_good, "unchanged");
            }
            if bit == 1 {
                continue;
            }
            for (item, general) in [
                (
                    "status",
                    GeneralEventState {
                        status: bit,
                        ..good_events
                    },
                ),
                (
                    "enabled events",
                    GeneralEventState {
                        enable: bit,
                        ..good_events
                    },
                ),
            ] {
                let device = "general-purpose events";
                // The first part alone would be possible.
                let state = PowerState {
                    pm1: Pm1State::default(),
                    general,
                };
                assert_eq!(power.set_state(&state), Err(InvalidState { device, item }));
                assert_eq!(power.state(), all_good, "unchanged");
            }
        }
    }

    #[test]
    fn the_timer_of_the_guest_is_the_one_that_can_be_saved() {
        let host = Host::open().unwrap();
        let map = AddressMap::direct_boot(2 << 20, host.guest_address_bits().unwrap()).unwrap();
        let vm = VmBuilder::new(&host, &map, Topology::one_package(1));
        let vm = vm.unwrap().build();
        let (bus, mut editor) = DeviceBus::new(map);
        let power = PowerManagement::attach(vm.interrupts(), &mut editor).unwrap();
        let read = |device: &dyn Fn(&mut [u8])| {
            let mut data = [0; 4];
            device(&mut data);
            u32::from_le_bytes(data)
        };
        let of_the_owner = || read(&|data| assert_eq!(power.timer().read(0, data), None));
        let before = of_the_owner();
        let of_the_guest = read(&|data| assert_eq!(bus.port_read(PM_TIMER, data), None));
        assert!((before..=of_the_owner()).contains(&of_the_guest));
    }
}
