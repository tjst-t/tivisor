//! The registers of a virtio device and the rules for the driver (S-Q2 to S-Q4).
//!
//! Nothing here reads or writes RAM or needs the host.

use std::sync::Arc;

use super::{Description, EVENT_INDEX, INDIRECT_DESCRIPTORS, VERSION_1};
use crate::device_state::InvalidState;
use crate::memory::GuestMemory;
use crate::saved::format::record;
use crate::virtqueue::{Ring, RingAddresses, Violation};

/// Bits of the device status.
pub(super) const ACKNOWLEDGE: u8 = 1 << 0;
pub(super) const DRIVER: u8 = 1 << 1;
pub(super) const DRIVER_OK: u8 = 1 << 2;
pub(super) const FEATURES_OK: u8 = 1 << 3;
pub(super) const NEEDS_RESET: u8 = 1 << 6;
pub(super) const FAILED: u8 = 1 << 7;

/// The name in errors about a saved state.
pub(super) const DEVICE: &str = "virtio device";

/// Vector of a queue or of the configuration that sends no interrupt.
pub(super) const NO_VECTOR: u16 = 0xffff;

/// Bits of the ISR status.
pub(super) const QUEUE_INTERRUPT: u8 = 1 << 0;
pub(super) const CONFIG_INTERRUPT: u8 = 1 << 1;

/// Offsets in the common configuration.
pub(super) mod common {
    pub(in super::super) const DEVICE_FEATURE_SELECT: u64 = 0x00;
    pub(in super::super) const DEVICE_FEATURE: u64 = 0x04;
    pub(in super::super) const DRIVER_FEATURE_SELECT: u64 = 0x08;
    pub(in super::super) const DRIVER_FEATURE: u64 = 0x0c;
    pub(in super::super) const CONFIG_VECTOR: u64 = 0x10;
    pub(in super::super) const QUEUE_COUNT: u64 = 0x12;
    pub(in super::super) const STATUS: u64 = 0x14;
    pub(in super::super) const GENERATION: u64 = 0x15;
    pub(in super::super) const QUEUE_SELECT: u64 = 0x16;
    pub(in super::super) const QUEUE_SIZE: u64 = 0x18;
    pub(in super::super) const QUEUE_VECTOR: u64 = 0x1a;
    pub(in super::super) const QUEUE_ENABLE: u64 = 0x1c;
    pub(in super::super) const QUEUE_NOTIFY_OFFSET: u64 = 0x1e;
    pub(in super::super) const QUEUE_DESCRIPTORS: u64 = 0x20;
    pub(in super::super) const QUEUE_AVAILABLE: u64 = 0x28;
    pub(in super::super) const QUEUE_USED: u64 = 0x30;
    /// Later fields belong to features that this device does not offer.
    pub(in super::super) const LEN: u64 = 0x38;
}

/// The most queues and the largest device configuration that a saved state can have. These are
/// the limits of `VirtioPci::new`.
pub(super) const MAX_QUEUES: usize = 127;
const MAX_CONFIG: usize = 4096;

/// The registers of a virtio device, for saving them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistersState {
    /// All features that the driver could choose. A newer version of the device must not show
    /// others.
    pub offered_features: u64,
    /// The features that the driver has written.
    pub driver_features: u64,
    /// Which half of the offered features the driver sees.
    pub device_feature_select: u32,
    /// Which half of its features the driver writes.
    pub driver_feature_select: u32,
    /// The device status.
    pub status: u8,
    /// The vector for changes of the configuration.
    pub config_vector: u16,
    /// The number of the selected queue, which may not exist.
    pub queue_select: u16,
    /// The registers of each queue.
    pub queues: Vec<QueueRegistersState>,
    /// The ISR status.
    pub isr: u8,
    /// The device configuration.
    pub config: Vec<u8>,
    /// Counts the changes of the configuration.
    pub generation: u8,
    /// Whether the driver has read this generation.
    pub generation_read: bool,
}

