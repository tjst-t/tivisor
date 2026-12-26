//! Looks into a guest that waits, and lets it do something else.

use super::*;

impl MachineHandle {
    /// Replaces what the first vCPU executes next. Its code must be in RAM, at the same address in
    /// the page tables of the guest.
    pub(crate) fn replace_code(&self, code: &'static [u8]) {
        self.pause(Duration::MAX).unwrap();
        {
            let state = self.0.lock();
            let Phase::Running { source, vcpus, .. } = &state.phase else {
                panic!("the VM does not run");
            };
            let paused = vcpus.paused().unwrap();
            let addresses = paused.on_each(|vcpu| vcpu.registers().unwrap().general.rip);
            source.vm.write_ram(addresses.unwrap()[0], code).unwrap();
        }
        self.resume(Duration::MAX).unwrap();
    }

    /// What is in RAM at `address`.
    pub(crate) fn read_ram(&self, address: u64, len: usize) -> Vec<u8> {
        let state = self.0.lock();
        let Phase::Running { source, .. } = &state.phase else {
            panic!("the VM does not run");
        };
        let mut data = vec![0; len];
        source.vm.read_ram(address, &mut data).unwrap();
        data
    }
}
