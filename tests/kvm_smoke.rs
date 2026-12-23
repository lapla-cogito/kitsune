//! Light KVM smoke tests (no guest Linux image required).

#[path = "support/kvm.rs"]
mod kvm;

/// Guests share the host console and a process-wide signal handler, so they run one at a time.
static GUEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn create_vm_and_debug_exit() {
    kvm::require_kvm();
    let _guard = GUEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let config = kitsune::VmmConfig {
        mem_size: 4 * 1024 * 1024,
        num_vcpus: 1,
        ..Default::default()
    };
    let mut vmm = kitsune::Vmm::new(&config).expect("Vmm::new");
    // Real mode: OUT 0x00 to port 0x501 (isa-debug-exit style).
    // HLT alone is handled in-kernel when irqchip/PIT is enabled.
    //   mov dx, 0x501
    //   xor al, al
    //   out dx, al
    let code = [0xba, 0x01, 0x05, 0x30, 0xc0, 0xee];
    vmm.load_flat_binary(&code, 0, 0).expect("load");
    vmm.run().expect("run to debug exit");
}

#[test]
fn reset_ends_the_run_when_configured_to_exit() {
    kvm::require_kvm();
    let _guard = GUEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let config = kitsune::VmmConfig {
        mem_size: 4 * 1024 * 1024,
        num_vcpus: 1,
        on_reset: kitsune::OnReset::Exit,
    };
    let mut vmm = kitsune::Vmm::new(&config).expect("Vmm::new");
    // Real mode: pulse the reset line through the keyboard controller. A guest that keeps
    // running after that reports failure on the debug exit port.
    //   mov al, 0xfe
    //   out 0x64, al
    //   mov dx, 0x501
    //   mov al, 1
    //   out dx, al
    let code = [0xb0, 0xfe, 0xe6, 0x64, 0xba, 0x01, 0x05, 0xb0, 0x01, 0xee];
    vmm.load_flat_binary(&code, 0, 0).expect("load");
    vmm.run().expect("run to reset");
}
