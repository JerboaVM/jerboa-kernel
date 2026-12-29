//! A program for `wasm32-wasip1`: the standard library over the kernel's
//! WASI, and Linux system calls by number for what WASI lacks. Needs a
//! root disk it can write to. An argument asks for one way to end.

#[cfg(not(target_os = "wasi"))]
fn main() {
    eprintln!("this program is for wasm32-wasip1");
    std::process::exit(2);
}

#[cfg(target_os = "wasi")]
fn main() {
    wasi::main()
}

#[cfg(target_os = "wasi")]
mod wasi {
    use std::fs::{self, File, OpenOptions};
    use std::io::{ErrorKind, IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    #[link(wasm_import_module = "jerboa")]
    unsafe extern "C" {
        fn syscall(nr: u32, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64;
    }

    fn sys(nr: u32, args: &[u64]) -> i64 {
        let a = |i: usize| args.get(i).copied().unwrap_or(0);
        unsafe { syscall(nr, a(0), a(1), a(2), a(3), a(4), a(5)) }
    }

    static CHECKS: AtomicUsize = AtomicUsize::new(0);
    static FAILED: AtomicUsize = AtomicUsize::new(0);

    fn check(what: &str, ok: bool) {
        CHECKS.fetch_add(1, Ordering::Relaxed);
        if ok {
            println!("ok: {what}");
        } else {
            FAILED.fetch_add(1, Ordering::Relaxed);
            println!("FAIL: {what} ({})", std::io::Error::last_os_error());
        }
    }

    #[allow(unconditional_recursion)]
    fn deep(n: u64) -> u64 {
        std::hint::black_box([n; 4]).iter().sum::<u64>() + deep(n + 1)
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("exit") => std::process::exit(42),
            Some("panic") => panic!("asked to"),
            Some("bounds") => {
                let p = std::hint::black_box(0xffff_fff0u32) as *const u8;
                println!("{}", unsafe { p.read_volatile() });
            }
            Some("stack") => println!("{}", deep(1)),
            Some("kill") => {
                let me = sys(172, &[]) as u64;
                sys(129, &[me, 15]);
                println!("still here");
            }
            Some("grow") => {
                // Until it is refused, which must not be the end.
                let mut held = Vec::new();
                loop {
                    let mut v: Vec<u8> = Vec::new();
                    if v.try_reserve_exact(16 << 20).is_err() {
                        break;
                    }
                    v.resize(16 << 20, 1);
                    held.push(v);
                }
                println!("{} MiB", held.len() * 16);
            }
            Some("bench") => bench(),
            _ => checks(&args),
        }
    }

    /// The kernel paths of the `bench` program, from this side.
    fn bench() {
        fn time(name: &str, ops: u32, mut op: impl FnMut()) {
            let mut times: Vec<f64> = (0..8)
                .map(|_| {
                    let t = Instant::now();
                    (0..ops).for_each(|_| op());
                    t.elapsed().as_nanos() as f64 / f64::from(ops)
                })
                .collect();
            times.remove(0);
            times.sort_by(f64::total_cmp);
            println!("bench: {name:28} {:10.1} ns/op", times[3]);
        }
        time("system call (getppid)", 1_000_000, || {
            sys(173, &[]);
        });
        time("clock (WASI)", 1_000_000, || {
            std::hint::black_box(Instant::now());
        });
        let mut fds = [0u32; 2];
        sys(59, &[fds.as_mut_ptr() as u64, 0]);
        let mut buf = [7u8; 4096];
        let at = buf.as_mut_ptr() as u64;
        time("pipe write + read, 4 KiB", 200_000, || {
            sys(64, &[fds[1].into(), at, 4096]);
            sys(63, &[fds[0].into(), at, 4096]);
        });
    }

    fn checks(args: &[String]) {
        check(
            "arguments",
            args.len() == 3 && args[1..] == ["one", "dosñ"].map(String::from),
        );
        check(
            "environment",
            std::env::var("GREETING").as_deref() == Ok("hola"),
        );
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        check(
            "the wall clock is in this century",
            wall.as_secs() > 1_700_000_000,
        );
        let t = Instant::now();
        std::thread::sleep(Duration::from_millis(30));
        let slept = t.elapsed();
        check(
            "sleep",
            slept >= Duration::from_millis(30) && slept < Duration::from_millis(500),
        );
        let (mut a, mut b) = ([0u8; 600], [0u8; 600]);
        File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut a)
            .unwrap();
        File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut b)
            .unwrap();
        check("random numbers", a != b && a.iter().any(|x| *x != a[0]));
        let maps = std::collections::HashMap::from([(1, 2)]);
        check("hash maps, seeded", maps[&1] == 2);
        files();
        directories();
        sockets();
        check(
            "a second thread is refused",
            std::thread::Builder::new().spawn(|| ()).is_err(),
        );
        check(
            "mmap by number is refused",
            sys(222, &[0, 4096, 3, 0x22, u64::MAX, 0]) == -38,
        );
        let (checks, failed) = (
            CHECKS.load(Ordering::Relaxed),
            FAILED.load(Ordering::Relaxed),
        );
        println!("wasi: {checks} checks, {failed} failed");
        std::process::exit(i32::from(failed != 0));
    }

    fn files() {
        let _ = fs::remove_dir_all("/tmp/w");
        fs::create_dir_all("/tmp/w/deep/er").unwrap();
        check(
            "create_dir_all",
            fs::metadata("/tmp/w/deep/er").unwrap().is_dir(),
        );
        let path = "/tmp/w/file";
        let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 >> 3) as u8).collect();
        fs::write(path, &big).unwrap();
        check("write and read back", fs::read(path).unwrap() == big);
        let meta = fs::metadata(path).unwrap();
        check("size and kind", meta.len() == 300_000 && meta.is_file());
        let age = SystemTime::now().duration_since(meta.modified().unwrap());
        check(
            "modified just now",
            age.is_ok_and(|a| a < Duration::from_secs(5)),
        );
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        f.seek(SeekFrom::End(-10)).unwrap();
        let mut tail = Vec::new();
        f.read_to_end(&mut tail).unwrap();
        check("seek from the end", tail == big[big.len() - 10..]);
        check("position", f.stream_position().unwrap() == 300_000);
        f.set_len(5).unwrap();
        f.rewind().unwrap();
        let (mut x, mut y) = ([0u8; 2], [0u8; 8]);
        let n = f
            .read_vectored(&mut [IoSliceMut::new(&mut x), IoSliceMut::new(&mut y)])
            .unwrap();
        check(
            "truncate, and a read into two buffers",
            n == 5 && x == big[..2] && y[..3] == big[2..5],
        );
        f.rewind().unwrap();
        let n = f
            .write_vectored(&[IoSlice::new(b"abc"), IoSlice::new(b"defg")])
            .unwrap();
        f.sync_all().unwrap();
        check(
            "a write from two buffers",
            n == 7 && fs::read(path).unwrap() == b"abcdefg",
        );
        let mut log = OpenOptions::new().append(true).open(path).unwrap();
        log.write_all(b"!").unwrap();
        check("append", fs::read(path).unwrap() == b"abcdefg!");
        check(
            "create_new on a file that exists",
            File::create_new(path).is_err_and(|e| e.kind() == ErrorKind::AlreadyExists),
        );
        check(
            "no such file",
            File::open("/no/such").is_err_and(|e| e.kind() == ErrorKind::NotFound),
        );
        check(
            "a file opened to be read cannot be written",
            File::open(path).unwrap().write(b"x").is_err(),
        );
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        f.set_times(fs::FileTimes::new().set_modified(when))
            .unwrap();
        check(
            "set the time",
            fs::metadata(path).unwrap().modified().unwrap() == when,
        );
        fs::hard_link(path, "/tmp/w/hard").unwrap();
        check("hard link", fs::read("/tmp/w/hard").unwrap() == b"abcdefg!");
        fs::rename("/tmp/w/hard", "/tmp/w/moved").unwrap();
        check(
            "rename",
            fs::metadata("/tmp/w/hard").is_err() && fs::metadata("/tmp/w/moved").is_ok(),
        );
        #[allow(deprecated)]
        fs::soft_link("file", "/tmp/w/soft").unwrap();
        check(
            "symbolic link",
            fs::read_link("/tmp/w/soft").unwrap().to_str() == Some("file"),
        );
        check(
            "read through a link",
            fs::read("/tmp/w/soft").unwrap() == b"abcdefg!",
        );
        check(
            "lstat of a link",
            fs::symlink_metadata("/tmp/w/soft").unwrap().is_symlink(),
        );
    }

    fn directories() {
        fs::create_dir("/tmp/w/many").unwrap();
        for i in 0..500 {
            File::create(format!("/tmp/w/many/a file with a long name {i}")).unwrap();
        }
        let mut names: Vec<String> = fs::read_dir("/tmp/w/many")
            .unwrap()
            .map(|e| e.unwrap())
            .inspect(|e| assert!(e.file_type().unwrap().is_file()))
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names.dedup();
        check("a directory of 500 files, each once", names.len() == 500);
        check(
            "a directory that is not empty stays",
            fs::remove_dir("/tmp/w/many").is_err_and(|e| e.raw_os_error() == Some(55)),
        );
        fs::remove_dir_all("/tmp/w").unwrap();
        check("remove_dir_all", fs::metadata("/tmp/w").is_err());
    }

    /// A connection to itself over loopback: made by number, used through
    /// the standard library and WASI's own functions.
    fn sockets() {
        const SOCKET: u32 = 198;
        const BIND: u32 = 200;
        const LISTEN: u32 = 201;
        const CONNECT: u32 = 203;
        let mut addr = [0u8; 16];
        addr[0] = 2;
        addr[2..4].copy_from_slice(&7777u16.to_be_bytes());
        addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
        let at = addr.as_ptr() as u64;
        let server = sys(SOCKET, &[2, 1, 0]);
        check("socket", server > 3);
        let server = server as u64;
        check("bind", sys(BIND, &[server, at, 16]) == 0);
        check("listen", sys(LISTEN, &[server, 8]) == 0);
        let client = sys(SOCKET, &[2, 1, 0]) as u64;
        check("connect", sys(CONNECT, &[client, at, 16]) == 0);
        let listener = unsafe { std::net::TcpListener::from_raw_fd(server as i32) };
        let (mut there, _) = listener.accept().unwrap();
        let mut here = std::net::TcpStream::from(unsafe { OwnedFd::from_raw_fd(client as i32) });
        here.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        there.read_exact(&mut buf).unwrap();
        there.write_all(b"pong").unwrap();
        here.shutdown(std::net::Shutdown::Write).unwrap();
        let mut end = Vec::new();
        there.read_to_end(&mut end).unwrap();
        check(
            "accept, send, receive, shut down",
            &buf == b"ping" && end.is_empty(),
        );
        here.read_exact(&mut buf).unwrap();
        check("and the other way", &buf == b"pong");
    }
}
