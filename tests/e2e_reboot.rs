//! End-to-end guest reset: the machine boots again, or the VMM leaves when asked to.

#[path = "support/guest.rs"]
mod guest;
#[path = "support/kvm.rs"]
mod kvm;
#[path = "support/run.rs"]
mod run;

const CMDLINE: &str = "console=ttyS0 reboot=k panic=1 pci=off nomodule kitsune.reboot";

/// The first boot leaves a file on the disk and resets the machine. The second boot finds the
/// file through the same devices and powers off.
#[test]
fn reboot_boots_again_and_keeps_the_disk() {
    kvm::require_kvm();
    guest::prepare_guest();
    let dir = guest::guest_dir();
    let kernel = dir.join("vmlinux");
    let initrd = dir.join("initrd.img");
    // A private copy, so that no earlier run can have left the file behind.
    let disk = dir.join("disk-reboot.ext4");
    std::fs::copy(dir.join("disk.ext4"), &disk).expect("copy disk image");

    let (output, code) = run::run_until(
        &[
            "run",
            "--kernel",
            kernel.to_str().unwrap(),
            "--initrd",
            initrd.to_str().unwrap(),
            "--block",
            disk.to_str().unwrap(),
            "--memory",
            "512",
            "--cpus",
            "2",
            "--cmdline",
            CMDLINE,
        ],
        std::time::Duration::from_secs(120),
        &[],
    );
    let _ = std::fs::remove_file(&disk);

    run::assert_contains(&output, "reboot: Restarting system");
    run::assert_contains(&output, "kitsune-reboot-ok");
    run::assert_contains(&output, "reboot: Power down");
    assert_eq!(
        output.matches("Linux version").count(),
        2,
        "expected two boots\n{output}"
    );
    assert_eq!(
        output.matches("kitsune-cpus=2").count(),
        2,
        "expected both vCPUs online in both boots\n{output}"
    );
    assert_eq!(code, Some(0), "kitsune exit code {code:?}\n{output}");
}

#[test]
fn no_reboot_exits_on_reset() {
    kvm::require_kvm();
    guest::prepare_guest();
    let dir = guest::guest_dir();
    let kernel = dir.join("vmlinux");
    let initrd = dir.join("initrd.img");

    let (output, code) = run::run_until(
        &[
            "run",
            "--kernel",
            kernel.to_str().unwrap(),
            "--initrd",
            initrd.to_str().unwrap(),
            "--memory",
            "512",
            "--no-reboot",
            "--cmdline",
            CMDLINE,
        ],
        std::time::Duration::from_secs(90),
        &[],
    );

    run::assert_contains(&output, "reboot: Restarting system");
    assert_eq!(
        output.matches("Linux version").count(),
        1,
        "expected a single boot\n{output}"
    );
    assert!(
        !output.contains("kitsune-reboot-returned"),
        "reboot returned to guest userspace\n{output}"
    );
    assert_eq!(code, Some(0), "kitsune exit code {code:?}\n{output}");
}
