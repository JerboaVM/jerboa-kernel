//! `cargo xtask`: builds the kernel and its test programs, runs them under
//! QEMU and checks what they print.
//!
//! QEMU is the reference hardware until the Jerboa VMM boots guests. The
//! machines started here are the ones of the VMM contract (`../contract`):
//! `virt` with GICv3 on ARM64, `q35` booted through PVH on x86_64.

mod boot;
mod control;
mod netpeer;
mod powercut;
mod qemu;
mod suite;
mod symbols;
mod syscalls;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// A guest architecture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    Aarch64,
    X86_64,
}

impl Arch {
    pub const ALL: [Arch; 2] = [Arch::Aarch64, Arch::X86_64];

    pub fn name(self) -> &'static str {
        match self {
            Arch::Aarch64 => "aarch64",
            Arch::X86_64 => "x86_64",
        }
    }

    fn parse(s: &str) -> Result<Vec<Arch>, String> {
        match s {
            "aarch64" | "arm64" => Ok(vec![Arch::Aarch64]),
            "x86_64" | "amd64" => Ok(vec![Arch::X86_64]),
            "all" => Ok(Arch::ALL.to_vec()),
            _ => Err(format!(
                "unknown architecture {s:?}: aarch64, x86_64 or all"
            )),
        }
    }

    /// The architecture of the machine running this command.
    pub fn host() -> Arch {
        if cfg!(target_arch = "x86_64") {
            Arch::X86_64
        } else {
            Arch::Aarch64
        }
    }

    /// The target the kernel is built for.
    pub fn kernel_target(self) -> &'static str {
        match self {
            Arch::Aarch64 => "aarch64-unknown-none-softfloat",
            Arch::X86_64 => "x86_64-unknown-none",
        }
    }
}

/// How a test program is built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Rust without a C library, raw system calls.
    Raw,
    /// Rust `std` on musl, statically linked.
    Musl,
    /// C on glibc, statically linked, from `user/c/NAME.c`. Built only
    /// when the cross compiler is installed.
    Glibc,
    /// C on glibc, linked against the shared library, from
    /// `user/c/NAME.c`: it needs the dynamic loader and the libraries in
    /// its image ([`dynamic_libraries`]).
    GlibcShared,
    /// Go, statically linked without cgo, from `user/go/NAME`. Built only
    /// when the Go toolchain is installed.
    Go,
}

/// The test programs of `user/`.
pub const PROGRAMS: &[(&str, Kind)] = &[
    ("hello-raw", Kind::Raw),
    ("raw-bss", Kind::Raw),
    ("hello-std", Kind::Musl),
    ("threads", Kind::Musl),
    ("signals", Kind::Musl),
    ("events", Kind::Musl),
    ("conform", Kind::Musl),
    ("bench", Kind::Musl),
    ("files", Kind::Musl),
    ("churn", Kind::Musl),
    ("fbench", Kind::Musl),
    ("powercut", Kind::Musl),
    ("large", Kind::Musl),
    ("pressure", Kind::Musl),
    ("ctl", Kind::Musl),
    ("net", Kind::Musl),
    ("usock", Kind::Musl),
    ("nbench", Kind::Musl),
    ("mounts", Kind::Musl),
    ("shares", Kind::Musl),
    ("cached", Kind::Musl),
    ("history", Kind::Musl),
    ("forks", Kind::Musl),
    ("shmem", Kind::Musl),
    ("locks", Kind::Musl),
    ("honest", Kind::Musl),
    ("reclaim", Kind::Musl),
    ("hello-glibc", Kind::Glibc),
    ("threads-glibc", Kind::Glibc),
    ("dynamic", Kind::GlibcShared),
    ("go-hello", Kind::Go),
];

