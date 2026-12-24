//! What the driver sees in the registers.

use super::*;

const READY: u8 = ACKNOWLEDGE | DRIVER | FEATURES_OK;
const RUNNING: u8 = READY | DRIVER_OK;

#[test]
fn a_device_looks_like_virtio_1() {
    let machine = Machine::with_rng();
    let device = machine.first();
    assert_eq!(device.config_read(0x00), 0x1044_1af4);
    assert_eq!(device.config_read(0x08), 0xff00_0001);
    assert_eq!(device.config_read(0x2c), 0x1100_1af4);
    // No interrupt pin.
    assert_eq!(device.config_read(0x3c), 0);

    // This must never change, because it belongs to the machine definition (S-E2).
    let expected: [(u16, &[u32]); 6] = [
        (0x40, &[0x0110_5009, 0, 0x0000, 0x38]),
        (0x50, &[0x0214_6409, 0, 0x3000, 4, 4]),
        (0x64, &[0x0310_7409, 0, 0x1000, 1]),
        (0x74, &[0x0410_8409, 0, 0x2000, 4]),
        // The window has no valid place yet.
        (0x84, &[0x0514_9809, 0, 0, 0, u32::MAX]),
        (0x98, &[0x0001_0011, 0x8000, 0x4000]),
    ];
    for (start, values) in expected {
        for (register, &value) in (start..).step_by(4).zip(values) {
            assert_eq!(device.config_read(register), value, "{register:#x}");
        }
    }
    assert_eq!(device.capabilities(0x09), [0x40, 0x50, 0x64, 0x74, 0x84]);

    device.enable_pci();
    assert_eq!(device.read16(common::QUEUE_COUNT), 1);
    assert_eq!(device.read16(common::QUEUE_SIZE), 8);
    assert_eq!(device.read32(pci::CONFIG), 0);
    device.write32(common::DEVICE_FEATURE_SELECT, 0);
    assert_eq!(device.read32(common::DEVICE_FEATURE), 0b11 << 28);
    device.write32(common::DEVICE_FEATURE_SELECT, 1);
    assert_eq!(device.read32(common::DEVICE_FEATURE), 1);
    device.write32(common::DEVICE_FEATURE_SELECT, 2);
    assert_eq!(device.read32(common::DEVICE_FEATURE), 0);
}

#[test]
fn status_follows_the_rules() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    device.choose_features(VERSION_1);
    // From each status, a write leads to the next one.
    let ad = ACKNOWLEDGE | DRIVER;
    for steps in [
        // One bit at a time.
        &[
            (ACKNOWLEDGE, ACKNOWLEDGE),
            (ad, ad),
            (READY, READY),
            (RUNNING, RUNNING),
        ][..],
        // Several bits at once.
        &[(ad, ad), (READY, READY), (RUNNING, RUNNING)],
        &[(RUNNING, RUNNING)],
        // A bit cannot be cleared.
        &[(ad, ad), (DRIVER, ad), (FEATURES_OK, ad), (READY, READY)],
        // DRIVER_OK needs FEATURES_OK.
        &[(ad | DRIVER_OK, ad), (RUNNING, RUNNING)],
        // FAILED counts whatever the other bits are, and adds nothing else.
        &[(ad, ad), (FAILED, ad | FAILED), (READY, ad | FAILED)],
        &[(FAILED | RUNNING, FAILED)],
        // Bits that do not exist, and the one of the device.
        &[(0x30 | NEEDS_RESET | ad, ad)],
    ] {
        for &(write, expected) in steps {
            device.set_status(write);
            assert_eq!(device.status(), expected, "{write:#x} in {steps:x?}");
        }
        device.reset();
        // The features are gone too.
        device.write32(common::DRIVER_FEATURE_SELECT, 1);
        assert_eq!(device.read32(common::DRIVER_FEATURE), 0);
        device.choose_features(VERSION_1);
    }
}

#[test]
fn features_are_checked() {
    let (disk, state) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    device.enable_pci();
    let queues = EVENT_INDEX | INDIRECT_DESCRIPTORS;
    for (features, accepted) in [
        (VERSION_1, true),
        (VERSION_1 | queues | 0b11, true),
        (VERSION_1 | 0b10, true),
        // Without VERSION_1, with a missing dependency, and with a feature that was not
        // offered.
        (queues, false),
        (VERSION_1 | 0b01, false),
        (VERSION_1 | 0b100, false),
        (VERSION_1 | 1 << 33, false),
    ] {
        device.set_status(ACKNOWLEDGE | DRIVER);
        // The last write counts, not the sum of all.
        device.choose_features(u64::MAX);
        device.choose_features(features);
        // DRIVER_OK does not help.
        device.set_status(RUNNING);
        let expected = if accepted {
            RUNNING
        } else {
            ACKNOWLEDGE | DRIVER
        };
        assert_eq!(device.status(), expected, "{features:#x}");
        let started = *state.features.lock().unwrap();
        assert_eq!(started, accepted.then_some(features));

        // Now it is too late to change them.
        if accepted {
            device.choose_features(0);
            device.write32(common::DRIVER_FEATURE_SELECT, 1);
            let high = device.read32(common::DRIVER_FEATURE);
            assert_eq!(high, (features >> 32) as u32);
        }
        device.reset();
    }
}

