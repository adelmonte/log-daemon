//! The log files: appending, starting new ones, and collapsing repeats.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::clock;
use crate::config::{Config, Limits, NewFile};

pub const KERNEL: &str = "kernel";
pub const LOGINS: &str = "logins";
pub const SERVICES: &str = "services";

/// So a flood of made-up names can't fill the folder with files.
const MAX_SERVICE_FILES: usize = 2000;
const OVERFLOW: &str = "other";

/// Seconds a file may sit unused before it is closed.
const IDLE: i64 = 600;

pub struct Store {
    config: Config,
    logs: HashMap<String, Log>,
    service_files: usize,
    stamp: (i64, String),
    complained: i64,
}

struct Log {
    path: PathBuf,
    limits: Limits,
    file: Option<File>,
    size: u64,
    /// Which day, week or month the file's first line is from.
    period: Option<i64>,
    last: String,
    repeats: u32,
    used: i64,
}

/// `x.log` -> `x.previous.log`, `x.previous-2.log`, ...
pub fn previous(path: &Path, n: u32) -> PathBuf {
    let stem = path.to_string_lossy();
    let stem = stem.strip_suffix(".log").unwrap_or(&stem);
    match n {
        1 => PathBuf::from(format!("{stem}.previous.log")),
        n => PathBuf::from(format!("{stem}.previous-{n}.log")),
    }
}

/// Moves the file aside as the previous one, dropping the oldest.
pub fn rotate(path: &Path, keep: u32) -> std::io::Result<()> {
    if keep == 0 {
        return std::fs::remove_file(path);
    }
    for n in (1..keep).rev() {
        match std::fs::rename(previous(path, n), previous(path, n + 1)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::rename(path, previous(path, 1))
}

impl Store {
    pub fn new(config: Config) -> Store {
        let service_files = std::fs::read_dir(config.directory().join(SERVICES)).map_or(0, |d| d.count());
        Store { config, logs: HashMap::new(), service_files, stamp: (0, String::new()), complained: 0 }
    }

    pub fn directory(&self) -> &Path {
        self.config.directory()
    }

    /// Called once per boot: files set to start fresh each boot do.
    pub fn new_boot(&mut self) {
        let dir = self.config.directory().to_path_buf();
        let mut files = vec![(dir.join("kernel.log"), self.config.kernel()), (dir.join("logins.log"), self.config.logins())];
        if let Ok(entries) = std::fs::read_dir(dir.join(SERVICES)) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(program) = name.strip_suffix(".log")
                    && !program.contains(".previous")
                {
                    files.push((entry.path(), self.config.program(program)));
                }
            }
        }
        for (path, limits) in files {
            let used = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
            if limits.new_file == NewFile::Boot
                && used
                && let Err(e) = rotate(&path, limits.keep)
            {
                self.complain(&format!("{}: {e}", path.display()));
            }
        }
    }

    /// New rules; files are reopened as they are next written.
    pub fn reload(&mut self, config: Config) {
        self.flush();
        self.logs.clear();
        self.config = config;
    }

    pub fn kernel(&mut self, secs: i64, severity: u8, text: &str) {
        let limits = self.config.kernel();
        self.write(KERNEL.into(), limits, secs, severity, text, 0o644);
    }

    pub fn logins(&mut self, secs: i64, severity: u8, tag: &str, text: &str) {
        let limits = self.config.logins();
        self.write(LOGINS.into(), limits, secs, severity, &format!("{tag}: {text}"), 0o600);
    }

    pub fn program(&mut self, secs: i64, severity: u8, name: &str, text: &str) {
        let limits = self.config.program(name);
        if limits.discard {
            return;
        }
        let key = format!("{SERVICES}/{name}");
        if !self.logs.contains_key(&key) && !self.config.directory().join(format!("{key}.log")).exists() {
            if self.service_files >= MAX_SERVICE_FILES && name != OVERFLOW {
                return self.program(secs, severity, OVERFLOW, &format!("{name}: {text}"));
            }
            self.service_files += 1;
        }
        self.write(key, limits, secs, severity, text, 0o644);
    }

    fn write(&mut self, key: String, limits: Limits, secs: i64, severity: u8, text: &str, mode: u32) {
        if self.stamp.0 != secs || self.stamp.1.is_empty() {
            self.stamp = (secs, clock::stamp(secs));
        }
        let stamp = &self.stamp.1;
        let path = self.config.directory().join(format!("{key}.log"));
        let log = self.logs.entry(key).or_insert_with(|| Log {
            path,
            limits,
            file: None,
            size: 0,
            period: None,
            last: String::new(),
            repeats: 0,
            used: secs,
        });
        log.used = secs;
        let line = match severity {
            0..=3 => format!("[error] {text}"),
            4 => format!("[warn] {text}"),
            _ => text.to_string(),
        };
        if line == log.last && log.file.is_some() {
            log.repeats += 1;
            return;
        }
        let result = log.flush(stamp, mode).and_then(|()| log.append(stamp, &line, mode));
        log.last = line;
        if let Err(e) = result {
            log.file = None;
            let message = format!("{}: {e}", log.path.display());
            self.complain(&message);
        }
    }

    /// Writes out pending "repeated" notes.
    pub fn flush(&mut self) {
        let secs = clock::now();
        let stamp = clock::stamp(secs);
        for log in self.logs.values_mut() {
            if log.flush(&stamp, 0o644).is_err() {
                log.file = None;
            }
        }
    }

    /// Now and then: repeats written out, unused files closed, other
    /// programs' files kept in check.
    pub fn tick(&mut self) {
        self.flush();
        let now = clock::now();
        self.logs.retain(|_, log| now - log.used < IDLE);
        for other in self.config.other.clone() {
            let Ok(meta) = std::fs::metadata(&other.path) else { continue };
            if meta.len() > other.max_size.0
                && let Err(e) = copy_aside(&other.path, other.keep.unwrap_or(1))
            {
                self.complain(&format!("{}: {e}", other.path.display()));
            }
        }
    }

    /// Our own trouble goes to stderr, at most once a minute: stderr ends
    /// up back here, and a full disk would otherwise feed itself.
    fn complain(&mut self, message: &str) {
        let now = clock::now();
        if now - self.complained >= 60 {
            self.complained = now;
            eprintln!("log-daemon: {message}");
        }
    }
}

