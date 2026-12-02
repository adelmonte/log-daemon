use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

mod clock;
mod config;
mod parse;
mod read;
mod sandbox;
mod store;

use config::Config;
use store::Store;

const CONFIG: &str = "/etc/log-daemon.toml";
const SOCKET: &str = "/dev/log";
const KMSG: &str = "/dev/kmsg";
const RUN_DIR: &str = "/run/log-daemon";
/// The last kernel record written, so a restart doesn't write them twice.
const KMSG_SEEN: &str = "/run/log-daemon/kernel-seen";

const USAGE: &str = "usage: log-daemon [--config FILE] [--ready-fd N]
                                     collect what programs and the kernel log
                                     (needs root)
       log-daemon list               the logs, their sizes and last lines' times
       log-daemon show NAME [-n LINES] [--previous [N]]
                                     print a log (kernel, logins, or a program)
       log-daemon follow [NAME...]   print lines as they come; no name: all logs
       log-daemon errors [--all]     lines marked as errors since boot, all logs
       log-daemon check-config [FILE]
                                     read the config and say what it means";

macro_rules! log {
    ($($t:tt)*) => { eprintln!("log-daemon: {}", format_args!($($t)*)) };
}

fn main() {
    // So `log-daemon show kernel | head` ends quietly.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = PathBuf::from(CONFIG);
    let mut ready_fd = None;
    for flag in ["--config", "--ready-fd"] {
        if let Some(i) = args.iter().position(|a| a == flag) {
            if i + 1 >= args.len() {
                usage();
            }
            let value = args.remove(i + 1);
            args.remove(i);
            match flag {
                "--config" => config_path = PathBuf::from(value),
                _ => ready_fd = Some(value.parse::<RawFd>().unwrap_or_else(|_| usage())),
            }
        }
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [] => run(&config_path, ready_fd),
        ["check-config"] => check(&config_path),
        ["check-config", file] => check(Path::new(file)),
        ["-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["list"] => read::list(directory(&config_path).as_path()),
        ["errors"] => read::errors(directory(&config_path).as_path(), Some(&read::boot_stamp())),
        ["errors", "--all"] => read::errors(directory(&config_path).as_path(), None),
        ["follow", ref names @ ..] => {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            read::follow(directory(&config_path).as_path(), &names)
        }
        ["show", name, ref options @ ..] => match show_options(options) {
            Some((lines, before)) => read::show(directory(&config_path).as_path(), name, lines, before),
            None => usage(),
        },
        _ => usage(),
    };
    if let Err(e) = result {
        log!("{e}");
        std::process::exit(1);
    }
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn show_options(options: &[&str]) -> Option<(Option<usize>, u32)> {
    let (mut lines, mut before) = (None, 0);
    let mut i = 0;
    while i < options.len() {
        match options[i] {
            "-n" => {
                lines = Some(options.get(i + 1)?.parse().ok()?);
                i += 1;
            }
            "--previous" => match options.get(i + 1).and_then(|n| n.parse().ok()) {
                Some(n) => {
                    before = n;
                    i += 1;
                }
                None => before = 1,
            },
            _ => return None,
        }
        i += 1;
    }
    Some((lines, before))
}

/// For the reading commands: a broken config shouldn't stop anyone from
/// reading logs.
fn directory(config_path: &Path) -> PathBuf {
    Config::load(config_path).unwrap_or_default().directory().to_path_buf()
}

fn check(path: &Path) -> Result<(), String> {
    let config = match Config::load(path) {
        Ok(config) => config,
        Err(e) => {
            log!("{e}");
            std::process::exit(78);
        }
    };
    println!("{}: ok", path.display());
    println!("  logs go in {}", config.directory().display());
    println!("  kernel: {}", config.kernel().describe());
    println!("  logins: {}", config.logins().describe());
    println!("  each program: {}", config.program("").describe());
    for name in config.programs() {
        println!("  {name}: {}", config.program(name).describe());
    }
    for other in &config.other {
        println!("  {}: emptied at {}, {} old copies kept", other.path.display(), config::size_text(other.max_size.0), other.keep.unwrap_or(1));
    }
    Ok(())
}

fn run(config_path: &Path, ready_fd: Option<RawFd>) -> Result<(), String> {
    let config = match Config::load(config_path) {
        Ok(config) => config,
        Err(e) => {
            log!("{e}");
            std::process::exit(78);
        }
    };
    if unsafe { libc::geteuid() } != 0 {
        return Err("collecting logs needs root".into());
    }
    let dir = config.directory().to_path_buf();
    // Now, because folders can't be made once file access is limited.
    let services = dir.join(store::SERVICES);
    std::fs::create_dir_all(&services).map_err(|e| format!("{}: {e}", services.display()))?;
    let first_start = !Path::new(RUN_DIR).exists();
    std::fs::create_dir_all(RUN_DIR).map_err(|e| format!("{RUN_DIR}: {e}"))?;

    let socket = listen()?;
    let kmsg = open_kmsg();
    let signals = signals().map_err(|e| format!("signals: {e}"))?;

    drop_capabilities().map_err(|e| format!("giving up privileges: {e}"))?;
    let mut writable = vec![dir.to_string_lossy().into_owned(), RUN_DIR.to_string()];
    for other in &config.other {
        if let Some(parent) = other.path.parent() {
            writable.push(parent.to_string_lossy().into_owned());
        }
    }
    let writable: Vec<&str> = writable.iter().map(String::as_str).collect();
    let config_dir = config_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    match sandbox::lock_down(&["/etc", "/usr", &config_dir], &writable) {
        Ok(true) => {}
        Ok(false) => log!("this kernel has no Landlock; running without the file limits"),
        Err(e) => return Err(format!("limiting file access: {e}")),
    }

    let mut store = Store::new(config);
    if first_start {
        store.new_boot();
    }
    let mut kernel = Kernel::new(kmsg);

    let poll = Poll::new(&[socket.as_raw_fd(), signals.as_raw_fd(), kernel.fd()]).map_err(|e| format!("epoll: {e}"))?;
    log!("writing to {}", store.directory().display());
    if let Some(fd) = ready_fd {
        let line = b"ready\n";
        unsafe {
            libc::write(fd, line.as_ptr().cast(), line.len());
            libc::close(fd);
        }
    }

    let mut buf = vec![0u8; 64 * 1024];
    let mut last_tick = clock::now();
    loop {
        let ready = poll.wait(15_000);
        if ready.contains(&socket.as_raw_fd()) {
            while let Ok(n) = socket.recv(&mut buf) {
                message(&mut store, &buf[..n]);
            }
        }
        if ready.contains(&kernel.fd()) {
            kernel.read(&mut store, &mut buf);
        }
        if ready.contains(&signals.as_raw_fd()) {
            match read_signal(&signals) {
                Some(libc::SIGHUP) => match Config::load(config_path) {
                    Ok(config) => {
                        store.reload(config);
                        log!("read the configuration again");
                    }
                    Err(e) => log!("keeping the old configuration: {e}"),
                },
                Some(_) => {
                    store.flush();
                    kernel.remember();
                    return Ok(());
                }
                None => {}
            }
        }
        let now = clock::now();
        if now - last_tick >= 60 || now < last_tick {
            last_tick = now;
            store.tick();
            kernel.remember();
        }
    }
}

fn message(store: &mut Store, raw: &[u8]) {
    let entry = parse::syslog(raw);
    let now = clock::now();
    let name = parse::file_name(&entry.tag);
    for line in entry.text.split('\n').filter(|l| !l.trim().is_empty()) {
        let line = parse::clean(line);
        match entry.facility {
            // auth and authpriv: logins, sudo, password changes.
            4 | 10 => store.logins(now, entry.severity, &name, &line),
            _ => store.program(now, entry.severity, &name, &line),
        }
    }
}

struct Kernel {
    file: Option<OwnedFd>,
    seen: Option<u64>,
    saved: Option<u64>,
    /// Until the records from before we started are read, their own
    /// timestamps are used; after that, the time they arrive.
    caught_up: bool,
}

impl Kernel {
    fn new(file: Option<OwnedFd>) -> Kernel {
        let seen = std::fs::read_to_string(KMSG_SEEN).ok().and_then(|t| t.trim().parse().ok());
        Kernel { file, seen, saved: seen, caught_up: false }
    }

    fn fd(&self) -> RawFd {
        self.file.as_ref().map_or(-1, |f| f.as_raw_fd())
    }

    fn read(&mut self, store: &mut Store, buf: &mut [u8]) {
        let Some(file) = &self.file else { return };
        loop {
            let n = unsafe { libc::read(file.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                match std::io::Error::last_os_error().raw_os_error() {
                    // Records were overwritten before we got to them.
                    Some(libc::EPIPE) => continue,
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => self.caught_up = true,
                    _ => {}
                }
                return;
            }
            let Some(record) = parse::kmsg(&String::from_utf8_lossy(&buf[..n as usize])) else { continue };
            if self.seen.is_some_and(|seen| record.seq <= seen) {
                continue;
            }
            self.seen = Some(record.seq);
            let now = clock::now();
            let when = if self.caught_up {
                now
            } else {
                now - (clock::micros(libc::CLOCK_MONOTONIC) - record.usec as i64).max(0) / 1_000_000
            };
            store.kernel(when, record.severity, &record.text);
        }
    }

    fn remember(&mut self) {
        if self.seen != self.saved
            && let Some(seen) = self.seen
            && std::fs::write(KMSG_SEEN, seen.to_string()).is_ok()
        {
            self.saved = self.seen;
        }
    }
}

fn listen() -> Result<UnixDatagram, String> {
    let at = |e: std::io::Error| format!("{SOCKET}: {e}");
    if UnixDatagram::unbound().and_then(|s| s.connect(SOCKET)).is_ok() {
        return Err(format!("{SOCKET}: another logger is already listening there"));
    }
    let _ = std::fs::remove_file(SOCKET);
    let socket = UnixDatagram::bind(SOCKET).map_err(at)?;
    std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o666)).map_err(at)?;
    socket.set_nonblocking(true).map_err(at)?;
    // Room for a burst while we're busy writing; needs root, so before
    // privileges go.
    let size: libc::c_int = 4 << 20;
    unsafe {
        libc::setsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUFFORCE, (&size as *const libc::c_int).cast(), size_of::<libc::c_int>() as u32);
    }
    Ok(socket)
}

