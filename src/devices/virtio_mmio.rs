//! Virtio-mmio transport.

use virtio_queue::QueueT as _;

/// Size of one virtio-mmio register window (including config space).
pub const MMIO_SIZE: u64 = 0x1000;

/// Transport feature: virtio 1.0+.
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Ring feature: a chain may keep its descriptors in a table of its own.
pub const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
/// Ring feature: each side tells the other how far it may progress before it has to notify.
pub const VIRTIO_RING_F_EVENT_IDX: u64 = 1 << 29;
/// Ring features offered for every device. They hold as long as devices take chains with
/// [`VirtioMmio::pop`] and interrupt with [`VirtioMmio::signal_used`].
const RING_FEATURES: u64 = VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX;

const MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const MMIO_VERSION: u32 = 2;
const VENDOR_ID: u32 = 0x10_00;

const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 128;
const VIRTIO_MMIO_INT_VRING: u32 = 1;

const REG_MAGIC: u64 = 0x00;
const REG_VERSION: u64 = 0x04;
const REG_DEVICE_ID: u64 = 0x08;
const REG_VENDOR_ID: u64 = 0x0c;
const REG_DEVICE_FEATURES: u64 = 0x10;
const REG_DEVICE_FEATURES_SEL: u64 = 0x14;
const REG_DRIVER_FEATURES: u64 = 0x20;
const REG_DRIVER_FEATURES_SEL: u64 = 0x24;
const REG_QUEUE_SEL: u64 = 0x30;
const REG_QUEUE_NUM_MAX: u64 = 0x34;
const REG_QUEUE_NUM: u64 = 0x38;
const REG_QUEUE_READY: u64 = 0x44;
/// Guest writes the queue index here to notify the device.
pub const REG_QUEUE_NOTIFY: u64 = 0x50;
const REG_INTERRUPT_STATUS: u64 = 0x60;
const REG_INTERRUPT_ACK: u64 = 0x64;
const REG_STATUS: u64 = 0x70;
const REG_QUEUE_DESC_LOW: u64 = 0x80;
const REG_QUEUE_DESC_HIGH: u64 = 0x84;
const REG_QUEUE_AVAIL_LOW: u64 = 0x90;
const REG_QUEUE_AVAIL_HIGH: u64 = 0x94;
const REG_QUEUE_USED_LOW: u64 = 0xa0;
const REG_QUEUE_USED_HIGH: u64 = 0xa4;
const REG_CONFIG_GENERATION: u64 = 0xfc;
/// Start of device-specific config space within the MMIO window.
pub const REG_CONFIG: u64 = 0x100;

/// Virtio-mmio transport state: registers, queues, and IRQ signalling.
pub struct VirtioMmio {
    base: u64,
    device_id: u32,
    device_features: u64,
    status: u8,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    interrupt_status: u32,
    /// Number of device resets so far.
    reset_count: u64,
    irq_fd: vmm_sys_util::eventfd::EventFd,
    /// Signaled by KVM ioeventfd on `QueueNotify` writes (and software kicks).
    notify_fd: vmm_sys_util::eventfd::EventFd,
    queues: Vec<virtio_queue::Queue>,
}

impl VirtioMmio {
    /// Create transport registers and queues.
    /// Call [`register_irq`] and [`register_ioeventfds`] before the guest runs.
    pub fn new(
        base: u64,
        device_id: u32,
        device_features: u64,
        num_queues: usize,
        queue_max_size: u16,
    ) -> crate::error::Result<Self> {
        if num_queues == 0 {
            return Err(crate::error::Error::Virtio(
                "virtio-mmio requires at least one queue".into(),
            ));
        }
        let irq_fd = vmm_sys_util::eventfd::EventFd::new(libc::EFD_NONBLOCK)
            .map_err(|e| crate::error::Error::Virtio(e.to_string()))?;
        let notify_fd = vmm_sys_util::eventfd::EventFd::new(libc::EFD_NONBLOCK)
            .map_err(|e| crate::error::Error::Virtio(e.to_string()))?;

        let mut queues = Vec::with_capacity(num_queues);
        for _ in 0..num_queues {
            queues.push(
                virtio_queue::Queue::new(queue_max_size)
                    .map_err(|e| crate::error::Error::Virtio(e.to_string()))?,
            );
        }

        Ok(Self {
            base,
            device_id,
            device_features: device_features | RING_FEATURES,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            interrupt_status: 0,
            reset_count: 0,
            irq_fd,
            notify_fd,
            queues,
        })
    }

