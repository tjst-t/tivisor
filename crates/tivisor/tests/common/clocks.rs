//! Reading the clocks of a VM.

use std::thread;
use std::time::Duration;

use tivisor::clock::{ClockError, ClockMoment, ClockState, VcpuClock};
use tivisor::vm::Vm;

/// The host can be too busy to read the clocks at one moment, but not every time. `vcpus`
/// returns the clocks of the vCPUs for one attempt.
pub fn read_clocks(vm: &Vm, vcpus: impl Fn() -> Vec<VcpuClock>) -> (ClockState, ClockMoment) {
    for _ in 0..1000 {
        match vm.clocks(vcpus()) {
            Err(ClockError::Imprecise { .. }) => thread::sleep(Duration::from_millis(1)),
            result => return result.unwrap(),
        }
    }
    panic!("the clocks cannot be read");
}
