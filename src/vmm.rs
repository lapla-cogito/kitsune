use vm_memory::GuestMemoryBackend as _;
use vm_memory::bytes::Bytes as _;

/// I/O port used as a guest -> host stop request in flat-binary mode (`exit_on_hlt`).
/// Compatible with QEMU `isa-debug-exit` (write 0 = success).
const DEBUG_EXIT_IOPORT: u16 = 0x501;

/// Signal used to force `KVM_RUN` to return `EINTR` on vCPU threads (stop / join).
const VCPU_KICK_SIGNUM: libc::c_int = libc::SIGUSR2;

/// What a power cycle boots.
#[derive(Debug, Clone)]
enum Boot {
    FlatBinary {
        image: Vec<u8>,
        load_addr: u64,
        entry: u64,
    },
    Linux {
        kernel: std::path::PathBuf,
        initrd: Option<std::path::PathBuf>,
        cmdline: String,
    },
}

/// The KVM half of the machine: a VM, its memory, and its vCPUs.
///
/// A reset replaces all three, which returns the state KVM keeps for the guest (registers,
/// interrupt controllers, timers, paravirtual clocks) to its power-on values.
///
/// Fields drop in declaration order, so the memory outlives the VM and the vCPUs that map it.
struct Machine {
    vcpus: Vec<kvm_ioctls::VcpuFd>,
    vm: kvm_ioctls::VmFd,
    guest_mem: vm_memory::GuestMemoryMmap<()>,
}

impl Machine {
    /// Create a VM with guest memory, IRQ chip, PIT, and `config.num_vcpus` vCPUs.
    fn new(kvm: &kvm_ioctls::Kvm, config: &crate::config::VmmConfig) -> crate::error::Result<Self> {
        let vm = kvm.create_vm().map_err(crate::error::Error::KvmIoctl)?;
        vm.set_tss_address(crate::boot::KVM_TSS_ADDRESS)
            .map_err(crate::error::Error::KvmIoctl)?;
        vm.create_irq_chip()
            .map_err(crate::error::Error::KvmIoctl)?;
        let pit_config = kvm_bindings::kvm_pit_config {
            flags: kvm_bindings::KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        };
        vm.create_pit2(pit_config)
            .map_err(crate::error::Error::KvmIoctl)?;

        let guest_mem = crate::memory::create_guest_memory(&vm, config.mem_size)?;

        let vcpus = (0..config.num_vcpus)
            .map(|id| {
                let vcpu = vm
                    .create_vcpu(u64::from(id))
                    .map_err(crate::error::Error::KvmIoctl)?;
                crate::vcpu::setup_cpuid(kvm, &vcpu, id, config.num_vcpus)?;
                Ok(vcpu)
            })
            .collect::<crate::error::Result<_>>()?;

        Ok(Self {
            vcpus,
            vm,
            guest_mem,
        })
    }
}

/// Virtual machine monitor instance.
pub struct Vmm {
    kvm: kvm_ioctls::Kvm,
    config: crate::config::VmmConfig,
    machine: Machine,
    pio: crate::devices::PioBus,
    mmio_devices: Vec<std::sync::Arc<dyn crate::devices::MmioDevice>>,
    /// Loaded again after every reset.
    boot: Option<Boot>,
    /// When true, `VcpuExit::Hlt` ends `run()`.
    exit_on_hlt: bool,
    /// When true, HLT/PAUSE/MWAIT are handled in-kernel (no userspace exit).
    idle_exits_disabled: bool,
}

impl Vmm {
    /// Create a VM with guest memory, IRQ chip, PIT, and `config.num_vcpus` vCPUs.
    pub fn new(config: &crate::config::VmmConfig) -> crate::error::Result<Self> {
        if config.num_vcpus == 0 || config.num_vcpus > crate::config::MAX_VCPUS {
            return Err(crate::error::Error::InvalidVcpuCount(
                config.num_vcpus,
                crate::config::MAX_VCPUS,
            ));
        }

        let kvm = kvm_ioctls::Kvm::new().map_err(crate::error::Error::KvmOpen)?;
        let api_version = kvm.get_api_version();
        if api_version as u32 != kvm_bindings::KVM_API_VERSION {
            return Err(crate::error::Error::KvmApiVersion {
                found: api_version,
                expected: kvm_bindings::KVM_API_VERSION as i32,
            });
        }

        let machine = Machine::new(&kvm, config)?;
        let pio = crate::devices::PioBus::new(&machine.vm)?;

        Ok(Self {
            kvm,
            config: config.clone(),
            machine,
            pio,
            mmio_devices: Vec::new(),
            boot: None,
            exit_on_hlt: true,
            idle_exits_disabled: false,
        })
    }