pub struct Options {
    pub archs: Vec<Arch>,
    pub release: bool,
    pub smp: u32,
    pub mem_mib: u32,
    pub gdb: bool,
    pub append: String,
    pub filter: Option<String>,
    pub check: bool,
    /// `test`: a test that cannot run here (a compiler, a library or a
    /// VMM missing) fails instead of being skipped. Skips that come from
    /// what a VMM is (Firecracker has no user network) stay skips.
    pub strict: bool,
    pub timeout_secs: u64,
    /// The VMM asked for; `None` picks QEMU unless the VM needs what only
    /// Spark has.
    pub vmm: Option<qemu::VmmKind>,
    /// Disk images, the root disk first.
    pub disks: Vec<PathBuf>,
    /// Volumes to mount, as `(label, path in the guest)`: the first is
    /// the disk after the root disk, and so on (`run`).
    pub mounts: Vec<(String, String)>,
    pub shares: Vec<qemu::Share>,
    /// Give the VM a network card on the VMM's user network (`run`).
    pub net: bool,
    /// Give it one on a tap device instead: `IFNAME,ADDR/PREFIX[,GATEWAY]`.
    pub net_tap: Option<String>,
    /// A port of the host's loopback that leads to a port of the guest.
    pub forward: Vec<netpeer::Forward>,
    pub rest: Vec<String>,
}

impl Options {
    /// The card `run` gives its VM, if any.
    pub fn card(&self) -> Result<Option<netpeer::Card>, String> {
        match &self.net_tap {
            Some(spec) => netpeer::Card::on_tap(spec).map(Some),
            None => Ok((self.net || !self.forward.is_empty())
                .then(|| netpeer::Card::user(self.forward.clone()))),
        }
    }
}

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask is inside the workspace")
        .to_path_buf()
}

/// The directory of LLVM tools that comes with the toolchain.
pub fn llvm_tool(name: &str) -> Result<PathBuf, String> {
    let out = Command::new("rustc")
        .arg("--print")
        .arg("sysroot")
        .output()
        .map_err(|e| format!("rustc: {e}"))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let rustlib = sysroot.join("lib/rustlib");
    for entry in std::fs::read_dir(&rustlib)
        .map_err(|e| format!("{}: {e}", rustlib.display()))?
        .flatten()
    {
        let tool = entry.path().join("bin").join(name);
        if tool.exists() {
            return Ok(tool);
        }
    }
    Err(format!(
        "{name} not found: install it with `rustup component add llvm-tools`"
    ))
}

fn profile(release: bool) -> &'static str {
    if release { "release" } else { "debug" }
}

pub fn kernel_path(arch: Arch, release: bool) -> PathBuf {
    root()
        .join("target")
        .join(arch.kernel_target())
        .join(profile(release))
        .join("jkernel")
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{:?} failed: {status}", cmd.get_program()))
    }
}

fn cargo(dir: &Path) -> Command {
    let mut c = Command::new("cargo");
    // The flags cargo set for building xtask itself must not reach a build
    // for another target.
    c.current_dir(dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    c
}

pub fn build_kernel(arch: Arch, release: bool) -> Result<PathBuf, String> {
    let mut c = cargo(&root());
    c.args(["build", "-p", "jk-image", "--target", arch.kernel_target()]);
    if release {
        c.arg("--release");
    }
    run(&mut c)?;
    let boot = boot::boot_path(arch, release);
    boot::make(arch, &kernel_path(arch, release), &boot)?;
    Ok(boot)
}

/// The kernel as a WebAssembly module, always optimized. It runs ARM64
/// programs, on an emulated processor (`wasm/README.md`).
pub fn build_wasm_kernel() -> Result<PathBuf, String> {
    let mut c = Command::new("sh");
    c.arg(root().join("wasm/build.sh"))
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        // Set by rustup for this toolchain's children; the script picks its own.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        .env_remove("RUSTDOC")
        .env_remove("CARGO");
    run(&mut c)?;
    Ok(root().join("target/wasm64-unknown-unknown/release/jkernel.wasm"))
}

/// The C cross compiler for static glibc programs, if it is installed.
fn glibc_cc(arch: Arch) -> Option<String> {
    let cc = format!("{}-linux-gnu-gcc", arch.name());
    Command::new(&cc)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| cc)
}

/// Whether `name` is a program that needs the shared C library in its
/// image.
pub fn is_dynamic(name: &str) -> bool {
    PROGRAMS
        .iter()
        .any(|(n, k)| *n == name && *k == Kind::GlibcShared)
}

