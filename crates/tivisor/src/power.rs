//! Power management with the fixed registers of ACPI (S-A2, S-A4, D-17).
//!
//! The register layout comes from the ACPI specification, chapter 4.8.3. The machine is
//! always in ACPI mode, so there is no SMI command port and SCI_EN always reads as 1.
//! There are no general-purpose events.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::bus::{BusEditor, BusError, ConfigChange, Device};
use crate::interrupts::{Interrupts, IrqLine};
use crate::pm_timer::{self, PmTimer};

/// Ports of the status register and, after it, the enable register.
pub(crate) const PM1_EVENT: u16 = 0x600;
pub(crate) const PM1_EVENT_LEN: u8 = 4;
/// Port of the control register.
pub(crate) const PM1_CONTROL: u16 = PM1_EVENT + PM1_EVENT_LEN as u16;
pub(crate) const PM1_CONTROL_LEN: u8 = 2;
/// Port of the timer. Firmware does not look for it elsewhere (S-F2).
pub(crate) const PM_TIMER: u16 = 0x608;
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
/// Always reads as 0.
const SLEEP_ENABLE: u16 = 1 << 13;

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
    fn read(&self, offset: usize, data: &mut [u8]) {
        let bytes = bytes([self.status, self.enable, self.control | SCI_ENABLE]);
        for (to, from) in data.iter_mut().zip(bytes.iter().skip(offset)) {
            *to = *from;
        }
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> Option<Request> {
        // Bytes that are not written keep their value. For the status, where writing 1
        // clears a bit, that is 0.
        let mut bytes = bytes([0, self.enable, self.control]);
        for (to, from) in bytes.iter_mut().skip(offset).zip(data) {
            *to = *from;
        }
        let word = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let control = word(4);
        self.status &= !word(0);
        self.enable = word(2) & EVENTS;
        self.control = control & (BUS_MASTER_RELOAD | SLEEP_TYPE);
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

fn bytes(words: [u16; 3]) -> [u8; LEN] {
    let mut bytes = [0; LEN];
    for (to, word) in bytes.as_chunks_mut().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    bytes
}

/// Whether an unsupported sleep type was logged. The guest must not fill the log (S-G3),
/// also not with resets, so all VMs of one process share this.
pub(crate) type SleepWarning = Arc<AtomicBool>;

struct State {
    registers: Registers,
    sci: IrqLine,
    /// See [`SleepWarning`].
    warned: SleepWarning,
}

/// The power management of a VM.
///
/// It keeps the VM alive like every device with an [`IrqLine`], so whoever controls the
/// VM has to drop it when the VM ends.
pub struct PowerManagement(Mutex<State>);

impl fmt::Debug for PowerManagement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PowerManagement").finish_non_exhaustive()
    }
}

impl PowerManagement {
    /// Creates the registers, the timer and the port 0x64, and makes them available to the
    /// guest. Every VM needs this once, because the ACPI tables describe them.
    pub fn attach(interrupts: &Interrupts, editor: &mut BusEditor) -> Result<Arc<Self>, BusError> {
        Self::attach_with(interrupts, editor, SleepWarning::default())
    }

    /// As `attach`, but does not repeat a warning that an earlier VM has caused.
    pub(crate) fn attach_with(
        interrupts: &Interrupts,
        editor: &mut BusEditor,
        warned: SleepWarning,
    ) -> Result<Arc<Self>, BusError> {
        let sci = interrupts
            .line(SCI_INPUT)
            .expect("the IOAPIC has an input for the SCI");
        let device = Arc::new(Self(Mutex::new(State {
            registers: Registers::default(),
            sci,
            warned,
        })));
        editor.add_ports(PM1_EVENT, LEN as u32, Arc::<Self>::clone(&device))?;
        // A device of its own, so that reading it never waits for the lock above (S-A2).
        editor.add_ports(PM_TIMER, pm_timer::LEN.into(), Arc::new(PmTimer::new()))?;
        editor.add_ports(KEYBOARD_COMMAND, 1, Arc::new(KeyboardReset))?;
        Ok(device)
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

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn update_sci(&mut self) {
        self.sci.set(self.registers.sci());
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
                let warned = state.warned.swap(true, Ordering::Relaxed);
                drop(state);
                if !warned {
                    // Unlike `eprintln`, this does not panic when stderr is closed.
                    let _ = writeln!(
                        io::stderr(),
                        "warning: ignored a request of the guest for sleep type {sleep_type}"
                    );
                }
                None
            }
        }
    }
}

/// The port of a keyboard controller that does not exist. It reads as all ones, as
/// without a device.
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
}