    /// Prefer in-kernel idle instructions so guests do not exit to userspace on HLT/PAUSE/MWAIT.
    /// Tries the richest flag set first, then falls back.
    ///
    /// Flat-binary mode must keep HLT exits (`exit_on_hlt`); only call this for direct kernel boot.
    fn try_disable_idle_exits(vm: &kvm_ioctls::VmFd) -> bool {
        let cap_id = kvm_bindings::KVM_CAP_X86_DISABLE_EXITS as i32;
        if vm.check_extension_raw(cap_id as libc::c_ulong) <= 0 {
            return false;
        }

        let attempts = [
            kvm_bindings::KVM_X86_DISABLE_EXITS_HLT
                | kvm_bindings::KVM_X86_DISABLE_EXITS_PAUSE
                | kvm_bindings::KVM_X86_DISABLE_EXITS_MWAIT,
            kvm_bindings::KVM_X86_DISABLE_EXITS_HLT | kvm_bindings::KVM_X86_DISABLE_EXITS_PAUSE,
            kvm_bindings::KVM_X86_DISABLE_EXITS_HLT,
        ];

        for flags in attempts {
            let mut cap = kvm_bindings::kvm_enable_cap {
                cap: kvm_bindings::KVM_CAP_X86_DISABLE_EXITS,
                ..Default::default()
            };
            cap.args[0] = u64::from(flags);
            if vm.enable_cap(&cap).is_ok() {
                return true;
            }
        }
        false
    }

    /// Attach a virtio-blk device backed by the given host path.
    pub fn add_block_device(&mut self, path: &std::path::Path) -> crate::error::Result<()> {
        if self
            .mmio_devices
            .iter()
            .any(|dev| dev.kind() == crate::devices::MmioKind::Block)
        {
            return Err(crate::error::Error::Block(
                "only one block device is supported".into(),
            ));
        }
        self.mmio_devices
            .push(std::sync::Arc::new(crate::devices::VirtioBlock::new(
                path,
                &self.machine.vm,
            )?));
        Ok(())
    }

    /// Attach a virtio-net device backed by the given host TAP interface.
    pub fn add_net_device(&mut self, tap_ifname: &str) -> crate::error::Result<()> {
        if self
            .mmio_devices
            .iter()
            .any(|dev| dev.kind() == crate::devices::MmioKind::Net)
        {
            return Err(crate::error::Error::Net(
                "only one network device is supported".into(),
            ));
        }
        self.mmio_devices
            .push(std::sync::Arc::new(crate::devices::VirtioNet::new(
                tap_ifname,
                &self.machine.vm,
            )?));
        Ok(())
    }

    /// Attach a virtio-vsock device.
    pub fn add_vsock_device(
        &mut self,
        guest_cid: u64,
        uds_path: &std::path::Path,
    ) -> crate::error::Result<()> {
        if self
            .mmio_devices
            .iter()
            .any(|dev| dev.kind() == crate::devices::MmioKind::Vsock)
        {
            return Err(crate::error::Error::Vsock(
                "only one vsock device is supported".into(),
            ));
        }
        self.mmio_devices
            .push(std::sync::Arc::new(crate::devices::VirtioVsock::new(
                guest_cid,
                uds_path,
                &self.machine.vm,
            )?));
        Ok(())
    }

    /// Load a flat binary into guest memory and set the real-mode entry point.
    pub fn load_flat_binary(
        &mut self,
        image: &[u8],
        load_addr: u64,
        entry: u64,
    ) -> crate::error::Result<()> {
        self.boot = Some(Boot::FlatBinary {
            image: image.to_vec(),
            load_addr,
            entry,
        });
        self.load()
    }

    /// Load a Linux kernel (ELF or bzImage), optional initrd, and cmdline.
    ///
    /// The files are read again each time the guest resets the machine.
    pub fn load_kernel(
        &mut self,
        config: &crate::boot::KernelBootConfig<'_>,
    ) -> crate::error::Result<()> {
        self.boot = Some(Boot::Linux {
            kernel: config.kernel.to_path_buf(),
            initrd: config.initrd.map(std::path::Path::to_path_buf),
            cmdline: config.cmdline.to_owned(),
        });
        self.load()
    }