record!(RegistersState {
    offered_features: u64,
    driver_features: u64,
    device_feature_select: u32,
    driver_feature_select: u32,
    status: u8,
    config_vector: u16,
    queue_select: u16,
    queues: Vec<QueueRegistersState> [MAX_QUEUES],
    isr: u8,
    config: Vec<u8> [MAX_CONFIG],
    generation: u8,
    generation_read: bool,
});

/// The registers of a queue, for saving them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRegistersState {
    /// The number of descriptors that the driver finds after a reset. The device must have the
    /// same, because the driver can remember it.
    pub max_size: u16,
    /// The number of descriptors.
    pub size: u16,
    /// The vector for its interrupts.
    pub vector: u16,
    /// Address of the descriptors.
    pub descriptors: u64,
    /// Address of the available ring.
    pub available: u64,
    /// Address of the used ring.
    pub used: u64,
    /// Whether the driver has enabled it.
    pub enabled: bool,
}

record!(QueueRegistersState {
    max_size: u16,
    size: u16,
    vector: u16,
    descriptors: u64,
    available: u64,
    used: u64,
    enabled: bool,
});

#[derive(Debug)]
struct QueueRegisters {
    max_size: u16,
    size: u16,
    vector: u16,
    descriptors: u64,
    available: u64,
    used: u64,
    enabled: bool,
    /// From when the queue is enabled until the device starts.
    ring: Option<Ring>,
}

impl QueueRegisters {
    fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            vector: NO_VECTOR,
            descriptors: 0,
            available: 0,
            used: 0,
            enabled: false,
            ring: None,
        }
    }

    fn state(&self) -> QueueRegistersState {
        // Names all fields, so that none can be forgotten.
        let Self {
            max_size,
            size,
            vector,
            descriptors,
            available,
            used,
            enabled,
            // Follows from the others.
            ring: _,
        } = self;
        QueueRegistersState {
            max_size: *max_size,
            size: *size,
            vector: *vector,
            descriptors: *descriptors,
            available: *available,
            used: *used,
            enabled: *enabled,
        }
    }

    /// Checks the addresses of an enabled queue, but reads nothing there.
    fn restored(memory: &Arc<GuestMemory>, state: &QueueRegistersState) -> Result<Self, Violation> {
        // Names all fields, so that none can be forgotten.
        let &QueueRegistersState {
            max_size,
            size,
            vector,
            descriptors,
            available,
            used,
            enabled,
        } = state;
        let addresses = RingAddresses {
            size,
            descriptors,
            available,
            used,
        };
        let ring = enabled.then(|| Ring::new(memory, max_size, &addresses));
        Ok(Self {
            max_size,
            size,
            vector,
            descriptors,
            available,
            used,
            enabled,
            ring: ring.transpose()?,
        })
    }

    /// Whether the driver has not set up anything but the vector.
    fn is_new(&self) -> bool {
        let new = Self {
            vector: self.vector,
            ..Self::new(self.max_size)
        };
        self.state() == new.state()
    }
}

/// What the device needs to start.
#[derive(Debug)]
pub(super) struct Start {
    pub(super) features: u64,
    /// The rings of the enabled queues, each at the index of its queue.
    pub(super) rings: Vec<Option<Ring>>,
}

/// What the driver asked for and the control thread has to do.
#[derive(Debug)]
pub(super) enum Work {
    /// Reset the device, and then call [`Registers::reset`].
    Reset,
    Start(Start),
}

#[derive(Debug)]
pub(super) struct Registers {
    /// All features that the driver can choose.
    offered: u64,
    accepts_features: fn(u64) -> bool,
    /// Number of MSI-X vectors.
    vectors: u16,

    status: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    config_vector: u16,
    queue_select: u16,
    queues: Box<[QueueRegisters]>,
    isr: u8,

    config: Box<[u8]>,
    generation: u8,
    /// Whether the driver has read this generation, so that the next change needs another
    /// number.
    generation_read: bool,

