//! A PCI device for tests.

use std::sync::{Arc, Mutex};

use tivisor::bus::ConfigChange;
use tivisor::config_space::{Bar, BarKind, ConfigSpace, Decoding, Identity};
use tivisor::pci::{PciFunction, PciRoot};

/// Its BARs contain nothing but memory. The first 4 bytes of each are its ID.
pub struct TestDevice {
    space: Mutex<ConfigSpace>,
    content: [Mutex<Vec<u8>>; 6],
}

impl TestDevice {
    pub const BARS: [(u8, Bar); 3] = [
        (
            0,
            Bar {
                kind: BarKind::Memory32,
                size: 0x1000,
            },
        ),
        (
            1,
            Bar {
                kind: BarKind::Ports,
                size: 0x10,
            },
        ),
        (
            2,
            Bar {
                kind: BarKind::Memory64 { prefetchable: true },
                size: 0x1_0000,
            },
        ),
    ];

    pub fn new(id: u32) -> Self {
        let mut space = ConfigSpace::new(&Identity {
            vendor: 0x1234,
            device: 0x5678,
            class: [0xff, 0, 0],
            ..Identity::default()
        });
        let mut content = [const { Mutex::new(Vec::new()) }; 6];
        for (index, bar) in Self::BARS {
            space.add_bar(index, bar);
            let content = content[usize::from(index)].get_mut().unwrap();
            content.extend(id.to_le_bytes());
            content.resize(bar.size as usize, 0);
        }
        Self {
            space: Mutex::new(space),
            content,
        }
    }

    /// Adds devices in the slots 5 and 6, whose IDs are the same numbers.
    pub fn add_two(root: &mut PciRoot) -> [Arc<Self>; 2] {
        [5, 6].map(|slot| {
            let device = Arc::new(Self::new(slot.into()));
            root.add(slot, Arc::<Self>::clone(&device)).unwrap();
            device
        })
    }

    pub fn content(&self, bar: usize, offset: usize) -> u32 {
        let content = self.content[bar].lock().unwrap();
        u32::from_le_bytes(content[offset..offset + 4].try_into().unwrap())
    }
}

impl PciFunction for TestDevice {
    fn config_read(&self, offset: usize, data: &mut [u8]) {
        self.space.lock().unwrap().read(offset, data);
    }

    fn config_write(&self, offset: usize, data: &[u8]) -> Option<ConfigChange> {
        self.space.lock().unwrap().write(offset, data)
    }

    fn decoding(&self) -> Decoding {
        self.space.lock().unwrap().decoding()
    }

    fn bar_read(&self, bar: u8, offset: u64, data: &mut [u8]) -> Option<ConfigChange> {
        let content = self.content[usize::from(bar)].lock().unwrap();
        data.copy_from_slice(&content[offset as usize..][..data.len()]);
        None
    }

    fn bar_write(&self, bar: u8, offset: u64, data: &[u8]) -> Option<ConfigChange> {
        let mut content = self.content[usize::from(bar)].lock().unwrap();
        // The ID is read-only.
        let start = offset as usize;
        for (i, byte) in (start..).zip(data).filter(|(i, _)| *i >= 4) {
            content[i] = *byte;
        }
        None
    }
}