impl Log {
    fn open(&mut self, mode: u32) -> std::io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir)?;
        }
        let file = File::options().append(true).create(true).mode(mode).open(&self.path)?;
        self.size = file.metadata()?.len();
        self.period = None;
        if self.size > 0 && matches!(self.limits.new_file, NewFile::Day | NewFile::Week | NewFile::Month) {
            let mut first = [0u8; clock::STAMP_LEN];
            if File::open(&self.path).and_then(|mut f| f.read_exact(&mut first)).is_ok() {
                self.period = clock::period(self.limits.new_file, &String::from_utf8_lossy(&first));
            }
        }
        self.file = Some(file);
        Ok(())
    }

    fn append(&mut self, stamp: &str, line: &str, mode: u32) -> std::io::Result<()> {
        self.open(mode)?;
        let entry = format!("{stamp} {line}\n");
        let period = clock::period(self.limits.new_file, stamp);
        let too_big = self.size.saturating_add(entry.len() as u64) > self.limits.max_size;
        let too_old = period.is_some() && self.period.is_some() && self.period != period;
        if self.size > 0 && (too_big || too_old) {
            self.file = None;
            rotate(&self.path, self.limits.keep)?;
            self.open(mode)?;
        }
        if self.size == 0 {
            self.period = period;
        }
        if let Some(file) = &mut self.file {
            file.write_all(entry.as_bytes())?;
        }
        self.size += entry.len() as u64;
        Ok(())
    }

    fn flush(&mut self, stamp: &str, mode: u32) -> std::io::Result<()> {
        let repeats = std::mem::take(&mut self.repeats);
        match repeats {
            0 => Ok(()),
            1 => self.append(stamp, &self.last.clone(), mode),
            n => self.append(stamp, &format!("(the line above came {n} more times)"), mode),
        }
    }
}

/// For a file another program holds open: copy it aside and empty it in
/// place, so the writer carries on into the same file.
fn copy_aside(path: &Path, keep: u32) -> std::io::Result<()> {
    if keep > 0 {
        for n in (1..keep).rev() {
            let _ = std::fs::rename(aside(path, n), aside(path, n + 1));
        }
        std::fs::copy(path, aside(path, 1))?;
    }
    File::options().write(true).open(path)?.set_len(0)
}