/// The dynamic loader and the libraries a program linked against the
/// shared C library needs, as `(path in the image, file on the host)`:
/// the cross compiler's own.
pub fn dynamic_libraries(arch: Arch) -> Result<Vec<(String, PathBuf)>, String> {
    let cc = glibc_cc(arch).ok_or("no cross compiler")?;
    let out = Command::new(&cc)
        .arg("-print-sysroot")
        .output()
        .map_err(|e| format!("{cc}: {e}"))?;
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // A distribution's compilers print no sysroot: the native one uses the
    // host's root and a cross one its /usr/<triple>, both with the
    // libraries possibly under lib/<triple> (Debian's multiarch).
    let triple = format!("{}-linux-gnu", arch.name());
    let sysroot = match printed.as_str() {
        "" | "/" if arch == Arch::host() && cfg!(target_os = "linux") => PathBuf::from("/"),
        "" | "/" => PathBuf::from("/usr").join(&triple),
        p => PathBuf::from(p),
    };
    let loader = match arch {
        Arch::Aarch64 => "lib/ld-linux-aarch64.so.1",
        Arch::X86_64 => "lib64/ld-linux-x86-64.so.2",
    };
    let mut found = Vec::new();
    for name in [
        loader,
        "lib/libc.so.6",
        "lib/libm.so.6",
        "lib/libdl.so.2",
        "lib/libpthread.so.0",
    ] {
        // Links in the sysroot; the files themselves in the image.
        let file = name.rsplit('/').next().unwrap_or(name);
        let Some(host) = [
            name.to_string(),
            name.replacen("lib/", "lib64/", 1),
            format!("lib/{triple}/{file}"),
            format!("usr/lib/{triple}/{file}"),
        ]
        .iter()
        .map(|n| sysroot.join(n))
        .find(|p| p.exists()) else {
            // Newer C libraries have these inside libc.
            if name == loader || name == "lib/libc.so.6" {
                return Err(format!("{}: no {name}", sysroot.display()));
            }
            continue;
        };
        found.push((name.to_string(), host));
    }
    Ok(found)
}