    /// The driver has written 0 to the status, and the reset is not finished.
    reset_requested: bool,
    /// The driver has set DRIVER_OK, and the control thread has not seen it.
    start_requested: bool,
}

impl Registers {
    pub(super) fn new(description: &Description, vectors: u16) -> Self {
        let sizes = description.queue_sizes.iter();
        Self {
            offered: description.features | VERSION_1 | EVENT_INDEX | INDIRECT_DESCRIPTORS,
            accepts_features: description.accepts_features,
            vectors,
            status: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            config_vector: NO_VECTOR,
            queue_select: 0,
            queues: sizes.map(|&size| QueueRegisters::new(size)).collect(),
            isr: 0,
            config: description.config.clone().into(),
            generation: 0,
            generation_read: false,
            reset_requested: false,
            start_requested: false,
        }
    }

    pub(super) fn status(&self) -> u8 {
        self.status
    }

    /// Ends the reset that the driver asked for. The configuration of the device and its
    /// generation stay.
    pub(super) fn reset(&mut self) {
        self.status = 0;
        self.device_feature_select = 0;
        self.driver_feature_select = 0;
        self.driver_features = 0;
        self.config_vector = NO_VECTOR;
        self.queue_select = 0;
        for queue in &mut self.queues {
            *queue = QueueRegisters::new(queue.max_size);
        }
        self.isr = 0;
        self.reset_requested = false;
        self.start_requested = false;
    }

    /// Stops the device until the next reset (S-Q5).
    pub(super) fn set_needs_reset(&mut self) {
        self.status |= NEEDS_RESET;
        self.start_requested = false;
    }

    /// Ends the reset that the driver asked for without doing it. The driver never reads 0.
    pub(super) fn refuse_reset(&mut self) {
        self.reset_requested = false;
        self.set_needs_reset();
    }

    /// Whether [`Self::work`] would return something.
    pub(super) fn has_work(&self) -> bool {
        self.reset_requested || self.start_requested
    }

    /// What the control thread has to do. A reset is returned until it is finished.
    pub(super) fn work(&mut self) -> Option<Work> {
        if self.reset_requested {
            return Some(Work::Reset);
        }
        std::mem::take(&mut self.start_requested).then(|| Work::Start(self.take_start()))
    }

    /// What the device needs to start. The driver has set DRIVER_OK.
    fn take_start(&mut self) -> Start {
        let rings = self.queues.iter_mut().map(|queue| queue.ring.take());
        Start {
            features: self.driver_features,
            rings: rings.collect(),
        }
    }

    /// The state, unless the control thread still has something to do.
    pub(super) fn state(&self) -> Option<RegistersState> {
        // Names all fields, so that none can be forgotten.
        let Self {
            offered,
            accepts_features: _,
            vectors: _,
            status,
            device_feature_select,
            driver_feature_select,
            driver_features,
            config_vector,
            queue_select,
            queues,
            isr,
            config,
            generation,
            generation_read,
            reset_requested: _,
            start_requested: _,
        } = self;
        (!self.has_work()).then(|| RegistersState {
            offered_features: *offered,
            driver_features: *driver_features,
            device_feature_select: *device_feature_select,
            driver_feature_select: *driver_feature_select,
            status: *status,
            config_vector: *config_vector,
            queue_select: *queue_select,
            queues: queues.iter().map(QueueRegisters::state).collect(),
            isr: *isr,
            config: config.to_vec(),
            generation: *generation,
            generation_read: *generation_read,
        })
    }

