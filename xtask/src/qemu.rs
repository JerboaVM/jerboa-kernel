//! Starting a VM, under QEMU, under Spark (the Jerboa VMM) or under
//! Firecracker, and reading its console.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::control::{Host, Session};
use crate::symbols::Symbols;
use crate::{Arch, Options, PROGRAMS, build_kernel, build_program, root};
use jk_core::control::ToHost;

/// Where the test payload is placed in guest memory on ARM64. QEMU loads no
/// initial RAM disk for an ELF kernel there, so the generic loader device
/// puts the file at this address and the kernel is told on its command line.
const ARM_PAYLOAD_ADDR: u64 = 0x4800_0000;

/// How long a guest that timed out has to print the state it was asked for.
const DUMP_WAIT: Duration = Duration::from_secs(5);
/// Where the memory of QEMU's ARM64 machine starts.
const ARM_RAM_BASE: u64 = 0x4000_0000;
/// What the kernel and the device tree are left at the start of memory
/// when the payload has to go lower than its usual place.
const ARM_PAYLOAD_FLOOR: u64 = 16 << 20;

/// Where a payload of `size` bytes goes in an ARM64 VM of `mem_mib`: the
/// usual address, or as high as it fits in a VM too small for that. A
/// payload outside memory is one the kernel cannot see, and it then says
/// only that it has no program.
fn arm_payload_addr(mem_mib: u32, size: u64) -> Result<u64, String> {
    let top = ARM_RAM_BASE + (u64::from(mem_mib) << 20);
    let room = (size + 0xfff) & !0xfff;
    let highest = top
        .checked_sub(room)
        .map(|at| at & !0x1f_ffff)
        .filter(|at| *at >= ARM_RAM_BASE + ARM_PAYLOAD_FLOOR)
        .ok_or_else(|| {
            format!("a program of {size} bytes does not fit in a VM of {mem_mib} MiB")
        })?;
    Ok(highest.min(ARM_PAYLOAD_ADDR))
}

/// A VMM the suite knows how to start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmmKind {
    Qemu,
    Spark,
    Firecracker,
    Wasm,
}

/// The VMM a VM runs on.
pub enum Vmm {
    Qemu,
    /// The path of a Spark binary that can start VMs.
    Spark(PathBuf),
    /// The path of a Firecracker binary, which starts VMs on Linux with
    /// KVM and has PCI (1.13 and later).
    Firecracker(PathBuf),
    /// No VM: the kernel as a WebAssembly module, with `wasm/run.mjs`
    /// under Node for its machine.
    Wasm,
}

impl Vmm {
    /// The VMM for a VM of `arch`, with disks or without: the one asked
    /// for, or QEMU wherever QEMU can do it. `Err` says why there is none.
    pub fn choose(asked: Option<VmmKind>, arch: Arch, disks: bool) -> Result<Vmm, String> {
        // QEMU's ARM64 machine offers message-signalled interrupts only
        // through an interrupt translation service that Hypervisor.framework
        // does not provide; the contract's GICv2m frame is Spark's. The
        // kernel falls back to wired interrupts on QEMU, so QEMU runs
        // devices when asked to; the contract's machine is the default.
        let needs_spark = arch == Arch::Aarch64 && disks;
        match asked {
            Some(VmmKind::Qemu) => Ok(Vmm::Qemu),
            Some(VmmKind::Firecracker) => firecracker(arch).map(Vmm::Firecracker),
            Some(VmmKind::Wasm) if arch == Arch::Aarch64 => Ok(Vmm::Wasm),
            Some(VmmKind::Wasm) => Err("the wasm kernel runs ARM64 programs only".into()),
            None if !needs_spark => Ok(Vmm::Qemu),
            _ if arch != Arch::host() => Err(format!(
                "Spark only runs {} guests here",
                Arch::host().name()
            )),
            _ => spark().map(Vmm::Spark),
        }
    }
}

/// Finds a Firecracker binary: `$JK_FIRECRACKER`, or `firecracker` on the
/// path. It runs x86_64 guests only: its ARM64 machine loads a Linux
/// `Image`, takes message-signalled interrupts through an ITS and has a
/// 16550 for a console, none of which the kernel has.
fn firecracker(arch: Arch) -> Result<PathBuf, String> {
    if !cfg!(target_os = "linux") || !Path::new("/dev/kvm").exists() {
        return Err("Firecracker runs on Linux with KVM".into());
    }
    if arch != Arch::X86_64 || Arch::host() != Arch::X86_64 {
        return Err("the kernel boots on Firecracker on x86_64 only".into());
    }
    if let Some(path) = std::env::var_os("JK_FIRECRACKER") {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("firecracker"))
        .find(|p| p.is_file())
        .ok_or_else(|| "no firecracker on the path (set JK_FIRECRACKER)".into())
}

/// The vsock port of the host the kernel connects its control channel
/// to when the machine has no console device: Firecracker's.
const CONTROL_PORT: u32 = 0x4a4b_4354;