/// Builds a test program and returns its path, or `None` when the tool it
/// needs is not installed.
pub fn build_program(arch: Arch, name: &str) -> Result<Option<PathBuf>, String> {
    let user = root().join("user");
    let kind = PROGRAMS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, k)| *k)
        .ok_or_else(|| {
            let names: Vec<&str> = PROGRAMS.iter().map(|(n, _)| *n).collect();
            format!("unknown program {name:?}: one of {}", names.join(", "))
        })?;
    let target = match kind {
        Kind::Raw => arch.kernel_target().to_string(),
        Kind::Musl => format!("{}-unknown-linux-musl", arch.name()),
        Kind::Glibc | Kind::GlibcShared => {
            let Some(cc) = glibc_cc(arch) else {
                return Ok(None);
            };
            let dir = user
                .join("target")
                .join(format!("{}-linux-gnu", arch.name()));
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let out = dir.join(name);
            let mut cc = Command::new(cc);
            if kind == Kind::Glibc {
                cc.arg("-static");
            }
            cc.args(["-O1", "-Wall", "-Werror", "-pthread", "-o"])
                .arg(&out)
                .arg(user.join("c").join(format!("{name}.c")));
            if kind == Kind::GlibcShared {
                cc.arg("-ldl");
            }
            run(&mut cc)?;
            return Ok(Some(out));
        }
        Kind::Go => {
            if !Command::new("go")
                .arg("version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return Ok(None);
            }
            let goarch = match arch {
                Arch::Aarch64 => "arm64",
                Arch::X86_64 => "amd64",
            };
            let out = user.join("target").join(format!("go-{goarch}")).join(name);
            let dir = user.join("go").join(name.trim_start_matches("go-"));
            let mut go = Command::new("go");
            go.current_dir(&dir)
                .env("GOOS", "linux")
                .env("GOARCH", goarch)
                .env("CGO_ENABLED", "0");
            go.args(["build", "-trimpath", "-o"]).arg(&out).arg(".");
            run(&mut go)?;
            return Ok(Some(out));
        }
    };
    run(cargo(&user).args(["build", "-p", name, "--target", &target]))?;
    Ok(Some(
        user.join("target").join(target).join("debug").join(name),
    ))
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        archs: vec![Arch::host()],
        release: false,
        smp: 4,
        mem_mib: 256,
        gdb: false,
        append: String::new(),
        filter: None,
        check: false,
        strict: false,
        timeout_secs: 0,
        vmm: None,
        disks: Vec::new(),
        mounts: Vec::new(),
        shares: Vec::new(),
        net: false,
        net_tap: None,
        forward: Vec::new(),
        rest: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match a.as_str() {
            "--arch" => o.archs = Arch::parse(&value("--arch")?)?,
            "--release" => o.release = true,
            "--smp" => o.smp = value("--smp")?.parse().map_err(|e| format!("--smp: {e}"))?,
            "--mem" => o.mem_mib = value("--mem")?.parse().map_err(|e| format!("--mem: {e}"))?,
            "--gdb" => o.gdb = true,
            "--net" => o.net = true,
            "--net-tap" => o.net_tap = Some(value("--net-tap")?),
            "--forward" => {
                o.forward
                    .push(netpeer::Forward::parse(&value("--forward")?)?);
            }
            "--append" => o.append = value("--append")?,
            "--filter" => o.filter = Some(value("--filter")?),
            "--timeout" => {
                o.timeout_secs = value("--timeout")?
                    .parse()
                    .map_err(|e| format!("--timeout: {e}"))?
            }
            "--check" => o.check = true,
            "--strict" => o.strict = true,
            "--vmm" => {
                o.vmm = Some(match value("--vmm")?.as_str() {
                    "qemu" => qemu::VmmKind::Qemu,
                    "spark" => qemu::VmmKind::Spark,
                    "firecracker" => qemu::VmmKind::Firecracker,
                    "wasm" => qemu::VmmKind::Wasm,
                    other => {
                        return Err(format!(
                            "--vmm: {other:?} is not qemu, spark, firecracker or wasm"
                        ));
                    }
                })
            }
            "--disk" => o.disks.push(PathBuf::from(value("--disk")?)),
            "--mount" => {
                let spec = value("--mount")?;
                let (label, path) = spec
                    .split_once(':')
                    .filter(|(_, path)| path.starts_with('/'))
                    .ok_or("--mount: expected LABEL:/PATH")?;
                o.mounts.push((label.to_string(), path.to_string()));
            }
            "--share" => {
                let spec = value("--share")?;
                let (spec, read_only) = match spec.strip_suffix(",ro") {
                    Some(spec) => (spec, true),
                    None => (spec.as_str(), false),
                };
                let (host, path) = spec
                    .rsplit_once(':')
                    .filter(|(_, path)| path.starts_with('/'))
                    .ok_or("--share: expected HOSTDIR:/PATH[,ro]")?;
                o.shares.push(qemu::Share {
                    tag: format!("share{}", o.shares.len()),
                    host: PathBuf::from(host),
                    path: path.to_string(),
                    read_only,
                });
            }
            "--" => {
                o.rest.extend(it.by_ref().cloned());
            }
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => o.rest.push(a.clone()),
        }
    }
    Ok(o)
}

