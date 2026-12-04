//! Starting a VM under QEMU and reading its console.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::symbols::Symbols;
use crate::{Arch, Options, PROGRAMS, build_kernel, build_program};

/// Where the test payload is placed in guest memory on ARM64. QEMU loads no
/// initial RAM disk for an ELF kernel there, so the generic loader device
/// puts the file at this address and the kernel is told on its command line.
const ARM_PAYLOAD_ADDR: u64 = 0x4800_0000;

pub struct Vm<'a> {
    pub arch: Arch,
    pub kernel: &'a Path,
    pub payload: &'a Path,
    pub smp: u32,
    pub mem_mib: u32,
    /// Kernel options, before the program's arguments.
    pub append: &'a str,
    pub args: &'a [String],
    pub gdb: bool,
}

/// What a VM did.
pub struct Outcome {
    /// The console, line by line.
    pub console: Vec<String>,
    /// The program's exit status as the kernel reported it on the console.
    pub guest_exit: Option<i32>,
    /// QEMU's own exit status; `None` when it was killed.
    pub qemu_exit: Option<i32>,
    pub timed_out: bool,
    pub elapsed: Duration,
}

/// Whether the host can run `arch` guests with hardware virtualization.
fn accelerated(arch: Arch) -> bool {
    arch == Arch::host() && (cfg!(target_os = "macos") || Path::new("/dev/kvm").exists())
}

impl Vm<'_> {
    pub fn command(&self) -> Result<Command, String> {
        let size = std::fs::metadata(self.payload)
            .map_err(|e| format!("{}: {e}", self.payload.display()))?
            .len();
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
                c.args(["-machine", "virt,gic-version=3"]);
                c.args([
                    "-device",
                    &format!(
                        "loader,file={},addr={ARM_PAYLOAD_ADDR:#x},force-raw=on",
                        self.payload.display()
                    ),
                ]);
                cmdline.push_str(&format!("payload={ARM_PAYLOAD_ADDR:#x},{size} "));
            }
            Arch::X86_64 => {
                c.args(["-machine", "q35"]);
                // The program's exit status reaches QEMU's through this port.
                c.args(["-device", "isa-debug-exit,iobase=0x501,iosize=1"]);
                c.arg("-initrd").arg(self.payload);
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
            "none",
            "-no-reboot",
        ]);
        c.arg("-kernel").arg(self.kernel);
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
        c.arg("-append").arg(cmdline.trim());
        if self.gdb {
            c.args(["-gdb", "tcp:127.0.0.1:1234", "-S"]);
        }
        Ok(c)
    }

    /// Boots the VM and returns when it stops or `timeout` passes. `echo`
    /// receives each console line as it arrives.
    pub fn boot(
        &self,
        timeout: Option<Duration>,
        mut echo: impl FnMut(&str),
    ) -> Result<Outcome, String> {
        let mut command = self.command()?;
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
            ("qemu: ", Box::new(err)),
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

        let mut console = Vec::new();
        let mut timed_out = false;
        loop {
            let line = match timeout {
                None => rx.recv().ok(),
                Some(t) => match rx.recv_timeout(t.saturating_sub(start.elapsed())) {
                    Ok(line) => Some(line),
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        timed_out = true;
                        None
                    }
                },
            };
            let Some(line) = line else { break };
            echo(&line);
            console.push(line);
        }
        if timed_out {
            // Killing QEMU closes its pipes, which ends the readers.
            let _ = child.kill();
        }
        let status = child.wait().map_err(|e| format!("waiting for QEMU: {e}"))?;
        for r in readers {
            let _ = r.join();
        }
        let guest_exit = console
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix("jk: exit ")?.trim().parse().ok());
        Ok(Outcome {
            console,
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
    let payload = resolve_program(arch, program)?;
    let name = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut argv = vec![name];
    argv.extend(args.iter().cloned());
    let vm = Vm {
        arch,
        kernel: &kernel,
        payload: &payload,
        smp: o.smp,
        mem_mib: o.mem_mib,
        append: &o.append,
        args: &argv,
        gdb: o.gdb,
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
        if line.trim_start().starts_with("at 0x") {
            if let Ok(s) = symbols.get_or_insert_with(|| Symbols::load(&kernel)) {
                println!("{}", s.annotate(line));
                return;
            }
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