/// Finds a Spark binary and makes it able to start VMs.
fn spark() -> Result<PathBuf, String> {
    let sibling = root().parent().map(|p| p.join("spark")).unwrap_or_default();
    let source = match std::env::var_os("JK_SPARK") {
        Some(path) => PathBuf::from(path),
        None => ["release", "debug"]
            .iter()
            .map(|profile| sibling.join("target").join(profile).join("spark"))
            .filter(|p| p.is_file())
            .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .ok_or_else(|| format!("no Spark binary under {} (set JK_SPARK)", sibling.display()))?,
    };
    if !cfg!(target_os = "macos") {
        return Ok(source);
    }
    // macOS lets only binaries signed with the hypervisor entitlement
    // create VMs, and a build does not sign. Sign a copy of our own rather
    // than touch another project's build output.
    let copy = root().join("target").join("xtask").join("spark");
    let newer = |a: &Path, b: &Path| {
        let time = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        time(a) > time(b)
    };
    if !copy.is_file() || newer(&source, &copy) {
        let dir = copy.parent().expect("the copy has a directory");
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        std::fs::copy(&source, &copy).map_err(|e| format!("{}: {e}", source.display()))?;
        // The entitlements of the checkout the binary was built in: with
        // JK_SPARK that need not be the sibling of this repository.
        let entitlements = source
            .ancestors()
            .map(|dir| dir.join("entitlements.plist"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| sibling.join("entitlements.plist"));
        let signed = Command::new("codesign")
            .args(["--sign", "-", "--force", "--entitlements"])
            .arg(&entitlements)
            .arg(&copy)
            .output()
            .map_err(|e| format!("codesign: {e}"))?;
        if !signed.status.success() {
            let _ = std::fs::remove_file(&copy);
            return Err(format!(
                "codesign: {}",
                String::from_utf8_lossy(&signed.stderr).trim()
            ));
        }
    }
    Ok(copy)
}

pub struct Vm<'a> {
    pub arch: Arch,
    pub vmm: &'a Vmm,
    pub kernel: &'a Path,
    /// The program, loaded into memory by the VMM. A VM without one only
    /// runs what the kernel's own options ask for.
    pub payload: Option<&'a Path>,
    /// Disk images, the root disk first.
    pub disks: &'a [PathBuf],
    /// A file QEMU fills with every request the root disk is sent, in
    /// order (`blklogwrites`).
    pub log_writes: Option<&'a Path>,
    pub smp: u32,
    pub mem_mib: u32,
    /// Kernel options, before the program's arguments.
    pub append: &'a str,
    pub args: &'a [String],
    pub gdb: bool,
    /// The host's end of the control channel, for a VM that has one.
    /// Only on QEMU: Spark answers its own.
    pub control: Option<&'a Host>,
    /// What a device is to do wrong, as Spark's `--fault` takes it; empty
    /// for nothing. Only on Spark.
    pub fault: &'a str,
    /// The network card, for a VM that has one.
    pub net: Option<crate::netpeer::Card>,
    /// Volumes to mount: the label of the file system and the path in
    /// the guest. The first is on the disk after the root disk, and so on.
    pub mounts: &'a [(String, String)],
    /// Folders of the host to mount, in the order of their devices.
    pub shares: &'a [Share],
}

/// A folder of the host a guest is given.
#[derive(Clone)]
pub struct Share {
    /// The mount tag of its device.
    pub tag: String,
    pub host: PathBuf,
    /// The path in the guest.
    pub path: String,
    pub read_only: bool,
}

/// The PCI slot of the first folder of the host, as the contract has it.
const SHARE_SLOT: u8 = 16;

/// The PCI slot of the root disk on QEMU; the other disks follow.
const DISK_SLOT: u8 = 8;

/// What a VM did.
pub struct Outcome {
    /// The console, line by line.
    pub console: Vec<String>,
    /// The program's exit status as the kernel reported it on the console.
    pub guest_exit: Option<i32>,
    /// QEMU's own exit status; `None` when it was killed.
    pub qemu_exit: Option<i32>,
    /// What the kernel said on the control channel.
    pub heard: Vec<ToHost>,
    pub timed_out: bool,
    pub elapsed: Duration,
}

/// Whether the host can run `arch` guests with hardware virtualization.
pub fn accelerated(arch: Arch) -> bool {
    // HVF has no GICv2 to give a guest: under JK_GIC=2 a Mac emulates.
    let hvf = cfg!(target_os = "macos") && std::env::var("JK_GIC").as_deref() != Ok("2");
    arch == Arch::host() && (hvf || Path::new("/dev/kvm").exists())
}

