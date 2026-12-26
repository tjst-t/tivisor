//! A VM with a network interface that is saved and restored (S-L5, S-N7).

use std::sync::Weak;

use super::hook::Point;
use super::pause::wait_until;
use super::restore::{Text, ended, letters_config, memory_file, run_with};
use super::*;
use crate::clock::GuestTime;
use crate::pci::PciFunction;
use crate::save::SaveFiles;
use crate::saved::{DeviceKind, SavedState};
use crate::virtio::tests::net::unused_nic;
use crate::virtio::{DeviceThread, Nic, VirtioPci};
use crate::vmgenid::OnRestore;

const TIMEOUT: Duration = Duration::from_secs(120);
/// The status in the configuration of the device, from the start of its BAR.
const LINK_STATUS: u64 = 0x2006;

type NewestDevice = Arc<Mutex<Weak<VirtioPci>>>;

fn with_nic(nic: &Nic) -> (Config, Text, NewestDevice) {
    let text = Text::default();
    let mut config = letters_config(&text);
    let newest = NewestDevice::default();
    config.add_devices = {
        let (nic, newest) = (nic.clone(), Arc::clone(&newest));
        Box::new(move |vm, root, _| {
            let thread = DeviceThread::with_nics([&nic])?;
            let device = VirtioPci::nic(vm, &thread, &nic)?;
            *newest.lock().unwrap() = Arc::downgrade(&device);
            root.add(2, device)?;
            Ok(())
        })
    };
    (config, text, newest)
}

/// What the guest reads.
fn status(newest: &NewestDevice) -> u16 {
    let device = newest.lock().unwrap().upgrade().unwrap();
    let mut status = [0; 2];
    assert!(device.bar_read(0, LINK_STATUS, &mut status).is_none());
    u16::from_le_bytes(status)
}

/// The operator changes the link of a restored VM before it continues, as
/// [`Nic::set_link`] says.
#[test]
fn the_link_can_be_set_between_the_restore_and_the_run() {
    for was_up in [false, true] {
        let nic = unused_nic();
        nic.set_link(was_up);
        let (config, text, _) = with_nic(&nic);
        let machine = Machine::new(Host::open().unwrap(), config).unwrap();
        let handle = machine.handle();
        let result = run_with(machine, Point::Begun, |_| {});
        wait_until("the guest runs", || text.len() > 0);
        let [state, ram] = [(); 2].map(|()| memory_file());
        let files = SaveFiles {
            state: &state,
            ram: &ram,
        };
        handle.save(&files, TIMEOUT, &|| false).unwrap();
        assert!(handle.end());
        ended(&result);
        let saved = SavedState::read_from_file(&state).unwrap();
        let devices = &saved.contents.configuration.devices;
        assert!(devices.len() == 1 && devices[0].kind == DeviceKind::VirtioNic);

        for change in [false, true] {
            // Connected, as every new one.
            let nic = unused_nic();
            let (config, text, newest) = with_nic(&nic);
            let saved = SavedVm {
                state: SavedState::read_from_file(&state).unwrap(),
                ram: &ram,
                generation_id: OnRestore::New,
                waits: false,
                time: GuestTime::Saved,
            };
            let machine =
                Machine::restore(Host::open().unwrap(), config, saved, &|| false).unwrap();
            assert_eq!(nic.has_link(), was_up);
            let expected = was_up != change;
            nic.set_link(expected);
            let handle = machine.handle();
            let result = run_with(machine, Point::Announced, |_| {});
            wait_until("the guest runs", || text.len() > 0);
            assert_eq!(nic.has_link(), expected);
            assert_eq!(status(&newest), u16::from(expected));
            assert!(handle.end());
            ended(&result);
        }
    }
}