    /// Continues with a state. If the driver has started the device and it has not failed, this
    /// returns what the device needs for that. After an error nothing has changed.
    pub(super) fn set_state(
        &mut self,
        memory: &Arc<GuestMemory>,
        state: &RegistersState,
    ) -> Result<Option<Start>, InvalidState> {
        const STATUS: u8 = ACKNOWLEDGE | DRIVER | DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED;
        // Names all fields, so that none can be forgotten.
        let &RegistersState {
            offered_features,
            driver_features,
            device_feature_select,
            driver_feature_select,
            status,
            config_vector,
            queue_select,
            ref queues,
            isr,
            ref config,
            generation,
            generation_read,
        } = state;
        let has = |bit| status & bit != 0;
        let is_vector = |vector| self.valid_vector(vector) == vector;
        InvalidState::check(
            DEVICE,
            &[
                (
                    offered_features & !self.offered == 0 && offered_features & VERSION_1 != 0,
                    "the offered features",
                ),
                (
                    status & !STATUS == 0 && (has(FEATURES_OK) || !has(DRIVER_OK)),
                    "the status",
                ),
                (
                    is_vector(config_vector) && queues.iter().all(|q| is_vector(q.vector)),
                    "a vector",
                ),
                (queues.len() == self.queues.len(), "the number of queues"),
                (
                    self.queues
                        .iter()
                        .zip(queues)
                        .all(|(queue, state)| queue.max_size == state.max_size),
                    "the largest size of a queue",
                ),
                (
                    isr & !(QUEUE_INTERRUPT | CONFIG_INTERRUPT) == 0,
                    "the ISR status",
                ),
                (
                    config.len() == self.config.len(),
                    "the size of the device configuration",
                ),
            ],
        )?;
        let restored = queues
            .iter()
            .map(|state| QueueRegisters::restored(memory, state));
        let queues = restored
            .collect::<Result<Box<[_]>, _>>()
            .map_err(|_| InvalidState {
                device: DEVICE,
                item: "the size or the addresses of a queue",
            })?;
        let mut new = Self {
            offered: offered_features,
            accepts_features: self.accepts_features,
            vectors: self.vectors,
            status,
            device_feature_select,
            driver_feature_select,
            driver_features,
            config_vector,
            queue_select,
            queues,
            isr,
            config: config.as_slice().into(),
            generation,
            generation_read,
            reset_requested: false,
            start_requested: false,
        };
        InvalidState::check(
            DEVICE,
            &[
                (
                    !has(FEATURES_OK) || new.can_accept_features(),
                    "the features of the driver",
                ),
                (
                    has(FEATURES_OK) || new.queues.iter().all(QueueRegisters::is_new),
                    "a queue before the features",
                ),
            ],
        )?;
        let start = has(DRIVER_OK) && !has(NEEDS_RESET);
        let start = start.then(|| new.take_start());
        *self = new;
        Ok(start)
    }

    /// The vector of a queue.
    pub(super) fn queue_vector(&self, index: usize) -> u16 {
        self.queues.get(index).map_or(NO_VECTOR, |q| q.vector)
    }

    pub(super) fn config_vector(&self) -> u16 {
        self.config_vector
    }

    pub(super) fn isr(&self) -> u8 {
        self.isr
    }

    pub(super) fn add_to_isr(&mut self, bits: u8) {
        self.isr |= bits;
    }

    /// Reading the ISR status clears it.
    pub(super) fn take_isr(&mut self) -> u8 {
        std::mem::take(&mut self.isr)
    }

    /// The device configuration.
    pub(super) fn config(&self) -> &[u8] {
        &self.config
    }

    /// Reads from the device configuration. The access is inside.
    pub(super) fn read_config(&self, offset: u64, data: &mut [u8]) {
        copy(&self.config, offset, data);
    }