const USAGE: &str = "\
cargo xtask <command> [options]

  build      build the kernel and the test programs
  programs   build every test program and copy it to DIR/ARCH/NAME: programs DIR
  run        boot a program: run [options] PROGRAM [-- ARGUMENTS]
             PROGRAM is a test program's name, the path of a static ELF
             on this machine, image:/PATH for one of the root disk, or
             image for what the root disk's manifest says
  test       run the test suite under QEMU
  nbench     boot two VMs on a switch, one serving and one running the
             network benchmark against it: nbench [SCALE]
  switch     be the switch of the network tests on a socket, for VMs
             started by hand: switch SOCKET
  powercut   run a workload under QEMU with every write recorded, and check
             every disk a power cut could have left: powercut [STEPS [SEED]]
  syscalls   write docs/SYSCALLS.md from the kernel's table (--check: verify)
  symbolize  read a console log on standard input, name the kernel addresses
  profile    read the console of a run with `profile=HZ`, print the time by function

  --arch aarch64|x86_64|all   guest architecture (default: the host's; test: all)
  --release                   optimized kernel
  --smp N  --mem MiB          virtual CPUs (4) and memory (256)
  --append 'OPTIONS'          kernel options: trace=sched,syscall,mm,irq,proc,all,echo
                              env.KEY=VALUE  dump
  --vmm qemu|spark|firecracker|wasm
                              the VMM. Default: QEMU, except for ARM64 VMs with
                              disks, which need Spark (QEMU's ARM64 machine has
                              no message-signalled interrupts under HVF). Spark
                              is ../spark/target/{release,debug}/spark or $JK_SPARK.
                              firecracker: x86_64 on Linux with KVM, version 1.13
                              or later; $JK_FIRECRACKER or firecracker on the path
                              wasm: test only; the kernel as WebAssembly under
                              Node 24, with ARM64 programs (wasm/README.md)
                              qemu, ARM64: JK_GIC=2 gives the guest a GICv2, as
                              Spark does on a GIC-400 host (emulated on a Mac)
  --disk IMAGE                run: attach a disk image (repeatable; first is root)
  --mount LABEL:/PATH         run: mount a volume there (repeatable; the first is
                              the disk after the root disk, and LABEL the label
                              of its file system)
  --gdb                       run: wait for a debugger on localhost:1234
  --net                       run: give the VM a network card on the VMM's user
                              network (the guest is 10.0.2.15, the host 10.0.2.2)
  --forward HOST:GUEST[/udp]  run: --net, and a port of the host's loopback that
                              leads to a port of the guest; repeated for more
  --net-tap IF,ADDR/N[,GW]    run: give it one on a tap device that exists (QEMU)
  --timeout SECONDS           run: stop the VM after this long
  --filter TEXT               test: only the tests whose name contains TEXT
  --strict                    test: a test this machine cannot run (missing
                              compiler, library or VMM) fails, not skipped;
                              build: a program that cannot be built fails";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = parse(rest).and_then(|mut o| match command.as_str() {
        "build" => {
            for &arch in &o.archs {
                build_kernel(arch, o.release)?;
                for (name, _) in PROGRAMS {
                    if build_program(arch, name)?.is_none() {
                        let why = format!(
                            "{name} ({}): not built, its compiler is not installed",
                            arch.name()
                        );
                        if o.strict {
                            return Err(why);
                        }
                        eprintln!("{why}");
                    }
                }
            }
            Ok(0)
        }
        "programs" => {
            // Every test program, built and copied under DIR/ARCH by
            // name: what a release ships for other VMMs' tests.
            let dir = PathBuf::from(o.rest.first().ok_or("programs needs a directory")?);
            for &arch in &o.archs {
                let to = dir.join(arch.name());
                std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
                for (name, _) in PROGRAMS {
                    let built = build_program(arch, name)?.ok_or_else(|| {
                        format!("{name} ({}): its compiler is not installed", arch.name())
                    })?;
                    std::fs::copy(&built, to.join(name))
                        .map_err(|e| format!("{}: {e}", built.display()))?;
                }
                println!("{}: {} programs", to.display(), PROGRAMS.len());
            }
            Ok(0)
        }
        "run" => qemu::run_command(&o),
        "test" => {
            if !rest.iter().any(|a| a == "--arch") {
                o.archs = match o.vmm {
                    Some(qemu::VmmKind::Wasm) => vec![Arch::Aarch64],
                    _ => Arch::ALL.to_vec(),
                };
            }
            suite::run(&o)
        }
        "nbench" => qemu::nbench_command(&o),
        "switch" => {
            // For VMs started by hand, such as another kernel's: the
            // switch of the tests, until it is killed.
            let path = o
                .rest
                .first()
                .ok_or("switch needs the path of its socket")?;
            let _switch = netpeer::Switch::start(Path::new(path))?;
            eprintln!("xtask: a switch on {path}");
            loop {
                std::thread::park();
            }
        }
        "powercut" => powercut::run(&o),
        "syscalls" => syscalls::run(o.check),
        "symbolize" => symbols::filter_stdin(&o),
        "profile" => symbols::profile_stdin(&o),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(0)
        }
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    });
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::from(2)
        }
    }
}