#[test]
fn queues_can_be_changed_only_between_features_ok_and_enable() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    let fields = |device: &Device| {
        let size = device.read16(common::QUEUE_SIZE);
        let enabled = device.read16(common::QUEUE_ENABLE);
        (size, enabled, device.read_bytes::<24>(0x20))
    };
    let initial = (8, 0, [0; 24]);
    // Too early.
    device.enable_queue(0, 4);
    assert_eq!(fields(&device), initial);

    device.negotiate(VERSION_1);
    let queue = device.enable_queue(0, 4);
    let mut addresses = [0; 24];
    addresses[..8].copy_from_slice(&queue.descriptors().to_le_bytes());
    addresses[8..16].copy_from_slice(&queue.available().to_le_bytes());
    addresses[16..].copy_from_slice(&queue.used().to_le_bytes());
    let configured = (4, 1, addresses);
    assert_eq!(fields(&device), configured);

    let change = || {
        device.write16(common::QUEUE_SIZE, 2);
        device.write32(common::QUEUE_DESCRIPTORS, 0x1000);
        device.write32(common::QUEUE_USED + 4, 1);
        device.write16(common::QUEUE_ENABLE, 0);
    };
    change();
    assert_eq!(fields(&device), configured);
    device.set_status(RUNNING);
    change();
    assert_eq!(fields(&device), configured);
    device.reset();
    assert_eq!(fields(&device), initial);

    // All 8 bytes of an address at once.
    device.negotiate(VERSION_1);
    device.write_bytes(common::QUEUE_AVAILABLE, &0x1_2345_6780_u64.to_le_bytes());
    let written = device.read_bytes(common::QUEUE_AVAILABLE);
    assert_eq!(u64::from_le_bytes(written), 0x1_2345_6780);
}

#[test]
fn a_queue_that_does_not_exist_is_empty() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    for index in [1, 2, 0xffff] {
        device.enable_queue(index.min(3), 8);
        device.write16(common::QUEUE_SELECT, index);
        device.write16(common::QUEUE_SIZE, 8);
        device.write16(common::QUEUE_VECTOR, 0);
        device.write16(common::QUEUE_ENABLE, 1);
        assert_eq!(device.read16(common::QUEUE_SELECT), index);
        assert_eq!(device.read16(common::QUEUE_SIZE), 0);
        assert_eq!(device.read16(common::QUEUE_ENABLE), 0);
        assert_eq!(device.read16(common::QUEUE_VECTOR), NO_VECTOR);
    }
    assert_eq!(device.status(), READY);
}

#[test]
fn a_device_without_queues_can_start() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    device.set_status(RUNNING);
    device.notify(0);
    assert_eq!(device.status(), RUNNING);
    device.reset();
    device.read_random(&mut device.start());
}

#[test]
fn vectors_can_be_changed_at_any_time() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    for field in [common::CONFIG_VECTOR, common::QUEUE_VECTOR] {
        assert_eq!(device.read16(field), NO_VECTOR);
        for (vector, expected) in [(1, 1), (2, NO_VECTOR), (0, 0), (0x8000, NO_VECTOR)] {
            device.write16(field, vector);
            assert_eq!(device.read16(field), expected);
        }
    }
    let mut queue = device.start();
    device.read_random(&mut queue);
    device.write16(common::QUEUE_VECTOR, 0);
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("vector 0", || device.messages() == [0x40]);

    // Without a vector there is no interrupt, and the ISR status is not used either.
    queue.wait_for_used();
    device.write16(common::QUEUE_VECTOR, NO_VECTOR);
    queue.offer_buffer(0, 64);
    device.notify(0);
    queue.wait_for_used();
    // The next interrupt shows that the device is done with the last request.
    device.set_status(0);
    assert_eq!(device.messages(), [0; 0]);
    assert_eq!(device.read8(pci::ISR), 0);
}