fn open_kmsg() -> Option<OwnedFd> {
    let path = std::ffi::CString::new(KMSG).ok()?;
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        log!("{KMSG}: {}; the kernel's messages won't be logged", std::io::Error::last_os_error());
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn signals() -> std::io::Result<OwnedFd> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            libc::sigaddset(&mut set, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(OwnedFd::from_raw_fd(fd)) }
    }
}

fn read_signal(fd: &OwnedFd) -> Option<i32> {
    let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
    let n = unsafe { libc::read(fd.as_raw_fd(), (&mut info as *mut libc::signalfd_siginfo).cast(), size_of::<libc::signalfd_siginfo>()) };
    (n as usize == size_of::<libc::signalfd_siginfo>()).then_some(info.ssi_signo as i32)
}

/// Root keeps its name (the files are root's) but none of its powers.
fn drop_capabilities() -> std::io::Result<()> {
    #[repr(C)]
    struct Head {
        version: u32,
        pid: i32,
    }
    let head = Head { version: 0x2008_0522, pid: 0 };
    let data = [[0u32; 3]; 2];
    let done = unsafe { libc::syscall(libc::SYS_capset, &head, data.as_ptr()) } == 0
        && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == 0;
    if done { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

struct Poll(OwnedFd);

impl Poll {
    fn new(fds: &[RawFd]) -> std::io::Result<Poll> {
        let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let poll = Poll(unsafe { OwnedFd::from_raw_fd(epoll) });
        for &fd in fds.iter().filter(|&&fd| fd >= 0) {
            let mut event = libc::epoll_event { events: libc::EPOLLIN as u32, u64: fd as u64 };
            if unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, fd, &mut event) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(poll)
    }

    fn wait(&self, timeout_ms: i32) -> Vec<RawFd> {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
        let n = unsafe { libc::epoll_wait(self.0.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, timeout_ms) };
        events.iter().take(n.max(0) as usize).map(|e| e.u64 as RawFd).collect()
    }
}
