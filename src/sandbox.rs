//! Gives up file access for good (Landlock): whoever takes this process
//! over gets the same limits, root or not.

use std::ffi::CString;
use std::io;

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
const TRUNCATE: u64 = 1 << 14;

const READ: u64 = READ_FILE | READ_DIR;
const WRITE: u64 = WRITE_FILE | REMOVE_FILE | MAKE_REG | TRUNCATE;
const ALL: u64 = EXECUTE | READ | WRITE | REMOVE_DIR | MAKE_CHAR | MAKE_DIR | MAKE_SOCK | MAKE_FIFO | MAKE_BLOCK | MAKE_SYM;

#[repr(C)]
struct Ruleset {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

fn allow(ruleset: i32, path: &str, access: u64) -> io::Result<()> {
    let Ok(cpath) = CString::new(path) else { return Ok(()) };
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        // Nothing there, nothing to allow.
        return Ok(());
    }
    let rule = PathBeneath { allowed_access: access, parent_fd: fd };
    let r = unsafe { libc::syscall(libc::SYS_landlock_add_rule, ruleset, 1, &rule as *const PathBeneath, 0) };
    let result = if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
    unsafe { libc::close(fd) };
    result
}

/// From here on this thread, and every thread it starts, can read only
/// under `readable` and read and write files only under `writable`, and
/// can't run programs. False if the kernel can't do this.
pub fn lock_down(readable: &[&str], writable: &[&str]) -> io::Result<bool> {
    let abi = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<Ruleset>(), 0usize, 1u32) };
    if abi < 1 {
        return Ok(false);
    }
    let known = if abi < 3 { ALL & !TRUNCATE } else { ALL };
    let attr = Ruleset { handled_access_fs: known };
    let ruleset = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr as *const Ruleset, size_of::<Ruleset>(), 0u32) } as i32;
    if ruleset < 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        for path in readable {
            allow(ruleset, path, READ & known)?;
        }
        for path in writable {
            allow(ruleset, path, (READ | WRITE) & known)?;
        }
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 || libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(true)
    })();
    unsafe { libc::close(ruleset) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_down() {
        let dir = std::env::temp_dir().join(format!("log-daemon-sandbox-test-{}", std::process::id()));
        let (inside, outside) = (dir.join("inside"), dir.join("outside"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "x").unwrap();

        // Its own thread: the limits stay with the thread that asks.
        let (i, o) = (inside.clone(), outside.clone());
        std::thread::spawn(move || {
            if !lock_down(&["/etc"], &[i.to_str().unwrap()]).unwrap() {
                eprintln!("no Landlock in this kernel; not tested");
                return;
            }
            std::fs::write(i.join("drift.tmp"), "1").unwrap();
            std::fs::rename(i.join("drift.tmp"), i.join("drift")).unwrap();
            assert_eq!(std::fs::read_to_string(i.join("drift")).unwrap(), "1");
            assert!(std::fs::read_dir("/etc").is_ok());

            let denied = |e: std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
            assert!(std::fs::write(o.join("new"), "x").is_err_and(denied));
            assert!(std::fs::read(o.join("secret")).is_err_and(denied));
            assert!(std::fs::write("/etc/log-daemon-sandbox-test", "x").is_err_and(denied));
            assert!(std::fs::create_dir(i.join("sub")).is_err_and(denied));
            assert!(std::process::Command::new("/bin/true").status().is_err());
        })
        .join()
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