impl Vm<'_> {
    /// The kernel command line: `first`, the options, and the program's
    /// arguments after `--`.
    fn cmdline(&self, first: &str) -> Result<String, String> {
        let mut cmdline = String::from(first);
        cmdline.push_str(self.append);
        if !self.args.is_empty() {
            cmdline.push_str(" --");
            for a in self.args {
                if a.contains(char::is_whitespace) {
                    return Err(format!(
                        "argument {a:?} has white space, which the kernel command line cannot carry"
                    ));
                }
                cmdline.push(' ');
                cmdline.push_str(a);
            }
        }
        Ok(cmdline.trim().to_string())
    }

    pub fn command(&self) -> Result<Command, String> {
        match self.vmm {
            Vmm::Qemu => self.qemu(),
            Vmm::Spark(spark) => self.spark(spark),
            Vmm::Firecracker(firecracker) => self.firecracker(firecracker),
            Vmm::Wasm => self.wasm(),
        }
    }

    /// The machine of `wasm/run.mjs`: one CPU, the contract's disks, card
    /// and control channel, and no folders of the host.
    fn wasm(&self) -> Result<Command, String> {
        use crate::netpeer::Link;
        if !self.shares.is_empty() {
            return Err("the wasm host has no virtio-9p".into());
        }
        let mut c = Command::new("node");
        c.arg(root().join("wasm/run.mjs"))
            .arg("--kernel")
            .arg(self.kernel)
            .args(["--mem", &self.mem_mib.to_string(), "--write"]);
        for disk in self.disks {
            c.arg("--disk").arg(disk);
        }
        if self.control().is_some() {
            c.arg("--control").arg(self.control_socket());
        }
        if let Some(card) = &self.net {
            let mac = card.mac.map(|b| format!("{b:02x}")).join(":");
            c.args(["--mac", &mac]);
            match &card.link {
                Link::User { forward } => {
                    c.arg("--loopback");
                    for f in forward {
                        if f.udp {
                            return Err("the wasm host forwards TCP only".into());
                        }
                        c.args(["-p", &format!("{}:{}", f.host, f.guest)]);
                    }
                }
                Link::Switch(socket) => {
                    c.arg("--switch").arg(socket);
                }
                Link::Tap(_) => return Err("the wasm host has no tap devices".into()),
            }
        }
        if let Some(payload) = self.payload {
            c.arg(payload);
        }
        c.arg("--").arg(self.cmdline("")?);
        Ok(c)
    }

    /// Firecracker with its devices on PCI, configured from a file. Its
    /// serial port is the console; the kernel reaches the control
    /// channel over vsock.
    fn firecracker(&self, firecracker: &Path) -> Result<Command, String> {
        if !self.shares.is_empty() {
            return Err("Firecracker has no virtio-9p".into());
        }
        let quote = |p: &Path| format!("{:?}", p.display().to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Firecracker's own options first: its PCI root port and serial
        // driver take none of the kernel's.
        let cmdline = self.cmdline(&format!("time={now} "))?;
        let mut boot = format!(
            r#""kernel_image_path":{},"boot_args":{:?}"#,
            quote(self.kernel),
            cmdline
        );
        if let Some(payload) = self.payload {
            boot.push_str(&format!(r#","initrd_path":{}"#, quote(payload)));
        }
        let drives: Vec<String> = self
            .disks
            .iter()
            .enumerate()
            .map(|(i, disk)| {
                format!(
                    r#"{{"drive_id":"disk{i}","path_on_host":{},"is_root_device":{},"is_read_only":false}}"#,
                    quote(disk),
                    i == 0
                )
            })
            .collect();
        let mut config = format!(
            r#"{{"boot-source":{{{boot}}},"drives":[{}],"machine-config":{{"vcpu_count":{},"mem_size_mib":{}}}"#,
            drives.join(","),
            self.smp,
            self.mem_mib
        );
        if let Some(card) = &self.net {
            use crate::netpeer::Link;
            let Link::Tap(tap) = &card.link else {
                return Err("Firecracker's network is a tap device: --net-tap".into());
            };
            let mac = card.mac.map(|b| format!("{b:02x}")).join(":");
            config.push_str(&format!(
                r#","network-interfaces":[{{"iface_id":"net0","host_dev_name":{tap:?},"guest_mac":"{mac}"}}]"#
            ));
        }
        if self.control().is_some() {
            // Firecracker connects a guest's connection to port P to
            // `uds_path` followed by `_P`: the harness listens there.
            let socket = self.control_socket();
            let uds = socket
                .to_str()
                .and_then(|s| s.strip_suffix(&format!("_{CONTROL_PORT}")))
                .ok_or("the control socket's path does not end in its port")?;
            config.push_str(&format!(r#","vsock":{{"guest_cid":3,"uds_path":{uds:?}}}"#));
            let _ = std::fs::remove_file(uds);
        }
        config.push('}');
        let path = self.net_file().with_extension("fc.json");
        write_creating(&path, &config)?;
        let mut c = Command::new(firecracker);
        c.args([
            "--no-api",
            "--enable-pci",
            "--level",
            "Warning",
            "--config-file",
        ])
        .arg(&path);
        Ok(c)
    }

    fn spark(&self, spark: &Path) -> Result<Command, String> {
        let mut c = Command::new(spark);
        c.arg("run").arg("--kernel").arg(self.kernel);
        c.args([
            "--cpus",
            &self.smp.to_string(),
            "--memory",
            &self.mem_mib.to_string(),
        ]);
        if let Some(payload) = self.payload {
            c.arg("--initrd").arg(payload);
        }
        for disk in self.disks {
            c.arg("--disk").arg(disk);
        }
        for (i, (label, path)) in self.mounts.iter().enumerate() {
            c.arg("--mount")
                .arg(format!("volume:{}:{label}:{path}", i + 1));
        }
        for (i, share) in self.shares.iter().enumerate() {
            let ro = if share.read_only { ",ro" } else { "" };
            c.arg("--share")
                .arg(format!("{}={}{ro}", share.tag, share.host.display()));
            c.arg("--mount").arg(format!("share:{i}:{}", share.path));
        }
        if let Some(log) = self.log_writes {
            c.arg("--disk-log").arg(log);
        }
        // Free memory goes back to the host, as on a machine the daemon
        // starts.
        c.arg("--balloon");
        if !self.fault.is_empty() {
            c.arg("--fault").arg(self.fault);
        }
        if let Some(card) = &self.net {
            use crate::netpeer::Link;
            let dotted = |ip: [u8; 4]| ip.map(|b| b.to_string()).join(".");
            let mac = card.mac.map(|b| format!("{b:02x}")).join(":");
            let (guest, gateway) = (dotted(card.ip), dotted(card.gateway));
            match &card.link {
                Link::User { forward } => {
                    let dns = card.dns().unwrap_or_default();
                    let forwards = forward
                        .iter()
                        .map(|f| f.spark(&guest))
                        .collect::<Vec<_>>()
                        .join(",");
                    // Spark's own user network, with the addresses QEMU's
                    // has. "development": the tests reach the host's
                    // loopback.
                    let json = format!(
                        r#"{{"mac":"{mac}","mtu":1500,"guest_ip":"{guest}","prefix":24,"gateway":"{gateway}","dns_ip":"{dns}","forwards":[{forwards}],"policy":{{"mode":"development"}}}}"#
                    );
                    let path = self.net_file();
                    write_creating(&path, &json)?;
                    c.arg("--net-user").arg(&path);
                    c.args(["--ip", &format!("{guest}/24,{gateway},1500"), "--dns", dns]);
                }
                Link::Switch(socket) => {
                    c.arg("--net-unix").arg(socket);
                    c.args([
                        "--ip",
                        &format!("{guest}/{},{gateway},{}", card.prefix, card.mtu),
                    ]);
                }
                Link::Tap(_) => {
                    return Err("Spark has no tap devices: --net-tap is for QEMU".into());
                }
            }
            c.args(["--mac", &mac]);
        }
        c.arg("--bootargs").arg(self.cmdline("")?);
        if self.gdb {
            c.args(["--gdb", "1234", "--gdb-wait"]);
        }
        Ok(c)
    }

    fn qemu(&self) -> Result<Command, String> {
        let size = match self.payload {
            Some(payload) => std::fs::metadata(payload)
                .map_err(|e| format!("{}: {e}", payload.display()))?
                .len(),
            None => 0,
        };
        let accel = if !accelerated(self.arch) {
            "tcg"
        } else if cfg!(target_os = "macos") {
            "hvf"
        } else {
            "kvm"
        };
        let mut c = Command::new(format!("qemu-system-{}", self.arch.name()));
        let mut cmdline = String::new();
        match self.arch {
            Arch::Aarch64 => {
                // JK_GIC=2 gives the guest the GICv2 of hosts that have no
                // GICv3 to offer (a Raspberry Pi's GIC-400).
                let gic = match std::env::var("JK_GIC").as_deref() {
                    Err(_) | Ok("3") => 3,
                    Ok("2") => 2,
                    Ok(other) => return Err(format!("JK_GIC={other}: 2 or 3")),
                };
                c.args(["-machine", &format!("virt,gic-version={gic}")]);
                if let Some(payload) = self.payload {
                    let addr = arm_payload_addr(self.mem_mib, size)?;
                    c.args([
                        "-device",
                        &format!(
                            "loader,file={},addr={addr:#x},force-raw=on",
                            payload.display()
                        ),
                    ]);
                    cmdline.push_str(&format!("payload={addr:#x},{size} "));
                }
            }
            Arch::X86_64 => {
                c.args(["-machine", "q35"]);
                // The program's exit status reaches QEMU's through this port.
                c.args(["-device", "isa-debug-exit,iobase=0x501,iosize=1"]);
                if let Some(payload) = self.payload {
                    c.arg("-initrd").arg(payload);
                }
                // The contract's x86_64 machine has no clock chip: the time
                // comes over the control channel, and until the kernel
                // drives it, from here.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                cmdline.push_str(&format!("time={now} "));
            }
        }
        c.args([
            "-accel",
            accel,
            "-cpu",
            if accel == "tcg" { "max" } else { "host" },
        ]);
        c.args([
            "-smp",
            &self.smp.to_string(),
            "-m",
            &self.mem_mib.to_string(),
        ]);
        c.args([
            "-display",
            "none",
            "-serial",
            "stdio",
            "-monitor",
            &format!(
                "unix:{},server=on,wait=off",
                self.monitor_socket().display()
            ),
            "-no-reboot",
        ]);
        c.arg("-kernel").arg(self.kernel);
        // The contract's slots: the root disk in 8, volumes from 9.
        for (i, disk) in self.disks.iter().enumerate() {
            match self.log_writes.filter(|_| i == 0) {
                None => c.args([
                    "-drive",
                    &format!(
                        "file={},format=raw,if=none,id=disk{i},cache=writeback,discard=unmap",
                        disk.display()
                    ),
                ]),
                // A node passes a discard on only if it was told to, the
                // logging one too.
                Some(log) => c.args([
                    "-blockdev",
                    &format!(
                        "driver=file,filename={},node-name=image{i},discard=unmap",
                        disk.display()
                    ),
                    "-blockdev",
                    &format!("driver=file,filename={},node-name=log{i}", log.display()),
                    "-blockdev",
                    &format!("driver=blklogwrites,file=image{i},log=log{i},node-name=disk{i},discard=unmap"),
                ]),
            };
            c.args([
                "-device",
                &format!(
                    "virtio-blk-pci,drive=disk{i},disable-legacy=on,addr={:#x}",
                    usize::from(DISK_SLOT) + i
                ),
            ]);
        }
        for (i, share) in self.shares.iter().enumerate() {
            let ro = if share.read_only { ",readonly=on" } else { "" };
            c.args([
                "-fsdev",
                &format!(
                    "local,id=share{i},path={},security_model=none{ro}",
                    share.host.display()
                ),
                "-device",
                &format!(
                    "virtio-9p-pci,fsdev=share{i},mount_tag={},disable-legacy=on,addr={:#x}",
                    share.tag,
                    usize::from(SHARE_SLOT) + i
                ),
            ]);
        }
        // Free page reporting, in the contract's slot. A message for each
        // of the four queues and the configuration's.
        if balloon(self.arch) {
            c.args([
                "-device",
                "virtio-balloon-pci,addr=4,disable-legacy=on,free-page-reporting=on,vectors=5",
            ]);
        }
        // The control channel in slot 1, as the contract puts it, on a
        // socket the harness answers.
        if self.control().is_some() {
            // Slot 1 is where QEMU puts a device of its own choosing, a
            // display or a network card, unless told not to.
            c.args(["-vga", "none", "-nic", "none"]);
            // A message for each queue, as the contract's machine has:
            // QEMU's own count would leave the second queue without.
            c.args([
                "-device",
                "virtio-serial-pci,addr=1,disable-legacy=on,vectors=4",
                "-chardev",
                &format!("socket,id=ctl,path={}", self.control_socket().display()),
                "-device",
                "virtconsole,chardev=ctl",
            ]);
        }
        if let Some(card) = &self.net {
            use crate::netpeer::Link;
            let netdev = match &card.link {
                Link::User { forward } => {
                    let forward: String = forward.iter().map(|f| f.qemu()).collect();
                    format!("user,id=net0{forward}")
                }
                Link::Switch(socket) => format!(
                    "stream,id=net0,server=off,addr.type=unix,addr.path={}",
                    socket.display()
                ),
                Link::Tap(name) => format!("tap,id=net0,ifname={name},script=no,downscript=no"),
            };
            let mac = card.mac.map(|b| format!("{b:02x}")).join(":");
            c.args([
                "-netdev",
                &netdev,
                "-device",
                &format!("virtio-net-pci,netdev=net0,addr=2,disable-legacy=on,mac={mac}"),
            ]);
        }
        // More options for one run, such as `-trace` of a device.
        if let Ok(extra) = std::env::var("JK_QEMU_ARGS") {
            c.args(extra.split_whitespace());
        }
        c.arg("-append").arg(self.cmdline(&cmdline)?);
        if self.gdb {
            c.args(["-gdb", "tcp:127.0.0.1:1234", "-S"]);
        }
        Ok(c)
    }

    /// Who answers the control channel: the test's host, or a plain one
    /// for a VM that only needs its card configured.
    fn control(&self) -> Option<&Host> {
        self.control.or(
            (self.net.is_some() || !self.mounts.is_empty() || !self.shares.is_empty())
                .then_some(&crate::control::PLAIN),
        )
    }

    /// The mounts as the harness's host tells them on QEMU: the first
    /// volume by the slot of its disk, the next by its label alone, and
    /// so on in turn, so that both ways of naming a disk are used.
    fn mount_messages(&self) -> Vec<jk_core::control::Mount> {
        self.mounts
            .iter()
            .enumerate()
            .map(|(i, (label, path))| jk_core::control::Mount {
                class: jk_core::control::MOUNT_VOLUME,
                read_only: false,
                // Firecracker puts devices in slots of its own choosing.
                slot: if i % 2 == 0 && matches!(self.vmm, Vmm::Qemu | Vmm::Wasm) {
                    DISK_SLOT + 1 + i as u8
                } else {
                    0
                },
                label: label.clone(),
                path: path.clone(),
            })
            // A folder likewise: the first by the slot of its device,
            // the next by its tag.
            .chain(
                self.shares
                    .iter()
                    .enumerate()
                    .map(|(i, share)| jk_core::control::Mount {
                        class: jk_core::control::MOUNT_SHARE,
                        read_only: share.read_only,
                        slot: if i % 2 == 0 { SHARE_SLOT + i as u8 } else { 0 },
                        label: share.tag.clone(),
                        path: share.path.clone(),
                    }),
            )
            .collect()
    }

    /// Where the control channel's socket is: short, because a socket's
    /// path has little room, and this VM's own.
    fn control_socket(&self) -> PathBuf {
        let mut name = format!(
            "jk-{}-{}-{}.ctl",
            std::process::id(),
            self.arch.name(),
            self.number()
        );
        if matches!(self.vmm, Vmm::Firecracker(_)) {
            name.push_str(&format!("_{CONTROL_PORT}"));
        }
        std::env::temp_dir().join(name)
    }

    /// What tells this VM's files from those of another the same harness
    /// runs at the same time: the end of its address.
    fn number(&self) -> u8 {
        self.net.as_ref().map_or(0, |card| card.ip[3])
    }

    /// QEMU's monitor, through which a guest that timed out is asked for
    /// its state.
    fn monitor_socket(&self) -> PathBuf {
        let dir = root().join("target").join("xtask");
        // QEMU makes the socket, not the directory it goes in.
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!(
            "{}-{}-{}-monitor.sock",
            std::process::id(),
            self.arch.name(),
            self.number()
        ))
    }

    /// Asks the guest for a dump of its state with an NMI, which the x86_64
    /// kernel answers with a panic report. Returns whether it was asked.
    #[cfg(unix)]
    fn request_dump(&self) -> bool {
        use std::io::Write;
        if !matches!(self.vmm, Vmm::Qemu) || self.arch != Arch::X86_64 {
            return false;
        }
        std::os::unix::net::UnixStream::connect(self.monitor_socket())
            .and_then(|mut s| s.write_all(b"nmi\n"))
            .is_ok()
    }

    #[cfg(not(unix))]
    fn request_dump(&self) -> bool {
        false
    }

    /// What Spark is told about its user network.
    fn net_file(&self) -> PathBuf {
        root().join("target").join("xtask").join(format!(
            "{}-{}-{}-net.json",
            std::process::id(),
            self.arch.name(),
            self.number()
        ))
    }

    /// Boots the VM and returns when it stops or `timeout` passes. `echo`
    /// receives each console line as it arrives.
    pub fn boot(
        &self,
        timeout: Option<Duration>,
        mut echo: impl FnMut(&str),
    ) -> Result<Outcome, String> {
        let mut command = self.command()?;
        // Before the VMM starts: it connects as it does.
        let mut session = match self.control() {
            Some(host) if !matches!(self.vmm, Vmm::Spark(_)) => Some(Session::listen(
                &self.control_socket(),
                host,
                self.net.as_ref(),
                self.mount_messages(),
            )?),
            _ => None,
        };
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{:?}: {e}", command.get_program()))?;
        let start = Instant::now();
        let (tx, rx) = mpsc::channel::<String>();
        let mut readers = Vec::new();
        let out = child.stdout.take().expect("stdout is piped");
        let err = child.stderr.take().expect("stderr is piped");
        for (prefix, stream) in [
            ("", Box::new(out) as Box<dyn std::io::Read + Send>),
            ("vmm: ", Box::new(err)),
        ] {
            let tx = tx.clone();
            readers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut raw = Vec::new();
                // The console is bytes, not text: a program may print anything.
                while reader.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
                    let line = String::from_utf8_lossy(&raw);
                    if tx
                        .send(format!("{prefix}{}", line.trim_end_matches(['\n', '\r'])))
                        .is_err()
                    {
                        break;
                    }
                    raw.clear();
                }
            }));
        }
        drop(tx);

        let mut timeout = timeout;
        let mut console = Vec::new();
        let mut timed_out = false;
        loop {
            let line = match timeout {
                None => rx.recv().ok(),
                Some(t) => match rx.recv_timeout(t.saturating_sub(start.elapsed())) {
                    Ok(line) => Some(line),
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    Err(mpsc::RecvTimeoutError::Timeout) if !timed_out => {
                        timed_out = true;
                        // A few more seconds for the report of a guest
                        // that hangs: what it was doing is the whole bug.
                        if self.request_dump() {
                            timeout = Some(start.elapsed() + DUMP_WAIT);
                            continue;
                        }
                        None
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                },
            };
            let Some(line) = line else { break };
            if let Some(session) = &mut session {
                session.line(&line);
            }
            echo(&line);
            console.push(line);
        }
        if timed_out {
            // Killing the VMM closes its pipes, which ends the readers.
            let _ = child.kill();
        }
        let status = child
            .wait()
            .map_err(|e| format!("waiting for the VMM: {e}"))?;
        for r in readers {
            let _ = r.join();
        }
        let guest_exit = console
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix("jk: exit ")?.trim().parse().ok());
        // What the VMM was told about its network, or all of its
        // configuration, if it was a file.
        let _ = std::fs::remove_file(self.net_file());
        let _ = std::fs::remove_file(self.monitor_socket());
        let _ = std::fs::remove_file(self.net_file().with_extension("fc.json"));
        Ok(Outcome {
            console,
            heard: session.map(Session::finish).unwrap_or_default(),
            guest_exit,
            qemu_exit: if timed_out { None } else { status.code() },
            timed_out,
            elapsed: start.elapsed(),
        })
    }
}