    /// Write the boot image into guest memory and point the vCPUs at it.
    fn load(&mut self) -> crate::error::Result<()> {
        let Machine {
            vcpus,
            vm,
            guest_mem,
        } = &self.machine;

        match &self.boot {
            None => {}
            Some(Boot::FlatBinary {
                image,
                load_addr,
                entry,
            }) => {
                if self.config.num_vcpus != 1 {
                    return Err(crate::error::Error::FlatBinaryMultiVcpu);
                }
                if !guest_mem.check_range(vm_memory::GuestAddress(*load_addr), image.len()) {
                    return Err(crate::error::Error::ImageDoesNotFit {
                        load_addr: *load_addr,
                        len: image.len(),
                    });
                }

                guest_mem
                    .write_slice(image, vm_memory::GuestAddress(*load_addr))
                    .map_err(|e| crate::error::Error::MemoryAccess(e.to_string()))?;

                crate::vcpu::setup_real_mode(&vcpus[0], *entry)?;
                self.exit_on_hlt = true;
                self.idle_exits_disabled = false;
            }
            Some(Boot::Linux {
                kernel,
                initrd,
                cmdline,
            }) => {
                let virtio: Vec<_> = self.mmio_devices.iter().map(|dev| dev.acpi()).collect();
                let rsdp = crate::acpi::install_tables(guest_mem, &virtio, self.config.num_vcpus)?;

                let entry = crate::boot::load_linux(
                    guest_mem,
                    &crate::boot::KernelBootConfig {
                        kernel,
                        initrd: initrd.as_deref(),
                        cmdline,
                    },
                    rsdp,
                )?;

                match entry {
                    crate::boot::KernelEntry::Linux64 { rip } => {
                        crate::vcpu::setup_long_mode(&vcpus[0], guest_mem, rip)?;
                    }
                    crate::boot::KernelEntry::Pvh { rip, start_info } => {
                        crate::vcpu::setup_pvh(&vcpus[0], guest_mem, rip, start_info)?;
                    }
                }

                // APs wait for INIT/SIPI from the BSP (handled by the in-kernel irqchip).
                for ap in vcpus.iter().skip(1) {
                    let mp = kvm_bindings::kvm_mp_state {
                        mp_state: kvm_bindings::KVM_MP_STATE_UNINITIALIZED,
                    };
                    ap.set_mp_state(mp).map_err(crate::error::Error::KvmIoctl)?;
                }

                self.idle_exits_disabled = Self::try_disable_idle_exits(vm);
                self.exit_on_hlt = false;
            }
        }
        Ok(())
    }

    /// Run the machine until the guest shuts it down.
    ///
    /// When the guest resets the machine, it is power-cycled and booted again, unless the
    /// configuration asks to stop on reset.
    pub fn run(&mut self) -> crate::error::Result<()> {
        let _kick_handler = VcpuKickHandlerGuard::install()?;

        loop {
            let action = self.run_until_stopped()?;
            if action != crate::devices::PowerAction::Reset
                || self.config.on_reset == crate::config::OnReset::Exit
            {
                return Ok(());
            }
            self.reset()?;
        }
    }

    /// Power-cycle the machine. The state KVM keeps starts over in a new VM, the devices return
    /// to their power-on state, and the boot image is loaded again.
    fn reset(&mut self) -> crate::error::Result<()> {
        self.machine = Machine::new(&self.kvm, &self.config)?;
        let vm = &self.machine.vm;
        self.pio.reset(vm)?;
        self.mmio_devices.iter().try_for_each(|dev| dev.reset(vm))?;
        self.load()
    }

    /// Run all vCPUs until one of them stops the machine. Returns what the guest asked for.
    fn run_until_stopped(&mut self) -> crate::error::Result<crate::devices::PowerAction> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kick = std::sync::Arc::new(VcpuKickRegistry::new());
        let pio = self.pio.clone();
        let stdin_worker = crate::devices::StdinWorker::start(pio.serial())?;

        let mmio_devices = self.mmio_devices.clone();
        for (started, dev) in mmio_devices.iter().enumerate() {
            if let Err(e) = dev.start(self.machine.guest_mem.clone()) {
                for running in mmio_devices.iter().take(started) {
                    let _ = running.stop();
                }
                return Err(e);
            }
        }
        let mem = self.machine.guest_mem.clone();
        let exit_on_hlt = self.exit_on_hlt;
        let idle_exits_disabled = self.idle_exits_disabled;

