//! Virtio-mmio block device.

use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use virtio_queue::QueueT as _;

/// MMIO base used for the first (and only) virtio-blk device.
///
/// Kept at `crate::memory::GUEST_RAM_END` so guest RAM never overlaps this window.
pub const VIRTIO_MMIO_BASE: u64 = crate::memory::GUEST_RAM_END;
/// GSI / IRQ line advertised to the guest for this device.
pub const VIRTIO_BLK_IRQ: u32 = 5;

const VIRTIO_ID_BLOCK: u32 = 2;

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const CONFIG_SIZE_MAX: u32 = 65536;
/// Max data descriptors per request (header + status are extra).
const CONFIG_SEG_MAX: u32 = 32;
const CONFIG_BLK_SIZE: u32 = 512;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const SECTOR_SIZE: u64 = 512;
const QUEUE_MAX_SIZE: u16 = 256;
const QUEUE_REQUEST: u32 = 0;

/// Alignment of bounce buffers, as O_DIRECT requires.
const IO_ALIGN: usize = 4096;

/// Requests in flight at once, which is also the io_uring queue depth.
const MAX_INFLIGHT: usize = 128;
/// New requests wait while the bounce buffers in flight hold at least this many bytes.
const INFLIGHT_BYTES_SOFT_MAX: usize = 8 * 1024 * 1024;
/// Idle bounce buffers kept for reuse hold at most this many bytes.
const POOL_RETAIN_MAX: usize = 4 * 1024 * 1024;
/// Largest transfer the kernel accepts in one read or write.
const RW_CHUNK_MAX: usize = 0x7fff_f000;

/// `VIRTIO_BLK_T_GET_ID` answer, NUL-padded to `DEVICE_ID_LEN` bytes.
const DEVICE_ID: &[u8] = b"kitsune-blk";
const DEVICE_ID_LEN: usize = 20;

/// Bytes of `struct virtio_blk_config` we expose (through `blk_size`).
const CONFIG_LEN: usize = 24;

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
struct VirtioBlkReqHdr {
    type_: u32,
    ioprio: u32,
    sector: u64,
}

// SAFETY: plain C layout, no padding concerns for ByteValued.
unsafe impl vm_memory::ByteValued for VirtioBlkReqHdr {}

/// Transport and static geometry. MMIO handlers and the worker share this lock.
struct BlockTransport {
    mmio: super::virtio_mmio::VirtioMmio,
    capacity_sectors: u64,
    readonly: bool,
}

/// Host disk handles used only on the block worker thread.
struct BlockDisk {
    /// Preferred path when `use_direct` and the transfer meets [`direct_align`].
    direct_file: Option<std::fs::File>,
    /// Used for unaligned I/O and as fallback.
    buffered_file: std::fs::File,
    /// When false, always use [`buffered_file`].
    use_direct: bool,
    /// Host O_DIRECT alignment from `st_blksize` (at least [`SECTOR_SIZE`]).
    direct_align: u64,
    pool: BufPool,
    /// `None` when the kernel offers no usable io_uring. Requests then run one at a time with
    /// blocking syscalls.
    ring: Option<io_uring::IoUring>,
}

/// Page-aligned host buffer that carries request data between the guest and the disk.
struct AlignedBuf {
    ptr: *mut u8,
    cap: usize,
}