    /// Wire the transport irqfd to GSI `irq` on the VM.
    pub fn register_irq(&self, vm: &kvm_ioctls::VmFd, irq: u32) -> Result<(), kvm_ioctls::Error> {
        vm.register_irqfd(&self.irq_fd, irq)
    }

    /// Register KVM ioeventfds so guest writes to `QueueNotify` signal [`notify_fd`].
    pub fn register_ioeventfds(&self, vm: &kvm_ioctls::VmFd) -> Result<(), kvm_ioctls::Error> {
        let addr = kvm_ioctls::IoEventAddress::Mmio(self.base + REG_QUEUE_NOTIFY);
        for index in 0..self.queues.len() {
            vm.register_ioevent(&self.notify_fd, &addr, index as u32)?;
        }
        Ok(())
    }

    /// EventFd that fires when the guest notifies any queue via ioeventfd.
    /// Devices also write this fd for software kick / stop and MMIO notify fallback.
    pub fn notify_fd(&self) -> &vmm_sys_util::eventfd::EventFd {
        &self.notify_fd
    }

    pub fn driver_features(&self) -> u64 {
        self.driver_features
    }

    /// Number of device resets so far. A chain popped under an earlier count belongs to a queue
    /// the driver has since torn down and must not be completed.
    pub fn reset_count(&self) -> u64 {
        self.reset_count
    }

    pub fn queue(&self, index: u32) -> Option<&virtio_queue::Queue> {
        self.queues.get(index as usize)
    }

    pub fn queue_mut(&mut self, index: u32) -> Option<&mut virtio_queue::Queue> {
        self.queues.get_mut(index as usize)
    }

    /// Read MMIO registers or device config (`config` is little-endian device layout).
    pub fn read(&self, addr: u64, data: &mut [u8], config: &[u8]) {
        let offset = addr - self.base;
        let config_end = REG_CONFIG + config.len() as u64;
        if (REG_CONFIG..config_end).contains(&offset) {
            for (i, byte) in data.iter_mut().enumerate() {
                let idx = (offset - REG_CONFIG) as usize + i;
                *byte = config.get(idx).copied().unwrap_or(0);
            }
            return;
        }
        write_le(data, self.read_reg(offset));
    }

    /// Write MMIO registers.
    pub fn write(
        &mut self,
        addr: u64,
        data: &[u8],
        mem: &vm_memory::GuestMemoryMmap<()>,
    ) -> crate::error::Result<Option<u32>> {
        let offset = addr - self.base;
        let value = read_le(data);
        self.write_reg(offset, value, mem)
    }