        let mut vcpus = std::mem::take(&mut self.machine.vcpus);
        let bsp = vcpus.remove(0);

        let mut handles = Vec::with_capacity(vcpus.len());
        for (i, vcpu) in vcpus.into_iter().enumerate() {
            let id = (i + 1) as u8;
            let ctx = VcpuRunCtx {
                id,
                exit_on_hlt: false,
                idle_exits_disabled,
                stop: std::sync::Arc::clone(&stop),
                kick: std::sync::Arc::clone(&kick),
                pio: pio.clone(),
                mmio_devices: mmio_devices.clone(),
                mem: mem.clone(),
            };
            handles.push(
                std::thread::Builder::new()
                    .name(format!("vcpu-{id}"))
                    .spawn(move || run_vcpu_loop(vcpu, ctx))
                    .map_err(|e| crate::error::Error::VcpuThread(e.to_string()))?,
            );
        }

        let bsp_outcome = run_vcpu_loop(
            bsp,
            VcpuRunCtx {
                id: 0,
                exit_on_hlt,
                idle_exits_disabled,
                stop: std::sync::Arc::clone(&stop),
                kick: std::sync::Arc::clone(&kick),
                pio: pio.clone(),
                mmio_devices: mmio_devices.clone(),
                mem,
            },
        );
        // Ensure AP threads leave their KVM_RUN loops.
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        kick.kick_all();

        let none = |()| crate::devices::PowerAction::None;
        // Every thread is joined and every device stopped before the first error is returned.
        let outcomes: Vec<_> = std::iter::once(bsp_outcome)
            .chain(handles.into_iter().map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(crate::error::Error::VcpuThread(
                        "vCPU thread panicked".into(),
                    ))
                })
            }))
            .chain(std::iter::once_with(|| stdin_worker.stop().map(none)))
            .chain(mmio_devices.iter().map(|dev| dev.stop().map(none)))
            .collect();
        outcomes
            .into_iter()
            .try_fold(crate::devices::PowerAction::None, |action, outcome| {
                outcome.map(|next| action.max(next))
            })
    }
}

struct VcpuRunCtx {
    id: u8,
    exit_on_hlt: bool,
    idle_exits_disabled: bool,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    kick: std::sync::Arc<VcpuKickRegistry>,
    pio: crate::devices::PioBus,
    mmio_devices: Vec<std::sync::Arc<dyn crate::devices::MmioDevice>>,
    mem: vm_memory::GuestMemoryMmap<()>,
}