// SAFETY: a buffer is owned by one request or by the pool, both confined to the worker thread.
unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    fn new(cap: usize) -> Result<Self, String> {
        let cap = cap.max(IO_ALIGN).next_multiple_of(IO_ALIGN);
        let layout =
            std::alloc::Layout::from_size_align(cap, IO_ALIGN).map_err(|e| e.to_string())?;
        // SAFETY: layout has non-zero size and valid alignment.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err("aligned buffer allocation failed".into());
        }
        Ok(Self { ptr, cap })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for `cap` initialized bytes and borrowed uniquely through `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.cap) }
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid for `cap` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.cap) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.cap == 0 || self.ptr.is_null() {
            return;
        }
        // SAFETY: matches allocation in `new` / `ensure`.
        unsafe {
            let layout = std::alloc::Layout::from_size_align_unchecked(self.cap, IO_ALIGN);
            std::alloc::dealloc(self.ptr, layout);
        }
    }
}

/// Idle bounce buffers, kept so steady I/O does not allocate per request.
#[derive(Default)]
struct BufPool {
    free: Vec<AlignedBuf>,
    bytes: usize,
}

impl BufPool {
    /// Buffer of at least `len` bytes.
    fn take(&mut self, len: usize) -> Result<AlignedBuf, String> {
        self.free
            .pop()
            .inspect(|buf| self.bytes -= buf.cap)
            .filter(|buf| buf.cap >= len)
            .map_or_else(|| AlignedBuf::new(len), Ok)
    }

    fn put(&mut self, buf: AlignedBuf) {
        if self.bytes + buf.cap <= POOL_RETAIN_MAX {
            self.bytes += buf.cap;
            self.free.push(buf);
        }
    }
}

/// Result of a finished worker.
struct WorkerOutcome {
    result: crate::error::Result<()>,
    disk: BlockDisk,
}

/// Virtio-mmio block device backed by a host file.
pub struct VirtioBlock {
    dev: super::virtio_dev::VirtioDev<BlockTransport, WorkerOutcome>,
    /// Taken by the worker at start. Restored when the worker stops.
    disk: std::sync::Mutex<Option<BlockDisk>>,
}

impl super::virtio_dev::VirtioState for BlockTransport {
    fn mmio(&self) -> &super::virtio_mmio::VirtioMmio {
        &self.mmio
    }

    fn mmio_mut(&mut self) -> &mut super::virtio_mmio::VirtioMmio {
        &mut self.mmio
    }

    fn copy_config(&self, dest: &mut [u8]) -> usize {
        let cfg = config_space(self.capacity_sectors);
        let n = cfg.len().min(dest.len());
        dest[..n].copy_from_slice(&cfg[..n]);
        cfg.len()
    }
}

impl VirtioBlock {
    /// MMIO base address of the device.
    pub const MMIO_BASE: u64 = VIRTIO_MMIO_BASE;
    /// Interrupt line of the device.
    pub const IRQ: u32 = VIRTIO_BLK_IRQ;

    /// Open `path` as a raw disk image and register IRQ / ioeventfd with KVM.
    pub fn new(path: &std::path::Path, vm: &kvm_ioctls::VmFd) -> crate::error::Result<Self> {
        let opened = open_disk_image(path)?;
        let len = opened
            .buffered_file
            .metadata()
            .map_err(crate::error::Error::ImageIo)?
            .len();
        if len < SECTOR_SIZE || !len.is_multiple_of(SECTOR_SIZE) {
            return Err(crate::error::Error::Block(
                "disk image size must be a non-zero multiple of 512 bytes".into(),
            ));
        }
        let capacity_sectors = len / SECTOR_SIZE;

        let mmio = super::virtio_mmio::VirtioMmio::new(
            VIRTIO_MMIO_BASE,
            VIRTIO_ID_BLOCK,
            advertised_features(opened.readonly),
            1,
            QUEUE_MAX_SIZE,
        )?;
        mmio.register_irq(vm, VIRTIO_BLK_IRQ)
            .map_err(crate::error::Error::KvmIoctl)?;
        mmio.register_ioeventfds(vm)
            .map_err(crate::error::Error::KvmIoctl)?;

        let use_direct = opened.direct_file.is_some();
        let dev = super::virtio_dev::VirtioDev::new(
            VIRTIO_MMIO_BASE,
            BlockTransport {
                mmio,
                capacity_sectors,
                readonly: opened.readonly,
            },
        )?;

        Ok(Self {
            dev,
            disk: std::sync::Mutex::new(Some(BlockDisk {
                direct_file: opened.direct_file,
                buffered_file: opened.buffered_file,
                use_direct,
                direct_align: opened.direct_align,
                pool: BufPool::default(),
                ring: open_ring(),
            })),
        })
    }

    /// Start the queue worker (polls the QueueNotify ioeventfd and io_uring completions).
    pub fn start_worker(&self, mem: vm_memory::GuestMemoryMmap<()>) -> crate::error::Result<()> {
        let Some(reservation) = self.dev.reserve() else {
            return Ok(());
        };

        let disk = self
            .disk
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| crate::error::Error::Block("block disk already in use".into()))?;

        // Keep disk reclaimable if spawn fails (closure drop would otherwise destroy it).
        let disk_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(disk)));
        let disk_for_worker = std::sync::Arc::clone(&disk_slot);
        let transport = self.dev.state();
        let kick = match self.dev.clone_kick() {
            Ok(kick) => kick,
            Err(e) => {
                *self.disk.lock().unwrap_or_else(|e| e.into_inner()) =
                    disk_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                return Err(crate::error::Error::Block(e.to_string()));
            }
        };
        let stop = self.dev.stop_flag();
        self.dev.clear_stop();

        let handle = std::thread::Builder::new()
            .name("virtio-blk".into())
            .spawn(move || {
                let disk = disk_for_worker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("block disk present for worker");
                worker_loop(transport, disk, kick, mem, stop)
            });
        let handle = match handle {
            Ok(handle) => handle,
            Err(e) => {
                *self.disk.lock().unwrap_or_else(|e| e.into_inner()) =
                    disk_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                return Err(crate::error::Error::Block(e.to_string()));
            }
        };
        reservation.commit(handle);
        Ok(())
    }

    /// Stop the worker, restore the disk handle, and propagate worker errors.
    pub fn stop_worker(&self) -> crate::error::Result<()> {
        self.dev.request_stop();
        let Some(handle) = self.dev.take_worker() else {
            return Ok(());
        };
        match handle.join() {
            Ok(outcome) => {
                *self.disk.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome.disk);
                outcome.result
            }
            Err(_) => Err(crate::error::Error::Block(
                "virtio-blk worker panicked".into(),
            )),
        }
    }

    pub fn handles(&self, addr: u64) -> bool {
        self.dev.handles(addr)
    }

    pub fn read(&self, addr: u64, data: &mut [u8]) {
        self.dev.read(addr, data);
    }

    pub fn write(
        &self,
        addr: u64,
        data: &[u8],
        mem: &vm_memory::GuestMemoryMmap<()>,
    ) -> crate::error::Result<()> {
        self.dev.write(addr, data, mem)
    }
}

impl super::mmio_device::MmioDevice for VirtioBlock {
    fn kind(&self) -> super::mmio_device::MmioKind {
        super::mmio_device::MmioKind::Block
    }

    fn range(&self) -> std::ops::Range<u64> {
        self.dev.range()
    }

    fn acpi(&self) -> crate::acpi::VirtioMmioAcpi {
        crate::acpi::VirtioMmioAcpi {
            base: Self::MMIO_BASE as u32,
            size: super::virtio_mmio::MMIO_SIZE as u32,
            irq: Self::IRQ,
            uid: 0,
        }
    }

    fn read(&self, addr: u64, data: &mut [u8]) {
        VirtioBlock::read(self, addr, data);
    }

    fn write(
        &self,
        addr: u64,
        data: &[u8],
        mem: &vm_memory::GuestMemoryMmap<()>,
    ) -> crate::error::Result<()> {
        VirtioBlock::write(self, addr, data, mem)
    }

    fn start(&self, mem: vm_memory::GuestMemoryMmap<()>) -> crate::error::Result<()> {
        self.start_worker(mem)
    }

    fn stop(&self) -> crate::error::Result<()> {
        self.stop_worker()
    }

    fn reset(&self, vm: &kvm_ioctls::VmFd) -> crate::error::Result<()> {
        self.dev.reset(vm, Self::IRQ)
    }
}

struct OpenedDisk {
    buffered_file: std::fs::File,
    direct_file: Option<std::fs::File>,
    readonly: bool,
    direct_align: u64,
}

fn open_disk_image(path: &std::path::Path) -> crate::error::Result<OpenedDisk> {
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| crate::error::Error::Block("disk path contains interior NUL".into()))?;

    let (buffered_file, readonly) = open_buffered(&path_c)?;
    let direct_align = logical_block_size(buffered_file.as_raw_fd());
    let direct_file = open_direct(&path_c, readonly);

    Ok(OpenedDisk {
        buffered_file,
        direct_file,
        readonly,
        direct_align,
    })
}

fn open_buffered(path_c: &std::ffi::CString) -> crate::error::Result<(std::fs::File, bool)> {
    // SAFETY: valid C string; open returns a new fd or -1.
    let fd = unsafe { libc::open(path_c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC, 0) };
    if fd >= 0 {
        // SAFETY: fd is owned.
        return Ok((unsafe { std::fs::File::from_raw_fd(fd) }, false));
    }
    let err = std::io::Error::last_os_error();
    let access_denied = matches!(err.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM))
        || err.kind() == std::io::ErrorKind::PermissionDenied;

    if !access_denied {
        return Err(crate::error::Error::ImageIo(err));
    }

    // SAFETY: RO open after permission failure on RDWR.
    let fd = unsafe { libc::open(path_c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0) };
    if fd < 0 {
        return Err(crate::error::Error::ImageIo(std::io::Error::last_os_error()));
    }
    // SAFETY: fd is owned.
    Ok((unsafe { std::fs::File::from_raw_fd(fd) }, true))
}

fn open_direct(path_c: &std::ffi::CString, readonly: bool) -> Option<std::fs::File> {
    let flags = if readonly {
        libc::O_RDONLY | libc::O_DIRECT | libc::O_CLOEXEC
    } else {
        libc::O_RDWR | libc::O_DIRECT | libc::O_CLOEXEC
    };
    // SAFETY: valid C string.
    let fd = unsafe { libc::open(path_c.as_ptr(), flags, 0) };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is owned.
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn logical_block_size(fd: libc::c_int) -> u64 {
    // SAFETY: fstat on a valid open fd.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return SECTOR_SIZE.max(IO_ALIGN as u64);
    }
    let bs = st.st_blksize as u64;
    if bs == 0 {
        SECTOR_SIZE.max(IO_ALIGN as u64)
    } else {
        bs.max(SECTOR_SIZE)
    }
}

/// io_uring with every opcode the worker submits, or `None` when the kernel lacks one of them.
fn open_ring() -> Option<io_uring::IoUring> {
    let ring = io_uring::IoUring::new(MAX_INFLIGHT as u32).ok()?;
    let mut probe = io_uring::Probe::new();
    ring.submitter().register_probe(&mut probe).ok()?;
    [
        io_uring::opcode::Read::CODE,
        io_uring::opcode::Write::CODE,
        io_uring::opcode::Fsync::CODE,
    ]
    .into_iter()
    .all(|code| probe.is_supported(code))
    .then_some(ring)
}

/// Bounce-buffered disk transfer and how far it has progressed.
struct Transfer {
    buf: AlignedBuf,
    offset: u64,
    len: usize,
    done: usize,
    /// Whether the next syscall goes to the O_DIRECT descriptor.
    direct: bool,
}

/// Host I/O a request waits for.
enum Op {
    Read(Transfer),
    Write(Transfer),
    Flush,
}

impl Op {
    /// Submission entry for the part of this operation that is still outstanding.
    fn sqe(&mut self, disk: &BlockDisk) -> io_uring::squeue::Entry {
        match self {
            Self::Read(t) => {
                let fd = io_uring::types::Fd(disk.io_fd(t.direct));
                let chunk = &mut t.buf.as_mut_slice()[t.done..t.len];
                let len = chunk.len().min(RW_CHUNK_MAX) as u32;
                io_uring::opcode::Read::new(fd, chunk.as_mut_ptr(), len)
                    .offset(t.offset + t.done as u64)
                    .build()
            }
            Self::Write(t) => {
                let fd = io_uring::types::Fd(disk.io_fd(t.direct));
                let chunk = &t.buf.as_slice()[t.done..t.len];
                let len = chunk.len().min(RW_CHUNK_MAX) as u32;
                io_uring::opcode::Write::new(fd, chunk.as_ptr(), len)
                    .offset(t.offset + t.done as u64)
                    .build()
            }
            Self::Flush => {
                io_uring::opcode::Fsync::new(io_uring::types::Fd(disk.buffered_file.as_raw_fd()))
                    .flags(io_uring::types::FsyncFlags::DATASYNC)
                    .build()
            }
        }
    }
}

/// What a decoded request needs.
enum Decoded {
    /// Host I/O.
    Io(Op),
    /// An immediate answer: the status, and the data bytes already written to the guest.
    Reply(u8, usize),
}

/// What a completion event leaves to do for its request.
enum Next {
    /// Report this status to the guest.
    Done(u8),
    /// Submit the rest of the transfer.
    Resubmit,
    /// Run the rest with blocking syscalls.
    Block,
}

/// Chain taken off the request queue, with the transport state it was popped under.
struct Popped<'m> {
    chain: virtio_queue::DescriptorChain<&'m vm_memory::GuestMemoryMmap<()>>,
    epoch: u64,
    capacity_sectors: u64,
    readonly: bool,
    driver_features: u64,
}

/// Guest request from the moment its host I/O starts until its result is reported.
struct Request<'m> {
    head: u16,
    /// Transport reset count when the chain was popped.
    epoch: u64,
    op: Op,
    /// Guest buffer that receives read data.
    data: virtio_queue::Writer<'m>,
    status_byte: virtio_queue::Writer<'m>,
}

/// Used-ring entry waiting to be published.
#[derive(Debug, Clone, Copy)]
struct Used {
    head: u16,
    epoch: u64,
    len: u32,
}

/// Block worker state: the requests in flight and the results not yet visible to the guest.
struct Worker<'a> {
    transport: &'a std::sync::Mutex<BlockTransport>,
    mem: &'a vm_memory::GuestMemoryMmap<()>,
    disk: &'a mut BlockDisk,
    /// In-flight requests, indexed by io_uring `user_data`.
    slots: Vec<Option<Request<'a>>>,
    inflight_bytes: usize,
    /// Slots whose submission entry the kernel has not taken yet, oldest first.
    queued: Vec<usize>,
    /// Results the guest cannot see yet.
    used: Vec<Used>,
    /// Transport reset count last seen. A request popped under an earlier count is dropped
    /// without touching the guest.
    epoch: u64,
    /// Set once submitting fails. Requests then run with blocking syscalls.
    ring_failed: bool,
}

impl<'a> Worker<'a> {
    fn new(
        transport: &'a std::sync::Mutex<BlockTransport>,
        mem: &'a vm_memory::GuestMemoryMmap<()>,
        disk: &'a mut BlockDisk,
    ) -> Self {
        Self {
            transport,
            mem,
            disk,
            slots: std::iter::repeat_with(|| None).take(MAX_INFLIGHT).collect(),
            inflight_bytes: 0,
            queued: Vec::new(),
            used: Vec::new(),
            epoch: 0,
            ring_failed: false,
        }
    }

    /// Serve the queue until `stop` is set.
    fn run(
        &mut self,
        kick: &vmm_sys_util::eventfd::EventFd,
        stop: &std::sync::atomic::AtomicBool,
    ) -> crate::error::Result<()> {
        let mut result = Ok(());
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let mut fds = [
                libc::pollfd {
                    fd: kick.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                // The ring becomes readable when completions are ready. poll ignores the
                // negative descriptor used when there is no ring.
                libc::pollfd {
                    fd: self.disk.ring.as_ref().map_or(-1, |ring| ring.as_raw_fd()),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: poll on descriptors owned for the worker lifetime.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 50) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                result = Err(crate::error::Error::Block(format!("poll: {err}")));
                break;
            }
            if rc == 0 {
                continue;
            }
            if fds[0].revents != 0 {
                let _ = kick.read();
            }
            if let Err(e) = self.pump() {
                eprintln!("kitsune: virtio-blk: {e}");
            }
        }
        self.drain();
        result
    }

    /// Reap completions, start waiting guest requests, and publish results until nothing moves.
    fn pump(&mut self) -> crate::error::Result<()> {
        let mut result = Ok(());
        loop {
            let progress = self.reap() + self.admit();
            self.submit();
            if let Err(e) = self.publish()
                && result.is_ok()
            {
                result = Err(e);
            }
            if progress == 0 {
                break;
            }
        }
        result
    }

    /// Handle every completion the ring has ready and return how many there were.
    fn reap(&mut self) -> usize {
        let Some(ring) = self.disk.ring.as_mut() else {
            return 0;
        };
        let completions: Vec<(usize, i32)> = ring
            .completion()
            .map(|cqe| (cqe.user_data() as usize, cqe.result()))
            .collect();
        if completions.is_empty() {
            return 0;
        }
        self.epoch = self
            .transport
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mmio
            .reset_count();
        completions
            .iter()
            .for_each(|&(slot, res)| self.complete(slot, res));
        // A ring that can no longer submit is only kept until the kernel has returned every
        // request it was given.
        if self.ring_failed && self.slots.iter().all(Option::is_none) {
            self.disk.ring = None;
        }
        completions.len()
    }

    /// Advance the request in `slot` by one completion event.
    fn complete(&mut self, slot: usize, res: i32) {
        let Some(req) = self.slots.get_mut(slot).and_then(Option::as_mut) else {
            return;
        };
        let after_error = || match -res {
            libc::EINTR | libc::EAGAIN => Next::Block,
            _ => Next::Done(VIRTIO_BLK_S_IOERR),
        };
        let next = match &mut req.op {
            Op::Read(t) | Op::Write(t) => match res {
                1.. => {
                    t.done += res as usize;
                    if t.done >= t.len {
                        Next::Done(VIRTIO_BLK_S_OK)
                    } else {
                        t.direct = t.direct
                            && is_direct_aligned(
                                t.offset + t.done as u64,
                                t.len - t.done,
                                self.disk.direct_align,
                            );
                        Next::Resubmit
                    }
                }
                // The file ends inside the advertised capacity.
                0 => Next::Done(VIRTIO_BLK_S_IOERR),
                _ if t.direct && res == -libc::EINVAL => {
                    self.disk
                        .disable_direct("EINVAL on the O_DIRECT descriptor");
                    t.direct = false;
                    Next::Resubmit
                }
                _ => after_error(),
            },
            Op::Flush if res >= 0 => Next::Done(VIRTIO_BLK_S_OK),
            Op::Flush => after_error(),
        };
        match next {
            Next::Done(status) => self.finish(slot, status),
            Next::Resubmit => self.dispatch(slot, false),
            Next::Block => self.dispatch(slot, true),
        }
    }

    /// Start guest requests while a slot and bounce-buffer budget are free. Returns how many
    /// chains were taken off the queue.
    fn admit(&mut self) -> usize {
        std::iter::from_fn(|| {
            let slot = self
                .slots
                .iter()
                .position(Option::is_none)
                .filter(|_| self.inflight_bytes < INFLIGHT_BYTES_SOFT_MAX)?;
            let popped = self.pop()?;
            self.start(slot, popped);
            Some(())
        })
        .count()
    }

    fn pop(&mut self) -> Option<Popped<'a>> {
        let mut t = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        self.epoch = t.mmio.reset_count();
        let chain = t.mmio.pop(QUEUE_REQUEST, self.mem)?;
        Some(Popped {
            chain,
            epoch: self.epoch,
            capacity_sectors: t.capacity_sectors,
            readonly: t.readonly,
            driver_features: t.mmio.driver_features(),
        })
    }

    /// Decode a popped chain. A request that needs host I/O goes to `slot`. Any other is
    /// answered right away.
    fn start(&mut self, slot: usize, popped: Popped<'a>) {
        let Popped {
            chain,
            epoch,
            capacity_sectors,
            readonly,
            driver_features,
        } = popped;
        let head = chain.head_index();
        // The status is the last writable byte. A chain without one cannot report anything.
        let parsed = virtio_queue::Reader::new(self.mem, chain.clone())
            .ok()
            .zip(virtio_queue::Writer::new(self.mem, chain).ok())
            .and_then(|(mut reader, mut data)| {
                let hdr = reader.read_obj::<VirtioBlkReqHdr>().ok()?;
                let data_len = data.available_bytes().checked_sub(1)?;
                let status_byte = data.split_at(data_len).ok()?;
                Some((hdr, reader, data, data_len, status_byte))
            });
        let Some((hdr, mut reader, mut data, data_len, status_byte)) = parsed else {
            self.used.push(Used {
                head,
                epoch,
                len: 0,
            });
            return;
        };

        let readonly = readonly || driver_features & VIRTIO_BLK_F_RO != 0;
        let capacity = capacity_sectors * SECTOR_SIZE;
        // Byte offset of a transfer of `len` bytes, if it lies inside the disk.
        let offset_of = |len: usize| {
            hdr.sector.checked_mul(SECTOR_SIZE).filter(|offset| {
                offset
                    .checked_add(len as u64)
                    .is_some_and(|end| end <= capacity)
            })
        };
        let failed = Decoded::Reply(VIRTIO_BLK_S_IOERR, 0);
        let decoded = match hdr.type_ {
            VIRTIO_BLK_T_IN => match offset_of(data_len) {
                None => failed,
                Some(_) if data_len == 0 => Decoded::Reply(VIRTIO_BLK_S_OK, 0),
                Some(offset) => self
                    .disk
                    .transfer(offset, data_len)
                    .map_or(failed, |t| Decoded::Io(Op::Read(t))),
            },
            VIRTIO_BLK_T_OUT => {
                let len = reader.available_bytes();
                match offset_of(len).filter(|_| !readonly) {
                    None => failed,
                    Some(_) if len == 0 => Decoded::Reply(VIRTIO_BLK_S_OK, 0),
                    Some(offset) => self
                        .disk
                        .transfer(offset, len)
                        .ok()
                        .and_then(|mut t| {
                            reader.read_exact(&mut t.buf.as_mut_slice()[..len]).ok()?;
                            Some(t)
                        })
                        .map_or(failed, |t| Decoded::Io(Op::Write(t))),
                }
            }
            VIRTIO_BLK_T_FLUSH if driver_features & VIRTIO_BLK_F_FLUSH == 0 => {
                Decoded::Reply(VIRTIO_BLK_S_UNSUPP, 0)
            }
            VIRTIO_BLK_T_FLUSH if readonly => Decoded::Reply(VIRTIO_BLK_S_OK, 0),
            VIRTIO_BLK_T_FLUSH => Decoded::Io(Op::Flush),
            VIRTIO_BLK_T_GET_ID if data_len < DEVICE_ID_LEN => failed,
            VIRTIO_BLK_T_GET_ID => {
                let mut id = [0u8; DEVICE_ID_LEN];
                id[..DEVICE_ID.len()].copy_from_slice(DEVICE_ID);
                data.write_all(&id)
                    .map_or(failed, |()| Decoded::Reply(VIRTIO_BLK_S_OK, id.len()))
            }
            _ => Decoded::Reply(VIRTIO_BLK_S_UNSUPP, 0),
        };

        match decoded {
            Decoded::Reply(status, written) => {
                self.report(head, epoch, status_byte, status, written);
            }
            Decoded::Io(op) => {
                if let Op::Read(t) | Op::Write(t) = &op {
                    self.inflight_bytes += t.len;
                }
                self.slots[slot] = Some(Request {
                    head,
                    epoch,
                    op,
                    data,
                    status_byte,
                });
                self.dispatch(slot, false);
            }
        }
    }

    /// Queue the request in `slot` on io_uring. With `block` set, or when the ring cannot take
    /// it, run it to completion with blocking syscalls instead.
    fn dispatch(&mut self, slot: usize, block: bool) {
        let Some(req) = self.slots[slot].as_mut() else {
            return;
        };
        if !block && !self.ring_failed {
            let entry = req.op.sqe(self.disk).user_data(slot as u64);
            // SAFETY: the entry points into the request's bounce buffer, which stays allocated
            // and untouched until the completion for this slot has been reaped.
            let pushed =
                |ring: &mut io_uring::IoUring| unsafe { ring.submission().push(&entry).is_ok() };
            if self.disk.ring.as_mut().is_some_and(pushed) {
                self.queued.push(slot);
                return;
            }
        }
        let status = match self.disk.run_blocking(&mut req.op) {
            Ok(()) => VIRTIO_BLK_S_OK,
            Err(_) => VIRTIO_BLK_S_IOERR,
        };
        self.finish(slot, status);
    }

    /// Hand queued entries to the kernel. When that fails, the requests still queued run with
    /// blocking syscalls and io_uring is not submitted to again.
    fn submit(&mut self) {
        while !self.queued.is_empty() {
            let res = match self.disk.ring.as_ref() {
                Some(ring) => ring.submit(),
                None => Err(std::io::Error::other("io_uring is gone")),
            };
            match res {
                Ok(taken @ 1..) => {
                    self.queued.drain(..taken.min(self.queued.len()));
                }
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {}
                res => {
                    eprintln!("kitsune: virtio-blk: disabling io_uring (submit: {res:?})");
                    self.ring_failed = true;
                    std::mem::take(&mut self.queued)
                        .into_iter()
                        .for_each(|slot| self.dispatch(slot, true));
                }
            }
        }
    }

    /// Deliver the result of the request in `slot` to the guest.
    fn finish(&mut self, slot: usize, status: u8) {
        let Some(req) = self.slots[slot].take() else {
            return;
        };
        let Request {
            head,
            epoch,
            op,
            mut data,
            status_byte,
        } = req;
        let live = epoch == self.epoch;
        let (status, written) = match op {
            Op::Read(t) => {
                self.inflight_bytes -= t.len;
                let outcome = if !live || status != VIRTIO_BLK_S_OK {
                    (status, 0)
                } else if data.write_all(&t.buf.as_slice()[..t.len]).is_ok() {
                    (VIRTIO_BLK_S_OK, t.len)
                } else {
                    (VIRTIO_BLK_S_IOERR, 0)
                };
                self.disk.pool.put(t.buf);
                outcome
            }
            Op::Write(t) => {
                self.inflight_bytes -= t.len;
                self.disk.pool.put(t.buf);
                (status, 0)
            }
            Op::Flush => (status, 0),
        };
        if live {
            self.report(head, epoch, status_byte, status, written);
        }
    }

    /// Write the status byte and queue the used-ring entry for publishing.
    fn report(
        &mut self,
        head: u16,
        epoch: u64,
        mut status_byte: virtio_queue::Writer<'a>,
        status: u8,
        written: usize,
    ) {
        let len = match status_byte.write_all(&[status]) {
            Ok(()) => written + 1,
            Err(_) => 0,
        };
        self.used.push(Used {
            head,
            epoch,
            len: u32::try_from(len).unwrap_or(u32::MAX),
        });
    }

    /// Move finished requests to the used ring and interrupt the guest once for all of them.
    fn publish(&mut self) -> crate::error::Result<()> {
        if self.used.is_empty() {
            return Ok(());
        }
        let mut t = self.transport.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = t.mmio.reset_count();
        let mut result = Ok(());
        let mut published = false;
        for used in self.used.drain(..).filter(|used| used.epoch == epoch) {
            let added = t
                .mmio
                .queue_mut(QUEUE_REQUEST)
                .ok_or_else(|| crate::error::Error::Block("missing request queue".into()))
                .and_then(|queue| {
                    queue
                        .add_used(self.mem, used.head, used.len)
                        .map_err(|e| crate::error::Error::Block(e.to_string()))
                });
            match added {
                Ok(()) => published = true,
                Err(e) if result.is_ok() => result = Err(e),
                Err(_) => {}
            }
        }
        if published {
            t.mmio.signal_used(self.mem, [QUEUE_REQUEST])?;
        }
        result
    }

    /// Wait for the requests the kernel still holds. Their buffers must stay allocated until the
    /// kernel is done with them, so this runs before the worker gives the disk back.
    fn drain(&mut self) {
        while self.slots.iter().any(Option::is_some) {
            let Some(ring) = self.disk.ring.as_mut() else {
                break;
            };
            let mut fds = [libc::pollfd {
                fd: ring.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: poll on the ring descriptor owned by the disk.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, -1) };
            let done: Vec<usize> = ring
                .completion()
                .map(|cqe| cqe.user_data() as usize)
                .collect();
            done.into_iter()
                .filter_map(|slot| self.slots.get_mut(slot).and_then(Option::take))
                .for_each(|req| match req.op {
                    Op::Read(t) | Op::Write(t) => self.disk.pool.put(t.buf),
                    Op::Flush => {}
                });
        }
        self.inflight_bytes = 0;
        if self.ring_failed {
            self.disk.ring = None;
        }
    }
}

fn worker_loop(
    transport: std::sync::Arc<std::sync::Mutex<BlockTransport>>,
    mut disk: BlockDisk,
    kick: vmm_sys_util::eventfd::EventFd,
    mem: vm_memory::GuestMemoryMmap<()>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> WorkerOutcome {
    let result = Worker::new(&transport, &mem, &mut disk).run(&kick, &stop);
    WorkerOutcome { result, disk }
}

impl BlockDisk {
    fn prefer_direct(&self, offset: u64, len: usize) -> bool {
        self.use_direct
            && self.direct_file.is_some()
            && is_direct_aligned(offset, len, self.direct_align)
    }

    fn io_fd(&self, prefer_direct: bool) -> libc::c_int {
        if prefer_direct && let Some(f) = self.direct_file.as_ref() {
            return f.as_raw_fd();
        }
        self.buffered_file.as_raw_fd()
    }

    /// Disable O_DIRECT for the rest of the run (e.g. unexpected EINVAL).
    fn disable_direct(&mut self, why: &str) {
        if self.use_direct {
            eprintln!("kitsune: virtio-blk: disabling O_DIRECT ({why})");
            self.use_direct = false;
        }
    }

    /// Bounce-buffered transfer of `len` bytes at `offset`.
    fn transfer(&mut self, offset: u64, len: usize) -> Result<Transfer, String> {
        let direct = self.prefer_direct(offset, len);
        self.pool.take(len).map(|buf| Transfer {
            buf,
            offset,
            len,
            done: 0,
            direct,
        })
    }

    /// Run what is left of `op` with blocking syscalls.
    fn run_blocking(&mut self, op: &mut Op) -> std::io::Result<()> {
        let (t, write) = match op {
            // One sync covers both descriptors because they share the inode.
            Op::Flush => return self.buffered_file.sync_data(),
            Op::Read(t) => (t, false),
            Op::Write(t) => (t, true),
        };
        loop {
            let fd = self.io_fd(t.direct);
            let offset = t.offset + t.done as u64;
            let chunk = &mut t.buf.as_mut_slice()[t.done..t.len];
            let res = if write {
                pwrite_all(fd, chunk, offset)
            } else {
                pread_all(fd, chunk, offset)
            };
            match res {
                Err(e) if t.direct && e.raw_os_error() == Some(libc::EINVAL) => {
                    self.disable_direct("EINVAL on the O_DIRECT descriptor");
                    t.direct = false;
                }
                res => return res,
            }
        }
    }
}

fn is_direct_aligned(offset: u64, len: usize, align: u64) -> bool {
    align != 0 && offset.is_multiple_of(align) && (len as u64).is_multiple_of(align)
}

fn to_off_t(offset: u64) -> std::io::Result<libc::off_t> {
    libc::off_t::try_from(offset).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file offset does not fit in off_t",
        )
    })
}

fn pread_all(fd: libc::c_int, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let off = to_off_t(offset + done as u64)?;
        // SAFETY: buf[done..] is valid for writing.
        let n = unsafe { libc::pread(fd, buf[done..].as_mut_ptr().cast(), buf.len() - done, off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "pread short read",
            ));
        }
        done += n as usize;
    }
    Ok(())
}

fn pwrite_all(fd: libc::c_int, buf: &[u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let off = to_off_t(offset + done as u64)?;
        // SAFETY: buf[done..] is valid for reading.
        let n = unsafe { libc::pwrite(fd, buf[done..].as_ptr().cast(), buf.len() - done, off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "pwrite short write",
            ));
        }
        done += n as usize;
    }
    Ok(())
}

fn advertised_features(readonly: bool) -> u64 {
    let mut feats = super::virtio_mmio::VIRTIO_F_VERSION_1
        | VIRTIO_BLK_F_SIZE_MAX
        | VIRTIO_BLK_F_SEG_MAX
        | VIRTIO_BLK_F_BLK_SIZE
        | VIRTIO_BLK_F_FLUSH;
    if readonly {
        feats |= VIRTIO_BLK_F_RO;
    }
    feats
}

fn config_space(capacity_sectors: u64) -> [u8; CONFIG_LEN] {
    let mut cfg = [0u8; CONFIG_LEN];
    cfg[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
    cfg[8..12].copy_from_slice(&CONFIG_SIZE_MAX.to_le_bytes());
    cfg[12..16].copy_from_slice(&CONFIG_SEG_MAX.to_le_bytes());
    cfg[20..24].copy_from_slice(&CONFIG_BLK_SIZE.to_le_bytes());
    cfg
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;
    use vm_memory::bytes::Bytes as _;

    #[test]
    fn features_include_flush_and_optional_ro() {
        let rw = super::advertised_features(false);
        assert_ne!(rw & super::VIRTIO_BLK_F_FLUSH, 0);
        assert_ne!(rw & (1u64 << 32), 0);
        assert_eq!(rw & super::VIRTIO_BLK_F_RO, 0);

        let ro = super::advertised_features(true);
        assert_ne!(ro & super::VIRTIO_BLK_F_RO, 0);
    }

    #[test]
    fn config_layout_capacity_and_blk_size() {
        let sectors = 2048u64;
        let cfg = super::config_space(sectors);
        assert_eq!(&cfg[0..8], &sectors.to_le_bytes());
        assert_eq!(&cfg[8..12], &super::CONFIG_SIZE_MAX.to_le_bytes());
        assert_eq!(&cfg[12..16], &super::CONFIG_SEG_MAX.to_le_bytes());
        assert_eq!(&cfg[20..24], &super::CONFIG_BLK_SIZE.to_le_bytes());
    }

    #[test]
    fn direct_alignment_uses_host_block_size() {
        assert!(super::is_direct_aligned(0, 4096, 4096));
        assert!(!super::is_direct_aligned(0, 512, 4096));
        assert!(super::is_direct_aligned(0, 512, 512));
        assert!(!super::is_direct_aligned(1, 512, 512));
    }

    #[test]
    fn pread_pwrite_roundtrip() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("kitsune-blk-test-{}.img", std::process::id()));
        {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(4096).unwrap();
            let fd = f.as_raw_fd();
            let data = [0x5au8; 512];
            super::pwrite_all(fd, &data, 512).unwrap();
            let mut got = [0u8; 512];
            super::pread_all(fd, &mut got, 512).unwrap();
            assert_eq!(got, data);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn to_off_t_accepts_normal_offsets() {
        assert!(super::to_off_t(0).is_ok());
        assert!(super::to_off_t(1 << 30).is_ok());
    }

    /// Guest layout: the virtqueue, then a header, a status byte, an indirect table and a data
    /// area per request.
    const QUEUE_ADDR: u64 = 0x1000;
    const HDR_ADDR: u64 = 0x1_0000;
    const STATUS_ADDR: u64 = 0x2_0000;
    const INDIRECT_ADDR: u64 = 0x3_0000;
    const DATA_ADDR: u64 = 0x10_0000;
    const DATA_STRIDE: u64 = 0x1_0000;
    const MEM_SIZE: usize = 16 * 1024 * 1024;
    const DISK_SIZE: u64 = 8 * 1024 * 1024;
    const BLOCK: usize = 4096;

    /// Guest memory with a ready request queue, and a disk image for it.
    struct Rig {
        mem: vm_memory::GuestMemoryMmap<()>,
        transport: std::sync::Mutex<super::BlockTransport>,
        disk: super::BlockDisk,
        path: std::path::PathBuf,
    }

    impl Rig {
        fn new(name: &str, readonly: bool, driver_features: u64) -> Self {
            let path =
                std::env::temp_dir().join(format!("kitsune-blk-{name}-{}.img", std::process::id()));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(DISK_SIZE)
                .unwrap();
            let opened = super::open_disk_image(&path).unwrap();

            let mem = vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(
                vm_memory::GuestAddress(0),
                MEM_SIZE,
            )])
            .unwrap();
            let mut mmio = crate::devices::virtio_mmio::VirtioMmio::new(
                super::VIRTIO_MMIO_BASE,
                super::VIRTIO_ID_BLOCK,
                super::advertised_features(readonly),
                1,
                super::QUEUE_MAX_SIZE,
            )
            .unwrap();
            crate::devices::virtio_mmio::testing::activate(
                &mut mmio,
                &mem,
                driver_features,
                &[queue()],
            );

            Self {
                mem,
                transport: std::sync::Mutex::new(super::BlockTransport {
                    mmio,
                    capacity_sectors: DISK_SIZE / super::SECTOR_SIZE,
                    readonly,
                }),
                disk: super::BlockDisk {
                    use_direct: opened.direct_file.is_some(),
                    direct_file: opened.direct_file,
                    buffered_file: opened.buffered_file,
                    direct_align: opened.direct_align,
                    pool: super::BufPool::default(),
                    ring: super::open_ring(),
                },
                path,
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn data_addr(index: u16) -> u64 {
        DATA_ADDR + u64::from(index) * DATA_STRIDE
    }

    fn queue() -> crate::devices::virtio_mmio::testing::DriverQueue {
        crate::devices::virtio_mmio::testing::DriverQueue::at(QUEUE_ADDR, super::QUEUE_MAX_SIZE)
    }

    /// Make request `index` available: a header, an optional data buffer `(addr, len)`, and the
    /// status byte. Its chain starts at descriptor `3 * index`. With `indirect` set, the three
    /// buffers are described by a table of their own.
    fn push(
        mem: &vm_memory::GuestMemoryMmap<()>,
        index: u16,
        type_: u32,
        sector: u64,
        data: Option<(u64, u32)>,
        indirect: bool,
    ) {
        let hdr_addr = HDR_ADDR + u64::from(index) * 16;
        let status_addr = STATUS_ADDR + u64::from(index);
        mem.write_obj(
            super::VirtioBlkReqHdr {
                type_,
                ioprio: 0,
                sector,
            },
            vm_memory::GuestAddress(hdr_addr),
        )
        .unwrap();
        mem.write_obj(0xffu8, vm_memory::GuestAddress(status_addr))
            .unwrap();

        let device_writes_data = type_ != super::VIRTIO_BLK_T_OUT;
        let buffers: Vec<_> = [(hdr_addr, 16, false)]
            .into_iter()
            .chain(data.map(|(addr, len)| (addr, len, device_writes_data)))
            .chain([(status_addr, 1, true)])
            .collect();
        let head = index * 3;
        if indirect {
            let table = INDIRECT_ADDR + u64::from(index) * 64;
            queue().offer_indirect(mem, head, table, &buffers);
        } else {
            queue().offer(mem, head, &buffers);
        }
    }

    fn status(mem: &vm_memory::GuestMemoryMmap<()>, index: u16) -> u8 {
        mem.read_obj(vm_memory::GuestAddress(STATUS_ADDR + u64::from(index)))
            .unwrap()
    }

    fn used_idx(mem: &vm_memory::GuestMemoryMmap<()>) -> u16 {
        queue().used_idx(mem)
    }

    /// Used length reported for request `index`, if it has been published.
    fn used_len(mem: &vm_memory::GuestMemoryMmap<()>, index: u16) -> Option<u32> {
        queue().used_len(mem, index * 3)
    }

    fn in_flight(worker: &super::Worker<'_>) -> usize {
        worker.slots.iter().flatten().count()
    }

    /// Pump until no request is in flight.
    fn settle(worker: &mut super::Worker<'_>) {
        loop {
            worker.pump().unwrap();
            if in_flight(worker) == 0 {
                break;
            }
            let ring = worker
                .disk
                .ring
                .as_ref()
                .expect("requests in flight without a ring");
            let mut fds = [libc::pollfd {
                fd: ring.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: poll on the ring descriptor owned by the disk.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, 10_000) };
            assert!(rc > 0, "timed out waiting for io_uring completions");
        }
    }

    /// Write a distinct block per request, then read every block back.
    fn roundtrip(rig: &mut Rig, indirect: bool) {
        const REQUESTS: u16 = 16;
        let pattern = |index: u16| vec![index as u8 + 1; BLOCK];
        let uses_ring = rig.disk.ring.is_some();
        let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);

        (0..REQUESTS).for_each(|i| {
            rig.mem
                .write_slice(&pattern(i), vm_memory::GuestAddress(data_addr(i)))
                .unwrap();
            push(
                &rig.mem,
                i,
                super::VIRTIO_BLK_T_OUT,
                u64::from(i) * 8,
                Some((data_addr(i), BLOCK as u32)),
                indirect,
            );
        });
        assert_eq!(worker.admit(), usize::from(REQUESTS));
        if uses_ring {
            assert_eq!(in_flight(&worker), usize::from(REQUESTS));
        }
        settle(&mut worker);
        assert_eq!(used_idx(&rig.mem), REQUESTS);
        (0..REQUESTS).for_each(|i| {
            assert_eq!(status(&rig.mem, i), super::VIRTIO_BLK_S_OK);
            assert_eq!(used_len(&rig.mem, i), Some(1));
        });

        let on_disk = std::fs::read(&rig.path).unwrap();
        (0..REQUESTS).for_each(|i| {
            let at = usize::from(i) * BLOCK;
            assert_eq!(&on_disk[at..at + BLOCK], &pattern(i)[..]);
        });

        (0..REQUESTS).for_each(|i| {
            let index = REQUESTS + i;
            rig.mem
                .write_slice(&[0u8; BLOCK], vm_memory::GuestAddress(data_addr(index)))
                .unwrap();
            push(
                &rig.mem,
                index,
                super::VIRTIO_BLK_T_IN,
                u64::from(i) * 8,
                Some((data_addr(index), BLOCK as u32)),
                indirect,
            );
        });
        settle(&mut worker);
        assert_eq!(used_idx(&rig.mem), 2 * REQUESTS);
        (0..REQUESTS).for_each(|i| {
            let index = REQUESTS + i;
            let mut got = vec![0u8; BLOCK];
            rig.mem
                .read_slice(&mut got, vm_memory::GuestAddress(data_addr(index)))
                .unwrap();
            assert_eq!(got, pattern(i));
            assert_eq!(status(&rig.mem, index), super::VIRTIO_BLK_S_OK);
            assert_eq!(used_len(&rig.mem, index), Some(BLOCK as u32 + 1));
        });
    }

    #[test]
    fn requests_are_in_flight_together_and_roundtrip() {
        roundtrip(&mut Rig::new("roundtrip", false, 0), false);
    }

    #[test]
    fn requests_roundtrip_without_io_uring() {
        let mut rig = Rig::new("blocking", false, 0);
        rig.disk.ring = None;
        roundtrip(&mut rig, false);
    }

    #[test]
    fn indirect_requests_roundtrip_with_event_idx() {
        let features = crate::devices::virtio_mmio::VIRTIO_RING_F_INDIRECT_DESC
            | crate::devices::virtio_mmio::VIRTIO_RING_F_EVENT_IDX;
        let mut rig = Rig::new("ring", false, features);
        roundtrip(&mut rig, true);
        // Every chain was taken, so the next notification is wanted at the next buffer.
        assert_eq!(queue().avail_event(&rig.mem), used_idx(&rig.mem));
    }

    #[test]
    fn interrupts_wait_for_used_event() {
        let features = crate::devices::virtio_mmio::VIRTIO_RING_F_EVENT_IDX;
        let mut rig = Rig::new("used-event", false, features);
        let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);
        let interrupted = || {
            crate::devices::virtio_mmio::testing::take_interrupt(
                &mut rig.transport.lock().unwrap().mmio,
            )
        };
        let read = |index: u16| {
            push(
                &rig.mem,
                index,
                super::VIRTIO_BLK_T_IN,
                u64::from(index) * 8,
                Some((data_addr(index), BLOCK as u32)),
                false,
            );
        };

        // The driver wants to hear about the fourth completion.
        queue().set_used_event(&rig.mem, 3);
        (0..4).for_each(read);
        settle(&mut worker);
        assert_eq!(used_idx(&rig.mem), 4);
        assert!(interrupted());

        // Nothing is due until the used index passes 100.
        queue().set_used_event(&rig.mem, 100);
        (4..8).for_each(read);
        settle(&mut worker);
        assert_eq!(used_idx(&rig.mem), 8);
        assert!(!interrupted());
    }

    #[test]
    fn admission_waits_for_the_bounce_budget() {
        const LEN: u32 = 4 * 1024 * 1024;
        let mut rig = Rig::new("budget", false, 0);
        let uses_ring = rig.disk.ring.is_some();
        let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);
        (0..3).for_each(|i| {
            push(
                &rig.mem,
                i,
                super::VIRTIO_BLK_T_IN,
                0,
                Some((DATA_ADDR, LEN)),
                false,
            );
        });
        // Two requests fill the budget. The third starts once one of them has finished.
        if uses_ring {
            assert_eq!(worker.admit(), 2);
            assert_eq!(in_flight(&worker), 2);
        }
        settle(&mut worker);
        assert_eq!(used_idx(&rig.mem), 3);
        (0..3).for_each(|i| assert_eq!(status(&rig.mem, i), super::VIRTIO_BLK_S_OK));
    }

    #[test]
    fn reset_drops_requests_popped_before_it() {
        const REQUESTS: u16 = 4;
        let mut rig = Rig::new("reset", false, 0);
        let uses_ring = rig.disk.ring.is_some();
        let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);
        (0..REQUESTS).for_each(|i| {
            rig.mem
                .write_slice(&[0xeeu8; BLOCK], vm_memory::GuestAddress(data_addr(i)))
                .unwrap();
            push(
                &rig.mem,
                i,
                super::VIRTIO_BLK_T_IN,
                u64::from(i) * 8,
                Some((data_addr(i), BLOCK as u32)),
                false,
            );
        });
        assert_eq!(worker.admit(), usize::from(REQUESTS));
        worker.submit();
        rig.transport.lock().unwrap().mmio.reset();
        settle(&mut worker);

        assert_eq!(used_idx(&rig.mem), 0);
        // Without a ring the reads finished before the reset and already reached the guest.
        if uses_ring {
            (0..REQUESTS).for_each(|i| {
                let mut got = vec![0u8; BLOCK];
                rig.mem
                    .read_slice(&mut got, vm_memory::GuestAddress(data_addr(i)))
                    .unwrap();
                assert_eq!(got, vec![0xeeu8; BLOCK]);
                assert_eq!(status(&rig.mem, i), 0xff);
            });
        }
    }

    #[test]
    fn requests_without_host_io_are_answered() {
        let mut rig = Rig::new("replies", false, 0);
        let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);
        let past_end = DISK_SIZE / super::SECTOR_SIZE;
        push(
            &rig.mem,
            0,
            super::VIRTIO_BLK_T_IN,
            past_end,
            Some((data_addr(0), BLOCK as u32)),
            false,
        );
        push(&rig.mem, 1, 0x7fff, 0, None, false);
        push(
            &rig.mem,
            2,
            super::VIRTIO_BLK_T_GET_ID,
            0,
            Some((data_addr(2), super::DEVICE_ID_LEN as u32)),
            false,
        );
        // FLUSH was not negotiated.
        push(&rig.mem, 3, super::VIRTIO_BLK_T_FLUSH, 0, None, false);
        settle(&mut worker);

        assert_eq!(used_idx(&rig.mem), 4);
        assert_eq!(status(&rig.mem, 0), super::VIRTIO_BLK_S_IOERR);
        assert_eq!(used_len(&rig.mem, 0), Some(1));
        assert_eq!(status(&rig.mem, 1), super::VIRTIO_BLK_S_UNSUPP);
        assert_eq!(status(&rig.mem, 2), super::VIRTIO_BLK_S_OK);
        assert_eq!(used_len(&rig.mem, 2), Some(super::DEVICE_ID_LEN as u32 + 1));
        let mut id = [0xffu8; super::DEVICE_ID_LEN];
        rig.mem
            .read_slice(&mut id, vm_memory::GuestAddress(data_addr(2)))
            .unwrap();
        assert_eq!(&id[..super::DEVICE_ID.len()], super::DEVICE_ID);
        assert!(id[super::DEVICE_ID.len()..].iter().all(|&b| b == 0));
        assert_eq!(status(&rig.mem, 3), super::VIRTIO_BLK_S_UNSUPP);
    }

    #[test]
    fn flush_and_write_follow_the_readonly_flag() {
        let features = super::VIRTIO_BLK_F_FLUSH;
        let run = |name: &str, readonly: bool| {
            let mut rig = Rig::new(name, readonly, features);
            let mut worker = super::Worker::new(&rig.transport, &rig.mem, &mut rig.disk);
            push(
                &rig.mem,
                0,
                super::VIRTIO_BLK_T_OUT,
                0,
                Some((data_addr(0), BLOCK as u32)),
                false,
            );
            push(&rig.mem, 1, super::VIRTIO_BLK_T_FLUSH, 0, None, false);
            settle(&mut worker);
            assert_eq!(used_idx(&rig.mem), 2);
            (status(&rig.mem, 0), status(&rig.mem, 1))
        };
        assert_eq!(
            run("flush-rw", false),
            (super::VIRTIO_BLK_S_OK, super::VIRTIO_BLK_S_OK)
        );
        assert_eq!(
            run("flush-ro", true),
            (super::VIRTIO_BLK_S_IOERR, super::VIRTIO_BLK_S_OK)
        );
    }

    #[test]
    fn buf_pool_reuses_buffers_up_to_its_cap() {
        let mut pool = super::BufPool::default();
        let small = pool.take(100).unwrap();
        assert_eq!(small.cap, super::IO_ALIGN);
        let ptr = small.ptr;
        pool.put(small);
        assert_eq!(pool.take(super::IO_ALIGN).unwrap().ptr, ptr);
        assert_eq!(pool.bytes, 0);

        // A buffer too small for the request is replaced, not grown.
        pool.put(super::AlignedBuf::new(super::IO_ALIGN).unwrap());
        assert_eq!(
            pool.take(3 * super::IO_ALIGN).unwrap().cap,
            3 * super::IO_ALIGN
        );

        (0..3).for_each(|_| {
            pool.put(super::AlignedBuf::new(super::POOL_RETAIN_MAX / 2).unwrap());
        });
        assert_eq!(pool.free.len(), 2);
        assert_eq!(pool.bytes, super::POOL_RETAIN_MAX);
    }
}