    /// Take the next available chain from `queue`.
    ///
    /// When the queue is empty, the driver is asked to notify on its next buffer and the queue
    /// is checked once more, in case a buffer arrived before that request became visible. A
    /// device that stops on `None` is therefore woken again. A device that stops for a reason
    /// of its own while buffers remain has to come back by itself.
    pub fn pop<'m>(
        &mut self,
        queue: u32,
        mem: &'m vm_memory::GuestMemoryMmap<()>,
    ) -> Option<virtio_queue::DescriptorChain<&'m vm_memory::GuestMemoryMmap<()>>> {
        let queue = self
            .queues
            .get_mut(queue as usize)
            .filter(|queue| queue.ready())?;
        queue.pop_descriptor_chain(mem).or_else(|| {
            queue
                .enable_notification(mem)
                .is_ok_and(|more| more)
                .then(|| queue.pop_descriptor_chain(mem))
                .flatten()
        })
    }

    /// Interrupt the driver for buffers added to the used ring of each of `queues`, unless it
    /// asked not to be interrupted for them.
    pub fn signal_used(
        &mut self,
        mem: &vm_memory::GuestMemoryMmap<()>,
        queues: impl IntoIterator<Item = u32>,
    ) -> crate::error::Result<()> {
        // Every queue is asked, because the answer also restarts its count of used buffers.
        let wanted = queues.into_iter().fold(false, |wanted, queue| {
            wanted
                | self
                    .queues
                    .get_mut(queue as usize)
                    .is_some_and(|queue| queue.needs_notification(mem).unwrap_or(true))
        });
        if wanted {
            self.interrupt_status |= VIRTIO_MMIO_INT_VRING;
            self.irq_fd
                .write(1)
                .map_err(|e| crate::error::Error::Virtio(e.to_string()))?;
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        self.status = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.interrupt_status = 0;
        self.reset_count += 1;
        for q in &mut self.queues {
            q.reset();
        }
    }

    fn selected_queue(&self) -> Option<&virtio_queue::Queue> {
        self.queues.get(self.queue_sel as usize)
    }

    fn selected_queue_mut(&mut self) -> Option<&mut virtio_queue::Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn read_reg(&self, offset: u64) -> u32 {
        match offset {
            REG_MAGIC => MMIO_MAGIC,
            REG_VERSION => MMIO_VERSION,
            REG_DEVICE_ID => self.device_id,
            REG_VENDOR_ID => VENDOR_ID,
            REG_DEVICE_FEATURES => match self.device_features_sel {
                0 => (self.device_features & 0xffff_ffff) as u32,
                1 => (self.device_features >> 32) as u32,
                _ => 0,
            },
            REG_QUEUE_NUM_MAX => self
                .selected_queue()
                .map(|q| u32::from(q.max_size()))
                .unwrap_or(0),
            REG_QUEUE_READY => self
                .selected_queue()
                .map(|q| u32::from(q.ready()))
                .unwrap_or(0),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => u32::from(self.status),
            REG_CONFIG_GENERATION => 0,
            _ => 0,
        }
    }

    fn write_reg(
        &mut self,
        offset: u64,
        value: u32,
        mem: &vm_memory::GuestMemoryMmap<()>,
    ) -> crate::error::Result<Option<u32>> {
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = value,
            REG_DRIVER_FEATURES => match self.driver_features_sel {
                0 => {
                    self.driver_features = (self.driver_features & !0xffff_ffff) | u64::from(value);
                }
                1 => {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (u64::from(value) << 32);
                }
                _ => {}
            },
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            REG_QUEUE_SEL => self.queue_sel = value,
            REG_QUEUE_NUM => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_size(value as u16);
                }
            }
            REG_QUEUE_READY => {
                if let Some(q) = self.selected_queue_mut() {
                    let ready = value == 1;
                    q.set_ready(ready);
                    if ready && !q.is_valid(mem) {
                        q.set_ready(false);
                    }
                }
            }
            REG_QUEUE_NOTIFY => {
                if (value as usize) < self.queues.len() {
                    return Ok(Some(value));
                }
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !value;
            }
            REG_STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    let goes_live =
                        self.status & STATUS_DRIVER_OK == 0 && value as u8 & STATUS_DRIVER_OK != 0;
                    self.status = value as u8;
                    if self.status & STATUS_FEATURES_OK != 0 {
                        let unknown = self.driver_features & !self.device_features;
                        if unknown != 0 || (self.driver_features & VIRTIO_F_VERSION_1) == 0 {
                            self.status &= !STATUS_FEATURES_OK;
                            self.status |= STATUS_FAILED;
                        }
                    }
                    let event_idx = self.status & STATUS_FEATURES_OK != 0
                        && self.driver_features & VIRTIO_RING_F_EVENT_IDX != 0;
                    for q in &mut self.queues {
                        q.set_event_idx(event_idx);
                        // Whether the driver notifies depends on ring fields the device owns.
                        // Give them a defined value before the first buffer is offered.
                        if goes_live && q.ready() {
                            let _ = q.enable_notification(mem);
                        }
                    }
                }
            }
            REG_QUEUE_DESC_LOW => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_desc_table_address(Some(value), None);
                }
            }
            REG_QUEUE_DESC_HIGH => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_desc_table_address(None, Some(value));
                }
            }
            REG_QUEUE_AVAIL_LOW => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_avail_ring_address(Some(value), None);
                }
            }
            REG_QUEUE_AVAIL_HIGH => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_avail_ring_address(None, Some(value));
                }
            }
            REG_QUEUE_USED_LOW => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_used_ring_address(Some(value), None);
                }
            }
            REG_QUEUE_USED_HIGH => {
                if let Some(q) = self.selected_queue_mut() {
                    q.set_used_ring_address(None, Some(value));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

fn read_le(data: &[u8]) -> u32 {
    let mut buf = [0u8; 4];
    let n = data.len().min(4);
    buf[..n].copy_from_slice(&data[..n]);
    u32::from_le_bytes(buf)
}

fn write_le(data: &mut [u8], value: u32) {
    let bytes = value.to_le_bytes();
    let n = data.len().min(4);
    data[..n].copy_from_slice(&bytes[..n]);
}

/// Driver side of a virtqueue, for device unit tests.
#[cfg(test)]
pub(crate) mod testing {
    use vm_memory::bytes::Bytes as _;

    const DESC_F_NEXT: u16 = 1;
    const DESC_F_WRITE: u16 = 2;
    const DESC_F_INDIRECT: u16 = 4;

    const STATUS_ACKNOWLEDGE: u32 = 1;
    const STATUS_DRIVER: u32 = 2;

    /// Guest memory a [`DriverQueue`] occupies.
    pub(crate) const QUEUE_SPAN: u64 = 0x3000;

    /// One buffer of a chain: guest address, length, and whether the device writes it.
    pub(crate) type Buffer = (u64, u32, bool);

    /// Split virtqueue laid out in guest memory and operated the way a driver would.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct DriverQueue {
        desc_table: u64,
        avail_ring: u64,
        used_ring: u64,
        size: u16,
    }

    impl DriverQueue {
        /// Queue of `size` descriptors occupying [`QUEUE_SPAN`] bytes at `base`.
        pub(crate) fn at(base: u64, size: u16) -> Self {
            Self {
                desc_table: base,
                avail_ring: base + 0x1000,
                used_ring: base + 0x2000,
                size,
            }
        }

        fn write_chain(
            mem: &vm_memory::GuestMemoryMmap<()>,
            table: u64,
            first: u16,
            buffers: &[Buffer],
        ) {
            buffers
                .iter()
                .zip(first..)
                .for_each(|(&(addr, len, writable), at)| {
                    let last = usize::from(at - first) + 1 == buffers.len();
                    let flags = if writable { DESC_F_WRITE } else { 0 }
                        | if last { 0 } else { DESC_F_NEXT };
                    mem.write_obj(
                        virtio_queue::desc::split::Descriptor::new(addr, len, flags, at + 1),
                        vm_memory::GuestAddress(table + u64::from(at) * 16),
                    )
                    .unwrap();
                });
        }

        fn make_available(&self, mem: &vm_memory::GuestMemoryMmap<()>, head: u16) {
            let idx: u16 = mem
                .read_obj(vm_memory::GuestAddress(self.avail_ring + 2))
                .unwrap();
            let entry = self.avail_ring + 4 + u64::from(idx % self.size) * 2;
            mem.write_obj(head, vm_memory::GuestAddress(entry)).unwrap();
            mem.write_obj(
                idx.wrapping_add(1),
                vm_memory::GuestAddress(self.avail_ring + 2),
            )
            .unwrap();
        }

        /// Offer a chain of `buffers` that starts at descriptor `head`.
        pub(crate) fn offer(
            &self,
            mem: &vm_memory::GuestMemoryMmap<()>,
            head: u16,
            buffers: &[Buffer],
        ) {
            Self::write_chain(mem, self.desc_table, head, buffers);
            self.make_available(mem, head);
        }

        /// Offer `buffers` through an indirect table at `table`, referenced by descriptor `head`.
        pub(crate) fn offer_indirect(
            &self,
            mem: &vm_memory::GuestMemoryMmap<()>,
            head: u16,
            table: u64,
            buffers: &[Buffer],
        ) {
            Self::write_chain(mem, table, 0, buffers);
            mem.write_obj(
                virtio_queue::desc::split::Descriptor::new(
                    table,
                    buffers.len() as u32 * 16,
                    DESC_F_INDIRECT,
                    0,
                ),
                vm_memory::GuestAddress(self.desc_table + u64::from(head) * 16),
            )
            .unwrap();
            self.make_available(mem, head);
        }

        pub(crate) fn used_idx(&self, mem: &vm_memory::GuestMemoryMmap<()>) -> u16 {
            mem.read_obj(vm_memory::GuestAddress(self.used_ring + 2))
                .unwrap()
        }

        /// Used length reported for the chain that starts at `head`, if it has been returned.
        pub(crate) fn used_len(
            &self,
            mem: &vm_memory::GuestMemoryMmap<()>,
            head: u16,
        ) -> Option<u32> {
            (0..u64::from(self.used_idx(mem)))
                .map(|n| {
                    let entry = self.used_ring + 4 + n * 8;
                    let id: u32 = mem.read_obj(vm_memory::GuestAddress(entry)).unwrap();
                    let len: u32 = mem.read_obj(vm_memory::GuestAddress(entry + 4)).unwrap();
                    (id, len)
                })
                .find(|&(id, _)| id == u32::from(head))
                .map(|(_, len)| len)
        }

        /// Available index the device asked to be notified at.
        pub(crate) fn avail_event(&self, mem: &vm_memory::GuestMemoryMmap<()>) -> u16 {
            let addr = self.used_ring + 4 + u64::from(self.size) * 8;
            mem.read_obj(vm_memory::GuestAddress(addr)).unwrap()
        }

        /// Whether a driver that negotiated EVENT_IDX notifies after offering its latest
        /// `offered` chains.
        pub(crate) fn notification_due(
            &self,
            mem: &vm_memory::GuestMemoryMmap<()>,
            offered: u16,
        ) -> bool {
            let idx: u16 = mem
                .read_obj(vm_memory::GuestAddress(self.avail_ring + 2))
                .unwrap();
            idx.wrapping_sub(self.avail_event(mem)).wrapping_sub(1) < offered
        }

        /// Ask for an interrupt once the used index passes `value`.
        pub(crate) fn set_used_event(&self, mem: &vm_memory::GuestMemoryMmap<()>, value: u16) {
            let addr = self.avail_ring + 4 + u64::from(self.size) * 2;
            mem.write_obj(value, vm_memory::GuestAddress(addr)).unwrap();
        }
    }

    /// Whether the device raised an interrupt since the last call.
    pub(crate) fn take_interrupt(mmio: &mut super::VirtioMmio) -> bool {
        mmio.interrupt_status = 0;
        mmio.irq_fd.read().is_ok()
    }

    /// Bring `mmio` to DRIVER_OK the way a driver does, accepting `driver_features` and handing
    /// over one ring layout per queue.
    pub(crate) fn activate(
        mmio: &mut super::VirtioMmio,
        mem: &vm_memory::GuestMemoryMmap<()>,
        driver_features: u64,
        queues: &[DriverQueue],
    ) {
        let features = driver_features | super::VIRTIO_F_VERSION_1;
        let mut write = |reg: u64, value: u32| {
            mmio.write_reg(reg, value, mem).unwrap();
        };
        write(super::REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write(super::REG_DRIVER_FEATURES_SEL, 0);
        write(super::REG_DRIVER_FEATURES, features as u32);
        write(super::REG_DRIVER_FEATURES_SEL, 1);
        write(super::REG_DRIVER_FEATURES, (features >> 32) as u32);
        let negotiated = STATUS_ACKNOWLEDGE | STATUS_DRIVER | u32::from(super::STATUS_FEATURES_OK);
        write(super::REG_STATUS, negotiated);
        queues.iter().zip(0..).for_each(|(queue, index)| {
            write(super::REG_QUEUE_SEL, index);
            write(super::REG_QUEUE_NUM, u32::from(queue.size));
            write(super::REG_QUEUE_DESC_LOW, queue.desc_table as u32);
            write(super::REG_QUEUE_AVAIL_LOW, queue.avail_ring as u32);
            write(super::REG_QUEUE_USED_LOW, queue.used_ring as u32);
            write(super::REG_QUEUE_READY, 1);
        });
        write(
            super::REG_STATUS,
            negotiated | u32::from(super::STATUS_DRIVER_OK),
        );
        let live = super::STATUS_FEATURES_OK | super::STATUS_DRIVER_OK;
        assert_eq!(mmio.status & (live | super::STATUS_FAILED), live);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn feature_words_split() {
        let feats = super::VIRTIO_F_VERSION_1 | 0x21;
        assert_eq!((feats & 0xffff_ffff) as u32, 0x21);
        assert_eq!((feats >> 32) as u32, 1);
    }

    #[test]
    fn read_le_partial() {
        assert_eq!(super::read_le(&[0x78, 0x56]), 0x0000_5678);
        assert_eq!(super::read_le(&[1, 2, 3, 4]), 0x0403_0201);
    }

    const QUEUE_SIZE: u16 = 16;
    const DATA_ADDR: u64 = 0x10_0000;

    fn guest_mem() -> vm_memory::GuestMemoryMmap<()> {
        vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(
            vm_memory::GuestAddress(0),
            2 * 1024 * 1024,
        )])
        .unwrap()
    }

    /// Activated one-queue device that accepted `driver_features`.
    fn device(
        mem: &vm_memory::GuestMemoryMmap<()>,
        driver_features: u64,
    ) -> (super::VirtioMmio, super::testing::DriverQueue) {
        let queue = super::testing::DriverQueue::at(0x1000, QUEUE_SIZE);
        let mut mmio =
            super::VirtioMmio::new(0xd000_0000, 2, super::VIRTIO_F_VERSION_1, 1, QUEUE_SIZE)
                .unwrap();
        super::testing::activate(&mut mmio, mem, driver_features, &[queue]);
        (mmio, queue)
    }

    /// Take the next chain and return it to the driver right away.
    fn pop_and_use(mmio: &mut super::VirtioMmio, mem: &vm_memory::GuestMemoryMmap<()>) -> u16 {
        use virtio_queue::QueueT as _;
        let head = mmio.pop(0, mem).expect("available chain").head_index();
        mmio.queue_mut(0).unwrap().add_used(mem, head, 0).unwrap();
        head
    }

    #[test]
    fn ring_features_are_offered_for_every_device() {
        let mmio = super::VirtioMmio::new(0xd000_0000, 2, 0, 1, QUEUE_SIZE).unwrap();
        assert_eq!(
            mmio.read_reg(super::REG_DEVICE_FEATURES),
            (super::VIRTIO_RING_F_INDIRECT_DESC | super::VIRTIO_RING_F_EVENT_IDX) as u32
        );
    }

    #[test]
    fn pop_follows_an_indirect_table() {
        let mem = guest_mem();
        let (mut mmio, queue) = device(&mem, super::VIRTIO_RING_F_INDIRECT_DESC);
        let buffers = [(DATA_ADDR, 16, false), (DATA_ADDR + 0x1000, 32, true)];
        queue.offer_indirect(&mem, 3, DATA_ADDR + 0x8000, &buffers);

        let chain = mmio.pop(0, &mem).expect("available chain");
        assert_eq!(chain.head_index(), 3);
        let seen: Vec<_> = chain
            .map(|desc| (desc.addr().0, desc.len(), desc.is_write_only()))
            .collect();
        assert_eq!(seen, buffers);
    }

    #[test]
    fn empty_queue_asks_for_a_notification_at_the_next_buffer() {
        let mem = guest_mem();
        let (mut mmio, queue) = device(&mem, super::VIRTIO_RING_F_EVENT_IDX);
        assert_eq!(queue.avail_event(&mem), 0);

        (0..3).for_each(|head| queue.offer(&mem, head, &[(DATA_ADDR, 8, false)]));
        // Buffers are still available, so the request is not moved yet.
        assert_eq!(pop_and_use(&mut mmio, &mem), 0);
        assert_eq!(pop_and_use(&mut mmio, &mem), 1);
        assert_eq!(queue.avail_event(&mem), 0);
        assert_eq!(pop_and_use(&mut mmio, &mem), 2);
        assert!(mmio.pop(0, &mem).is_none());
        assert_eq!(queue.avail_event(&mem), 3);
    }

    #[test]
    fn interrupts_follow_used_event() {
        let mem = guest_mem();
        let (mut mmio, queue) = device(&mem, super::VIRTIO_RING_F_EVENT_IDX);
        (0..4).for_each(|head| queue.offer(&mem, head, &[(DATA_ADDR, 8, false)]));

        // The driver wants to hear about the third used buffer, not the first two.
        queue.set_used_event(&mem, 2);
        pop_and_use(&mut mmio, &mem);
        pop_and_use(&mut mmio, &mem);
        mmio.signal_used(&mem, [0]).unwrap();
        assert_eq!(mmio.read_reg(super::REG_INTERRUPT_STATUS), 0);
        assert!(!super::testing::take_interrupt(&mut mmio));

        pop_and_use(&mut mmio, &mem);
        pop_and_use(&mut mmio, &mem);
        mmio.signal_used(&mem, [0]).unwrap();
        assert_eq!(
            mmio.read_reg(super::REG_INTERRUPT_STATUS),
            super::VIRTIO_MMIO_INT_VRING
        );
        assert!(super::testing::take_interrupt(&mut mmio));
    }

    #[test]
    fn every_used_buffer_interrupts_without_event_idx() {
        let mem = guest_mem();
        let (mut mmio, queue) = device(&mem, 0);
        queue.offer(&mem, 0, &[(DATA_ADDR, 8, false)]);
        queue.set_used_event(&mem, 100);
        pop_and_use(&mut mmio, &mem);
        mmio.signal_used(&mem, [0]).unwrap();
        assert!(super::testing::take_interrupt(&mut mmio));
        // No queue with used buffers means nothing to report.
        mmio.signal_used(&mem, []).unwrap();
        assert!(!super::testing::take_interrupt(&mut mmio));
    }

    #[test]
    fn reset_forgets_event_idx() {
        use virtio_queue::QueueT as _;
        let mem = guest_mem();
        let (mut mmio, _) = device(&mem, super::VIRTIO_RING_F_EVENT_IDX);
        assert!(mmio.queue(0).unwrap().event_idx_enabled());
        mmio.write_reg(super::REG_STATUS, 0, &mem).unwrap();
        assert!(!mmio.queue(0).unwrap().event_idx_enabled());
    }
}