fn aside(path: &Path, n: u32) -> PathBuf {
    PathBuf::from(format!("{}.{n}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("log-daemon-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store(dir: &Path, rules: &str) -> Store {
        Store::new(Config::parse(&format!("directory = \"{}\"\n{rules}", dir.display())).unwrap())
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn files_per_program() {
        let dir = scratch("files");
        let mut s = store(&dir, "");
        s.program(0, 6, "iwd", "hello");
        s.program(0, 3, "iwd", "broke");
        s.program(0, 4, "bluetoothd", "careful");
        s.kernel(0, 6, "Linux version 7");
        s.logins(0, 5, "sudo", "user : COMMAND=/usr/bin/true");
        let iwd = read(dir.join("services/iwd.log"));
        let lines: Vec<&str> = iwd.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" hello"));
        assert_eq!(&lines[1][clock::STAMP_LEN..], " [error] broke");
        assert!(read(dir.join("services/bluetoothd.log")).ends_with(" [warn] careful\n"));
        assert!(read(dir.join("kernel.log")).ends_with(" Linux version 7\n"));
        assert!(read(dir.join("logins.log")).ends_with(" sudo: user : COMMAND=/usr/bin/true\n"));
    }

    #[test]
    fn repeats_collapse() {
        let dir = scratch("repeats");
        let mut s = store(&dir, "");
        for _ in 0..500 {
            s.program(0, 6, "noisy", "same thing");
        }
        s.program(0, 6, "noisy", "something else");
        s.program(0, 6, "noisy", "twice");
        s.program(0, 6, "noisy", "twice");
        s.flush();
        let text = read(dir.join("services/noisy.log"));
        let lines: Vec<&str> = text.lines().map(|l| &l[clock::STAMP_LEN + 1..]).collect();
        assert_eq!(lines, ["same thing", "(the line above came 499 more times)", "something else", "twice", "twice"]);
    }

    #[test]
    fn size_starts_a_new_file() {
        let dir = scratch("size");
        let mut s = store(&dir, "[services]\nmax-size = 200\nkeep = 2\n");
        for n in 0..30 {
            s.program(0, 6, "chatty", &format!("line number {n}"));
        }
        let now = read(dir.join("services/chatty.log"));
        let before = read(dir.join("services/chatty.previous.log"));
        let older = read(dir.join("services/chatty.previous-2.log"));
        assert!(now.len() <= 200 && before.len() <= 200 && older.len() <= 200);
        assert!(now.ends_with("line number 29\n"));
        assert!(!before.is_empty() && !older.is_empty());
        assert!(!dir.join("services/chatty.previous-3.log").exists());
    }

    #[test]
    fn days_and_boots_start_new_files() {
        let dir = scratch("days");
        let mut s = store(&dir, "[program.daily]\nnew-file = \"day\"\n[program.fresh]\nnew-file = \"boot\"\nkeep = 0\n");
        s.program(1_000_000, 6, "daily", "monday");
        s.program(1_000_060, 6, "daily", "still monday");
        s.program(1_000_000 + 2 * 86400, 6, "daily", "wednesday");
        assert_eq!(read(dir.join("services/daily.log")).lines().count(), 1);
        assert_eq!(read(dir.join("services/daily.previous.log")).lines().count(), 2);

        s.program(0, 6, "fresh", "old boot");
        s.kernel(0, 6, "old boot");
        s.program(0, 6, "kept", "old boot");
        let mut s = store(&dir, "[program.fresh]\nnew-file = \"boot\"\nkeep = 0\n");
        s.new_boot();
        s.kernel(0, 6, "new boot");
        assert!(!dir.join("services/fresh.log").exists());
        assert!(read(dir.join("kernel.previous.log")).ends_with("old boot\n"));
        assert!(read(dir.join("kernel.log")).ends_with("new boot\n"));
        assert!(dir.join("services/kept.log").exists());
    }

    #[test]
    fn discarded_programs_leave_nothing() {
        let dir = scratch("discard");
        let mut s = store(&dir, "[program.spam]\ndiscard = true\n");
        s.program(0, 6, "spam", "buy now");
        assert!(!dir.join("services/spam.log").exists());
    }

    #[test]
    fn other_files_are_emptied_in_place() {
        let dir = scratch("other");
        let other = dir.join("wtmp");
        std::fs::write(&other, vec![7u8; 5000]).unwrap();
        let mut s = store(&dir, &format!("[[other]]\npath = \"{}\"\nmax-size = \"1K\"\n", other.display()));
        s.tick();
        assert_eq!(std::fs::metadata(&other).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(dir.join("wtmp.1")).unwrap().len(), 5000);
    }
}