/// Run one vCPU until the machine stops. Returns the request this vCPU stopped it for, or
/// [`crate::devices::PowerAction::None`] when another vCPU did.
fn run_vcpu_loop(
    mut vcpu: kvm_ioctls::VcpuFd,
    ctx: VcpuRunCtx,
) -> crate::error::Result<crate::devices::PowerAction> {
    let _registration = ctx.kick.register();

    while !ctx.stop.load(std::sync::atomic::Ordering::Relaxed) {
        let exit = match vcpu.run() {
            Ok(exit) => exit,
            // EINTR: on-demand kick (stop). EAGAIN: AP not yet runnable (Wait-For-SIPI).
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => {
                if e.errno() == libc::EAGAIN {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                continue;
            }
            Err(e) => {
                request_stop(&ctx);
                return Err(crate::error::Error::KvmIoctl(e));
            }
        };

        match exit {
            kvm_ioctls::VcpuExit::IoOut(port, data) => {
                if ctx.exit_on_hlt && port == DEBUG_EXIT_IOPORT {
                    request_stop(&ctx);
                    let code = data.first().copied().unwrap_or(0);
                    if code != 0 {
                        return Err(crate::error::Error::UnexpectedExit(format!(
                            "vcpu{} debug exit status {code}",
                            ctx.id
                        )));
                    }
                    return Ok(crate::devices::PowerAction::Shutdown);
                }
                match ctx.pio.write(port, data)? {
                    crate::devices::PowerAction::None => {}
                    action => {
                        request_stop(&ctx);
                        return Ok(action);
                    }
                }
            }
            kvm_ioctls::VcpuExit::IoIn(port, data) => {
                ctx.pio.read(port, data);
            }
            kvm_ioctls::VcpuExit::MmioRead(addr, data) => {
                if let Some(dev) = ctx
                    .mmio_devices
                    .iter()
                    .find(|dev| dev.range().contains(&addr))
                {
                    dev.read(addr, data);
                }
            }
            kvm_ioctls::VcpuExit::MmioWrite(addr, data) => {
                if let Some(dev) = ctx
                    .mmio_devices
                    .iter()
                    .find(|dev| dev.range().contains(&addr))
                {
                    dev.write(addr, data, &ctx.mem)?;
                }
            }
            kvm_ioctls::VcpuExit::Hlt => {
                if ctx.exit_on_hlt {
                    request_stop(&ctx);
                    return Ok(crate::devices::PowerAction::Shutdown);
                }
                if ctx.idle_exits_disabled {
                    continue;
                }
                idle_wait(&ctx);
            }
            kvm_ioctls::VcpuExit::Shutdown => {
                request_stop(&ctx);
                return Ok(crate::devices::PowerAction::Shutdown);
            }
            kvm_ioctls::VcpuExit::SystemEvent(event_type, _) => match event_type {
                kvm_bindings::KVM_SYSTEM_EVENT_SHUTDOWN => {
                    request_stop(&ctx);
                    return Ok(crate::devices::PowerAction::Shutdown);
                }
                kvm_bindings::KVM_SYSTEM_EVENT_RESET => {
                    request_stop(&ctx);
                    return Ok(crate::devices::PowerAction::Reset);
                }
                other => {
                    request_stop(&ctx);
                    return Err(crate::error::Error::UnexpectedExit(format!(
                        "vcpu{} system event {other}",
                        ctx.id
                    )));
                }
            },
            other => {
                request_stop(&ctx);
                return Err(crate::error::Error::UnexpectedExit(format!(
                    "vcpu{} {other:?}",
                    ctx.id
                )));
            }
        }
    }
    Ok(crate::devices::PowerAction::None)
}

fn request_stop(ctx: &VcpuRunCtx) {
    ctx.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    ctx.kick.kick_all();
}

/// Interruptible idle when userspace still sees HLT exits.
fn idle_wait(ctx: &VcpuRunCtx) {
    const SLICE: std::time::Duration = std::time::Duration::from_millis(1);
    const SLICES: u32 = 10; // ~10 ms total before re-entering KVM_RUN
    for _ in 0..SLICES {
        if ctx.stop.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        std::thread::sleep(SLICE);
    }
}

/// Tracks live vCPU threads so stop can interrupt blocking `KVM_RUN`.
struct VcpuKickRegistry {
    threads: std::sync::Mutex<Vec<libc::pthread_t>>,
}

impl VcpuKickRegistry {
    fn new() -> Self {
        Self {
            threads: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn register(self: &std::sync::Arc<Self>) -> VcpuKickRegistration {
        // SAFETY: pthread_self is always valid for the calling thread.
        let tid = unsafe { libc::pthread_self() };
        self.threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tid);
        VcpuKickRegistration {
            registry: std::sync::Arc::clone(self),
            tid,
        }
    }

    fn kick_all(&self) {
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        for &tid in threads.iter() {
            // SAFETY: tid was recorded from a live vCPU thread; SIGUSR2 has a no-op handler.
            unsafe {
                let _ = libc::pthread_kill(tid, VCPU_KICK_SIGNUM);
            }
        }
    }
}

struct VcpuKickRegistration {
    registry: std::sync::Arc<VcpuKickRegistry>,
    tid: libc::pthread_t,
}

impl Drop for VcpuKickRegistration {
    fn drop(&mut self) {
        let mut threads = self
            .registry
            .threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        threads.retain(|&t| t != self.tid);
    }
}

/// Installs a temporary SIGUSR2 handler for the duration of [`Vmm::run`].
struct VcpuKickHandlerGuard {
    prev: libc::sigaction,
}

impl VcpuKickHandlerGuard {
    fn install() -> crate::error::Result<Self> {
        // SAFETY: no-op handler without SA_RESTART so KVM_RUN returns EINTR on kick.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = noop_vcpu_kick as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(VCPU_KICK_SIGNUM, &sa, &mut prev) != 0 {
                return Err(crate::error::Error::Serial(format!(
                    "sigaction SIGUSR2: {}",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(Self { prev })
        }
    }
}

impl Drop for VcpuKickHandlerGuard {
    fn drop(&mut self) {
        // SAFETY: restore the previous disposition installed before run().
        unsafe {
            let _ = libc::sigaction(VCPU_KICK_SIGNUM, &self.prev, std::ptr::null_mut());
        }
    }
}

extern "C" fn noop_vcpu_kick(_: libc::c_int) {}