/// Firmware does not use MSI-X or any interrupt. It writes two status bits at once and
/// makes the queue smaller (S-W3, S-W4).
#[test]
fn firmware_can_poll() {
    let machine = Machine::with_rng();
    let device = machine.first();
    for _ in 0..3 {
        device.enable_pci();
        device.reset();
        device.set_status(ACKNOWLEDGE | DRIVER);
        device.choose_features(VERSION_1);
        device.set_status(READY);
        assert_eq!(device.status(), READY);
        let mut queue = device.enable_queue(0, 4);
        device.set_status(RUNNING);
        for _ in 0..10 {
            // Selects the queue before each notification.
            device.write16(common::QUEUE_SELECT, 0);
            queue.offer_buffer(1, 32);
            device.notify(0);
            assert_eq!(queue.wait_for_used(), (1, 32));
            assert_ne!(queue.read_buffer::<32>(1), [0; 32]);
        }
        // The next driver finds the device still running.
    }
    assert_eq!(device.messages(), [0; 0]);
}

/// The interrupt bit of the PCI status register.
fn pci_interrupt(device: &Device) -> bool {
    device.config_read(COMMAND) & 1 << 19 != 0
}

#[test]
fn isr_status_replaces_msix() {
    let machine = Machine::with_rng();
    let device = machine.first();
    device.enable_pci();
    device.negotiate(VERSION_1);
    let mut queue = device.enable_queue(0, 8);
    device.set_status(RUNNING);
    assert!(!pci_interrupt(&device));
    queue.offer_buffer(0, 64);
    device.notify(0);
    queue.wait_for_used();
    wait_until("the interrupt bit", || pci_interrupt(&device));
    // Every width shows the bit.
    let [byte] = device.config_read_bytes(0x06);
    let [half, _] = device.config_read_bytes::<2>(0x06);
    assert_eq!([byte & 1 << 3, half & 1 << 3], [1 << 3; 2]);
    // Reading the ISR status clears it.
    assert_eq!(device.read8(pci::ISR), 1);
    assert_eq!(device.read8(pci::ISR), 0);
    assert!(!pci_interrupt(&device));

    // The driver wants no interrupt.
    machine.memory.guest_store_u16(queue.available(), 1);
    queue.offer_buffer(0, 64);
    device.notify(0);
    queue.wait_for_used();
    // This waits until the device is done with the queue.
    device.config_write(COMMAND, MEMORY);
    assert_eq!(device.read8(pci::ISR), 0);
    device.enable_pci();
    device.reset();

    // A reset clears the bit too.
    let mut queue = {
        device.negotiate(VERSION_1);
        let queue = device.enable_queue(0, 8);
        device.set_status(RUNNING);
        queue
    };
    queue.offer_buffer(0, 64);
    device.notify(0);
    wait_until("the interrupt bit", || pci_interrupt(&device));
    device.reset();
    assert_eq!(device.read8(pci::ISR), 0);
}

/// Accesses registers in the BAR through the configuration space (S-Q2).
struct Window<'a>(Device<'a>, u16);

impl Window<'_> {
    fn select(&self, bar: u8, offset: u64, len: u32) {
        self.0.config_write_bytes(self.1 + 4, &[bar]);
        self.0.config_write(self.1 + 8, offset as u32);
        self.0.config_write(self.1 + 12, len);
    }

    fn read<const N: usize>(&self, offset: u64) -> [u8; N] {
        self.select(0, offset, N as u32);
        self.0.config_read_bytes(self.1 + 16)
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.select(0, offset, data.len() as u32);
        self.0.config_write_bytes(self.1 + 16, data);
    }

    fn write64(&self, offset: u64, value: u64) {
        self.write(offset, &(value as u32).to_le_bytes());
        self.write(offset + 4, &((value >> 32) as u32).to_le_bytes());
    }
}

fn window<'a>(device: &Device<'a>) -> Window<'a> {
    Window(*device, device.capabilities(0x09)[4])
}

#[test]
fn a_driver_can_use_the_configuration_space_alone() {
    let machine = Machine::with_rng();
    let device = machine.first();
    // The BAR stays off.
    device.config_write(COMMAND, BUS_MASTER);
    let window = window(&device);
    let set_status = |status| {
        window.write(common::STATUS, &[status]);
        assert_eq!(window.read(common::STATUS), [status]);
    };
    for _ in 0..3 {
        set_status(0);
        set_status(ACKNOWLEDGE | DRIVER);
        window.write(common::DRIVER_FEATURE_SELECT, &1u32.to_le_bytes());
        window.write(common::DRIVER_FEATURE, &1u32.to_le_bytes());
        set_status(READY);
        // Only the RAM of the queue is needed.
        let mut queue = device.enable_queue(0, 8);
        window.write64(common::QUEUE_DESCRIPTORS, queue.descriptors());
        window.write64(common::QUEUE_AVAILABLE, queue.available());
        window.write64(common::QUEUE_USED, queue.used());
        window.write(common::QUEUE_ENABLE, &[1, 0]);
        set_status(RUNNING);
        for _ in 0..3 {
            queue.offer_buffer(0, 64);
            window.write(pci::NOTIFY, &[0, 0]);
            assert_eq!(queue.wait_for_used(), (0, 64));
            wait_until("the interrupt bit", || pci_interrupt(&device));
            assert_eq!(window.read(pci::ISR), [1]);
            assert_eq!(window.read(pci::ISR), [0]);
        }
    }
}

