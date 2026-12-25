//! Saves a machine in which Linux runs, again and again (S-L1).
//!
//! `cargo test` runs a short version. To run the long one:
//!
//! ```text
//! cargo test --release --test save -- --ignored --nocapture
//! ```

use std::io::Seek;
use std::os::unix::fs::MetadataExt;
use std::thread;
use std::time::{Duration, Instant};

use tivisor::address_map::AddressMap;
use tivisor::blockers::IO_LIMIT;
use tivisor::host::Host;
use tivisor::machine::{End, VmState};
use tivisor::save::{SaveFiles, SaveTimes, Saved};
use tivisor::saved::SavedState;
use tivisor::vm::VmBuilder;

#[macro_use]
mod common;
#[path = "common/boot.rs"]
mod boot;
#[path = "common/busy_linux.rs"]
mod busy_linux;
#[path = "common/linux_events.rs"]
mod linux_events;
#[path = "common/measure.rs"]
mod measure;
#[path = "common/remote.rs"]
mod remote;
#[path = "common/stuck.rs"]
mod stuck;
#[path = "common/wait.rs"]
mod wait;
use busy_linux::{Files, Guest, text};
use remote::TIMEOUT;

impl Guest {
    /// Saves the VM, and checks that it stands still, that the state can be restored, and that all
    /// CPUs and the device go on after it is resumed.
    fn save_and_resume(&self, files: &Files, host: &Host) -> Saved {
        let borrowed = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        let saved = self.handle.save(&borrowed, TIMEOUT, &|| false);
        let saved = saved.unwrap_or_else(|e| panic!("{e}:\n{}", text(&self.output, 0)));
        assert_eq!(self.handle.state(), VmState::Paused);
        assert_eq!(self.handle.blockers(IO_LIMIT), []);
        let before = self.len();
        let mut file = &files.state;
        file.rewind().unwrap();
        let state = SavedState::read_from(file).unwrap();
        assert_eq!(state.id, saved.id);
        assert_restorable(&state, host);
        assert_eq!(self.len(), before);
        self.handle.resume(TIMEOUT).unwrap();
        self.wait_for_all_cpus(before);
        saved
    }
}

/// A new VM takes everything except for the devices. `restore.rs` restores the whole VM.
fn assert_restorable(state: &SavedState, host: &Host) {
    let contents = &state.contents;
    let map: &AddressMap = &contents.configuration.addresses;
    let topology = contents.configuration.topology;
    let vm = VmBuilder::new(host, map, topology).unwrap().build();
    let vcpus = vm.create_vcpus_to_restore().unwrap();
    let vcpus = vcpus.prepare(contents.vcpus.clone()).unwrap();
    let vcpus = vcpus.set_clocks(&contents.clocks, Duration::ZERO).unwrap();
    let vcpus = vcpus.finish().unwrap();
    let interrupts = vm.interrupts().stop();
    interrupts.restore(&contents.ioapic, &vcpus).unwrap();
}

fn save_many_times(count: usize) {
    let guest = Guest::new(256 << 20, false);
    let host = Host::open().unwrap();
    let files = Files::in_memory();
    let mut times = Vec::new();
    let mut corrected = 0;
    for _ in 0..count {
        let saved = guest.save_and_resume(&files, &host);
        corrected += saved.corrected_inputs;
        times.push(saved.times);
    }
    guest.end();
    println!(
        "{count} saves, {corrected} EOIs corrected, {}",
        describe(&times)
    );
}

#[test]
fn linux_goes_on_after_every_save() {
    save_many_times(15);
}

#[test]
#[ignore = "takes minutes"]
fn linux_goes_on_after_every_save_long() {
    save_many_times(1000);
}

/// The middle and the longest time of each part.
fn describe(times: &[SaveTimes]) -> String {
    let part = |name: &str, time: fn(&SaveTimes) -> Duration| {
        let mut times: Vec<_> = times.iter().map(time).collect();
        times.sort_unstable();
        let (middle, longest) = (times[times.len() / 2], times[times.len() - 1]);
        format!("{name}: {middle:.1?}, at most {longest:.1?}")
    };
    [
        part("pause", |t| t.pause),
        part("state", |t| t.state),
        part("RAM", |t| t.ram),
        part("without the RAM", |t| t.pause + t.state),
    ]
    .join("; ")
}

/// How long the guest stands still, with files on the disk of the temporary directory.
#[test]
#[ignore = "only measures"]
fn measure_the_time_of_a_save() {
    if !measure::wanted() {
        return;
    }
    let host = Host::open().unwrap();
    let guest = Guest::new(256 << 20, false);
    for files in [Files::in_memory(), Files::on_disk()] {
        let times: Vec<_> = (0..50)
            .map(|_| guest.save_and_resume(&files, &host).times)
            .collect();
        let used = files.ram.metadata().unwrap().blocks() * 512;
        let place = files.directory.as_ref().map_or("memory", |_| "disk");
        println!("{place}, {} MiB of RAM: {}", used >> 20, describe(&times));
    }
    guest.end();
}

/// How long the operator waits for the end if the RAM is being written.
#[test]
#[ignore = "only measures"]
fn measure_the_end_during_a_save() {
    if !measure::wanted() {
        return;
    }
    let mut times = Vec::new();
    for round in 1..=10 {
        let guest = Guest::new(2 << 30, true);
        let files = Files::on_disk();
        let handle = guest.handle.clone();
        let ram = files.ram.try_clone().unwrap();
        // At another place each time.
        let begin = round * (150 << 20);
        let end = thread::spawn(move || {
            while ram.metadata().unwrap().blocks() * 512 < begin {
                thread::sleep(Duration::from_millis(1));
            }
            let start = Instant::now();
            assert!(handle.end());
            start
        });
        let borrowed = SaveFiles {
            state: &files.state,
            ram: &files.ram,
        };
        let result = guest.handle.save(&borrowed, TIMEOUT, &|| false);
        let start = wait::join(end, TIMEOUT);
        let save = start.elapsed();
        assert!(result.is_err());
        assert_eq!(wait::join(guest.thread, TIMEOUT).unwrap(), End::Requested);
        times.push((save, start.elapsed()));
    }
    for (what, part) in [("save", 0), ("machine", 1)] {
        let mut times: Vec<_> = times.iter().map(|t| [t.0, t.1][part]).collect();
        times.sort_unstable();
        println!(
            "the {what} ended after {:.1?}, at most {:.1?}",
            times[5], times[9]
        );
    }
}