/// The path of a program given by name or by path, built if it is one of
/// the test programs.
fn resolve_program(arch: Arch, name: &str) -> Result<PathBuf, String> {
    if PROGRAMS.iter().any(|(n, _)| *n == name) {
        return build_program(arch, name)?
            .ok_or_else(|| format!("{name} needs a cross compiler that is not installed"));
    }
    let path = PathBuf::from(name);
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("{name}: not a test program and not a file"))
    }
}

/// `cargo xtask run`.
pub fn run_command(o: &Options) -> Result<u8, String> {
    let [arch] = o.archs[..] else {
        return Err("run takes one architecture".into());
    };
    let Some((program, args)) = o.rest.split_first() else {
        return Err("run needs a program".into());
    };
    let kernel = build_kernel(arch, o.release)?;
    // `image` alone is what the image's manifest says, arguments and all.
    let whole = program == "image";
    if whole && (o.disks.is_empty() || !args.is_empty()) {
        return Err("image runs what the root disk says: --disk, and no arguments".into());
    }
    // `image:/PATH` is a program of the root disk, loaded from there by
    // the kernel; anything else is brought from the host.
    let in_image = program
        .strip_prefix("image:")
        .filter(|p| p.starts_with('/'));
    if in_image.is_some() && o.disks.is_empty() {
        return Err("a program of the image needs the image: --disk".into());
    }
    let payload = match in_image {
        Some(_) => None,
        None if whole => None,
        None => Some(resolve_program(arch, program)?),
    };
    let vmm = Vmm::choose(o.vmm, arch, !o.disks.is_empty())?;
    let name = match in_image {
        Some(path) => path.to_string(),
        None => Path::new(program)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let mut argv = if whole { Vec::new() } else { vec![name] };
    argv.extend(args.iter().cloned());
    let vm = Vm {
        arch,
        vmm: &vmm,
        kernel: &kernel,
        payload: payload.as_deref(),
        disks: &o.disks,
        log_writes: None,
        fault: "",
        net: o.card()?,
        smp: o.smp,
        mem_mib: o.mem_mib,
        append: &o.append,
        args: &argv,
        gdb: o.gdb,
        control: None,
        mounts: &o.mounts,
        shares: &o.shares,
    };
    if o.gdb {
        eprintln!("xtask: the VM waits for a debugger. In another terminal:");
        eprintln!("  lldb {} -o 'gdb-remote 127.0.0.1:1234'", kernel.display());
        eprintln!(
            "  gdb {} -ex 'target remote 127.0.0.1:1234'",
            kernel.display()
        );
    }
    // The symbol table is read only if a backtrace shows up.
    let mut symbols: Option<Result<Symbols, String>> = None;
    let timeout = (o.timeout_secs > 0).then(|| Duration::from_secs(o.timeout_secs));
    let outcome = vm.boot(timeout, |line| {
        if line.trim_start().starts_with("at 0x")
            && let Ok(s) = symbols.get_or_insert_with(|| Symbols::load(&kernel))
        {
            println!("{}", s.annotate(line));
            return;
        }
        println!("{line}");
    })?;
    if outcome.timed_out {
        return Err(format!("stopped after {} s", o.timeout_secs));
    }
    match outcome.guest_exit {
        Some(code) => Ok((code & 0xff) as u8),
        None => Err(format!(
            "the VM stopped without an exit status (QEMU: {:?})",
            outcome.qemu_exit
        )),
    }
}

/// `cargo xtask nbench [SCALE]`: two VMs on a switch of the harness, one
/// serving and one running the network benchmark against it.
pub fn nbench_command(o: &Options) -> Result<u8, String> {
    use crate::netpeer::{Card, Switch};
    let &[arch] = o.archs.as_slice() else {
        return Err("nbench takes one --arch".into());
    };
    let scale = o.rest.first().map_or("100", String::as_str).to_string();
    let kernel = build_kernel(arch, o.release)?;
    let payload = resolve_program(arch, "nbench")?;
    let vmm = Vmm::choose(o.vmm, arch, false)?;
    let socket = std::env::temp_dir().join(format!("jk-{}.sw", std::process::id()));
    // On Spark, the network Jerboa gives VMs on macOS: whole TSO frames
    // and jumbo frames between them.
    let jumbo = matches!(vmm, Vmm::Spark(_));
    let _switch = if jumbo {
        Switch::start_large(&socket)?
    } else {
        Switch::start(&socket)?
    };
    let serve: Vec<String> = ["nbench", "serve", "7000"].map(String::from).to_vec();
    let call: Vec<String> = ["nbench", "client", "10.0.3.1", "7000", &scale, "quit"]
        .map(String::from)
        .to_vec();
    let vm = |n: u8, args| Vm {
        arch,
        vmm: &vmm,
        kernel: &kernel,
        payload: Some(&payload),
        disks: &[],
        log_writes: None,
        fault: "",
        net: Some(if jumbo {
            Card::on_jumbo_switch(&socket, n)
        } else {
            Card::on_switch(&socket, n)
        }),
        smp: o.smp,
        mem_mib: o.mem_mib,
        append: &o.append,
        args,
        gdb: false,
        control: None,
        mounts: &[],
        shares: &[],
    };
    let (server, client) = (vm(1, &serve), vm(2, &call));
    let timeout = Some(Duration::from_secs(if o.timeout_secs > 0 {
        o.timeout_secs
    } else {
        600
    }));
    let (served, called) = std::thread::scope(|scope| {
        let served = scope.spawn(|| server.boot(timeout, |_| {}));
        let called = client.boot(timeout, |line| println!("{line}"));
        (served.join().expect("the server's thread"), called)
    });
    let (served, called) = (served?, called?);
    if called.guest_exit != Some(0) || served.guest_exit != Some(0) {
        for line in &served.console {
            println!("server: {line}");
        }
        return Err(format!(
            "the client ended with {:?} and the server with {:?}",
            called.guest_exit, served.guest_exit
        ));
    }
    Ok(0)
}

/// Whether QEMU for `arch` has the balloon the contract's machine needs:
/// with free page reporting and the `vectors` property. QEMU 8.2 (Ubuntu
/// 24.04) has no `vectors` and refuses to start when it is given; without
/// it the device has no MSI-X, which the kernel's drivers use. Asked once.
pub fn balloon(arch: Arch) -> bool {
    use std::sync::OnceLock;
    static ANSWERS: [OnceLock<bool>; 2] = [OnceLock::new(), OnceLock::new()];
    let i = match arch {
        Arch::Aarch64 => 0,
        Arch::X86_64 => 1,
    };
    *ANSWERS[i].get_or_init(|| {
        Command::new(format!("qemu-system-{}", arch.name()))
            .args(["-device", "virtio-balloon-pci,help"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| balloon_help_fits(&String::from_utf8_lossy(&o.stdout)))
    })
}

/// Whether `help`, what `-device virtio-balloon-pci,help` prints, lists
/// both properties the machine sets.
fn balloon_help_fits(help: &str) -> bool {
    let has = |name: &str| {
        help.lines()
            .any(|l| l.trim_start().starts_with(&format!("{name}=")))
    };
    has("free-page-reporting") && has("vectors")
}

/// Writes `contents` at `path`, making its directory first: a tree copied
/// without `target/` (into a test host, say) has none.
fn write_creating(path: &Path, contents: &str) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    std::fs::write(path, contents).map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_balloon_without_vectors_is_not_used() {
        let new = "virtio-balloon-pci options:\n  free-page-reporting=<bool> - on/off (default: off)\n  vectors=<uint32>       -  (default: 4294967295)\n";
        assert!(balloon_help_fits(new));
        // QEMU 8.2.
        let old =
            "virtio-balloon-pci options:\n  free-page-reporting=<bool> - on/off (default: false)\n";
        assert!(!balloon_help_fits(old));
        assert!(!balloon_help_fits(""));
    }

    #[test]
    fn a_file_is_written_where_its_directory_does_not_exist_yet() {
        let dir = std::env::temp_dir().join(format!("xtask-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir
            .join("target")
            .join("xtask")
            .join("1-x86_64-15-net.json");
        write_creating(&path, "{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_payload_is_placed_inside_the_memory_of_the_vm() {
        // The usual place whenever it fits.
        assert_eq!(arm_payload_addr(256, 1 << 20), Ok(ARM_PAYLOAD_ADDR));
        // A VM that ends before it: lower, whole, and clear of the kernel.
        for mem in [24u32, 64, 128, 129] {
            let size = 3 << 20;
            let at = arm_payload_addr(mem, size).unwrap();
            assert!(at >= ARM_RAM_BASE + ARM_PAYLOAD_FLOOR, "{mem}: {at:#x}");
            assert!(
                at + size <= ARM_RAM_BASE + (u64::from(mem) << 20),
                "{mem}: {at:#x}"
            );
        }
        // One that cannot hold it says so instead of booting without it.
        assert!(arm_payload_addr(16, 8 << 20).is_err());
        assert!(arm_payload_addr(64, 80 << 20).is_err());
    }
}