#[test]
fn the_window_shows_only_what_the_capabilities_describe() {
    let (disk, _) = Disk::device();
    let machine = Machine::new([disk]);
    let device = machine.first();
    device.enable_pci();
    let window = window(&device);
    let data = window.1 + 16;
    let config = pci::CONFIG;
    for (bar, offset, len, expected) in [
        (0, config + 4, 4, 0x0706_0504),
        (0, config + 60, 4, 0x3f3e_3d3c),
        (0, config + 6, 2, 0xaaaa_0706),
        (0, config + 5, 1, 0xaaaa_aa05),
        // Another BAR, a wrong length, and an address that is not aligned.
        (1, config, 4, u32::MAX),
        (0xff, config, 4, u32::MAX),
        (0, config, 0, u32::MAX),
        (0, config, 3, u32::MAX),
        (0, config, 8, u32::MAX),
        (0, config, 1 << 31, u32::MAX),
        (0, config + 2, 4, u32::MAX),
        (0, config + 1, 2, u32::MAX),
        // Outside of the parts, or MSI-X.
        (0, config + 64, 1, u32::MAX),
        (0, common::LEN, 4, u32::MAX),
        (0, pci::ISR, 2, u32::MAX),
        (0, pci::PENDING_BITS, 4, u32::MAX),
        (0, pci::VECTOR_TABLE, 4, u32::MAX),
        (0, 0x1_0000, 4, u32::MAX),
        (0, 0xffff_fffc, 4, u32::MAX),
    ] {
        window.select(0, config, 4);
        device.config_write(data, 0xaaaa_aaaa);
        window.select(bar, offset, len);
        assert_eq!(
            device.config_read(data),
            expected,
            "{bar} {offset:#x} {len}"
        );
        device.config_write(data, 0);
    }
    // Nothing was written to the table.
    assert_eq!(device.read32(pci::VECTOR_TABLE + 12), 1);
    // A part of the data can be read alone.
    window.select(0, config + 4, 4);
    assert_eq!(device.config_read_bytes(data + 1), [5]);
    assert_eq!(device.config_read_bytes(data + 2), [6, 7]);
    // The kind and the length of the capability stay.
    device.config_write(window.1, u32::MAX);
    assert_eq!(device.config_read(window.1) >> 16, 0x0514);
}

#[test]
fn the_generation_changes_only_after_it_was_read() {
    let (disk, _) = Disk::device();
    let description = disk.0.clone();
    let mut registers = super::super::registers::Registers::new(&description, 3);
    let generation = |registers: &mut super::super::registers::Registers| {
        let mut data = [0];
        registers.read_common(common::GENERATION, &mut data);
        data[0]
    };
    // Nobody has read the first number.
    registers.change_config(|config| config[0] = 1);
    assert_eq!(generation(&mut registers), 0);
    for expected in (1..=255).chain([0, 1]) {
        registers.change_config(|config| config[0] = 2);
        registers.change_config(|config| config[0] = 3);
        assert_eq!(generation(&mut registers), expected);
        assert_eq!(generation(&mut registers), expected);
        let mut data = [0];
        registers.read_config(0, &mut data);
        assert_eq!(data, [3]);
    }
    // Other fields do not count.
    registers.change_config(|config| config[0] = 4);
    registers.read_common(common::STATUS, &mut [0]);
    registers.read_common(common::QUEUE_SELECT, &mut [0; 2]);
    registers.change_config(|config| config[0] = 5);
    assert_eq!(generation(&mut registers), 2);
    // A reset keeps the number.
    registers.reset();
    assert_eq!(generation(&mut registers), 2);
}

/// Another vCPU can write the status before the control thread has seen the first write.
#[test]
fn a_second_write_does_not_forget_the_start() {
    let (description, _) = Disk::device().0;
    let mut registers = super::super::registers::Registers::new(&description, 3);
    let map = AddressMap::direct_boot(4 << 20, 46).unwrap();
    let memory = Arc::new(GuestMemory::new(&map.ram_ranges()).unwrap());
    let mut write = |offset, data: &[u8]| registers.write_common(&memory, offset, data).unwrap();
    write(common::DRIVER_FEATURE_SELECT, &[1, 0, 0, 0]);
    write(common::DRIVER_FEATURE, &[1, 0, 0, 0]);
    write(common::STATUS, &[ACKNOWLEDGE | DRIVER | FEATURES_OK]);
    assert!(write(common::STATUS, &[RUNNING]));
    assert!(!write(common::STATUS, &[RUNNING]));
    assert!(registers.has_work());
}