    /// Changes the device configuration.
    pub(super) fn change_config(&mut self, change: impl FnOnce(&mut [u8])) {
        change(&mut self.config);
        if std::mem::take(&mut self.generation_read) {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Reads any bytes of the common configuration.
    pub(super) fn read_common(&mut self, offset: u64, data: &mut [u8]) {
        let half = |value: u64, select: u32| match select {
            0 => value as u32,
            1 => (value >> 32) as u32,
            _ => 0,
        };
        let mut image = [0; common::LEN as usize];
        let mut put = |offset: u64, value: &[u8]| {
            image[offset as usize..][..value.len()].copy_from_slice(value);
        };
        put(
            common::DEVICE_FEATURE_SELECT,
            &self.device_feature_select.to_le_bytes(),
        );
        let offered = half(self.offered, self.device_feature_select);
        put(common::DEVICE_FEATURE, &offered.to_le_bytes());
        put(
            common::DRIVER_FEATURE_SELECT,
            &self.driver_feature_select.to_le_bytes(),
        );
        let chosen = half(self.driver_features, self.driver_feature_select);
        put(common::DRIVER_FEATURE, &chosen.to_le_bytes());
        put(common::CONFIG_VECTOR, &self.config_vector.to_le_bytes());
        put(
            common::QUEUE_COUNT,
            &(self.queues.len() as u16).to_le_bytes(),
        );
        put(common::STATUS, &[self.status]);
        put(common::GENERATION, &[self.generation]);
        put(common::QUEUE_SELECT, &self.queue_select.to_le_bytes());
        put(common::QUEUE_VECTOR, &NO_VECTOR.to_le_bytes());
        // A queue that does not exist has the size 0.
        if let Some(queue) = self.queues.get(usize::from(self.queue_select)) {
            put(common::QUEUE_SIZE, &queue.size.to_le_bytes());
            put(common::QUEUE_VECTOR, &queue.vector.to_le_bytes());
            put(
                common::QUEUE_ENABLE,
                &u16::from(queue.enabled).to_le_bytes(),
            );
            put(
                common::QUEUE_NOTIFY_OFFSET,
                &self.queue_select.to_le_bytes(),
            );
            put(common::QUEUE_DESCRIPTORS, &queue.descriptors.to_le_bytes());
            put(common::QUEUE_AVAILABLE, &queue.available.to_le_bytes());
            put(common::QUEUE_USED, &queue.used.to_le_bytes());
        }
        copy(&image, offset, data);
        let end = offset + data.len() as u64;
        self.generation_read |= (offset..end).contains(&common::GENERATION);
    }

    /// Writes to the common configuration. Returns whether the control thread has something
    /// to do. After an error, the device needs a reset.
    ///
    /// Only accesses to one whole field have an effect. The fields of 64 bits consist of two
    /// halves.
    pub(super) fn write_common(
        &mut self,
        memory: &Arc<GuestMemory>,
        offset: u64,
        data: &[u8],
    ) -> Result<bool, Violation> {
        if let ([low, high], []) = data.as_chunks::<4>() {
            // The first half of a field is at a multiple of 8, which excludes other fields.
            if offset >= common::QUEUE_DESCRIPTORS && offset.is_multiple_of(8) {
                self.write_common(memory, offset, low)?;
                return self.write_common(memory, offset + 4, high);
            }
        }
        if self.reset_requested && offset != common::STATUS {
            return Ok(false);
        }
        match (offset, data) {
            (common::STATUS, &[value]) => return Ok(self.write_status(value)),
            (_, &[a, b]) => {
                let value = u16::from_le_bytes([a, b]);
                match offset {
                    common::CONFIG_VECTOR => self.config_vector = self.valid_vector(value),
                    common::QUEUE_SELECT => self.queue_select = value,
                    common::QUEUE_VECTOR => {
                        let vector = self.valid_vector(value);
                        if let Some(queue) = self.queues.get_mut(usize::from(self.queue_select)) {
                            queue.vector = vector;
                        }
                    }
                    common::QUEUE_SIZE => {
                        if let Some(queue) = self.changeable_queue() {
                            queue.size = value;
                        }
                    }
                    common::QUEUE_ENABLE if value == 1 => self.enable_queue(memory)?,
                    _ => {}
                }
            }
            (_, &[a, b, c, d]) => self.write_u32(offset, u32::from_le_bytes([a, b, c, d])),
            _ => {}
        }
        Ok(false)
    }

    fn write_u32(&mut self, offset: u64, value: u32) {
        match offset {
            common::DEVICE_FEATURE_SELECT => self.device_feature_select = value,
            common::DRIVER_FEATURE_SELECT => self.driver_feature_select = value,
            common::DRIVER_FEATURE if self.status & FEATURES_OK == 0 => {
                match self.driver_feature_select {
                    0 => set_half(&mut self.driver_features, 0, value),
                    1 => set_half(&mut self.driver_features, 1, value),
                    // No such feature exists, and the driver can read that it has none.
                    _ => {}
                }
            }
            common::QUEUE_DESCRIPTORS..common::LEN => {
                let half = (offset % 8 / 4) as u32;
                if !offset.is_multiple_of(4) {
                    return;
                }
                if let Some(queue) = self.changeable_queue() {
                    let field = match offset / 8 * 8 {
                        common::QUEUE_DESCRIPTORS => &mut queue.descriptors,
                        common::QUEUE_AVAILABLE => &mut queue.available,
                        _ => &mut queue.used,
                    };
                    set_half(field, half, value);
                }
            }
            _ => {}
        }
    }

    fn valid_vector(&self, vector: u16) -> u16 {
        if vector < self.vectors {
            vector
        } else {
            NO_VECTOR
        }
    }

    /// The selected queue, if the driver may change its size and addresses now.
    fn changeable_queue(&mut self) -> Option<&mut QueueRegisters> {
        if self.status & (FEATURES_OK | DRIVER_OK) != FEATURES_OK {
            return None;
        }
        let queue = self.queues.get_mut(usize::from(self.queue_select))?;
        (!queue.enabled).then_some(queue)
    }

    fn enable_queue(&mut self, memory: &Arc<GuestMemory>) -> Result<(), Violation> {
        let Some(queue) = self.changeable_queue() else {
            return Ok(());
        };
        let addresses = RingAddresses {
            size: queue.size,
            descriptors: queue.descriptors,
            available: queue.available,
            used: queue.used,
        };
        queue.ring = Some(Ring::new(memory, queue.max_size, &addresses)?);
        queue.enabled = true;
        Ok(())
    }

    /// Returns whether the control thread has to start or reset the device.
    fn write_status(&mut self, value: u8) -> bool {
        if value == 0 {
            self.reset_requested = true;
            return true;
        }
        if self.reset_requested {
            return false;
        }
        if value & FAILED != 0 {
            self.status |= FAILED;
            return false;
        }
        // The driver must not clear a bit. It may not know the one that the device sets.
        if self.status & !NEEDS_RESET & !value != 0 {
            return false;
        }
        let mut new = value & (ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK) & !self.status;
        if new & FEATURES_OK != 0 && !self.can_accept_features() {
            new &= !FEATURES_OK;
        }
        if (self.status | new) & FEATURES_OK == 0 {
            new &= !DRIVER_OK;
        }
        self.status |= new;
        let start = new & DRIVER_OK != 0 && self.status & NEEDS_RESET == 0;
        // Another vCPU can write before the control thread has seen the request.
        self.start_requested |= start;
        start
    }

    fn can_accept_features(&self) -> bool {
        let features = self.driver_features;
        features & !self.offered == 0
            && features & VERSION_1 != 0
            && (self.accepts_features)(features)
    }
}

/// Replaces the lower half (0) or the upper half (1).
fn set_half(field: &mut u64, half: u32, value: u32) {
    let shift = half * 32;
    *field = *field & !(0xffff_ffff << shift) | u64::from(value) << shift;
}

/// Copies from `offset` of `from`. Bytes after the end stay as they are.
fn copy(from: &[u8], offset: u64, data: &mut [u8]) {
    let rest = from.iter().skip(offset as usize);
    for (to, from) in data.iter_mut().zip(rest) {
        *to = *from;
    }
}
