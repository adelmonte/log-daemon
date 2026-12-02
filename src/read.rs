//! Reading the logs back: list, show, follow, errors.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock;
use crate::config::size_text;
use crate::store::{SERVICES, previous};

/// Every current log as (name, path); old files left out.
fn logs(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    for folder in [dir.to_path_buf(), dir.join(SERVICES)] {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if let Some(name) = file.strip_suffix(".log")
                && !name.contains(".previous")
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                found.push((name.to_string(), entry.path()));
            }
        }
    }
    found.sort();
    found
}

fn find(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.strip_suffix(".log").unwrap_or(name);
    for path in [dir.join(format!("{name}.log")), dir.join(SERVICES).join(format!("{name}.log"))] {
        if path.exists() {
            return Ok(path);
        }
    }
    Err(format!("there is no log called {name} (`log-daemon list` shows them)"))
}

pub fn list(dir: &Path) -> Result<(), String> {
    let logs = logs(dir);
    let width = logs.iter().map(|(name, _)| name.len()).max().unwrap_or(4).max(4);
    println!("{:width$}  {:>10}  LAST LINE", "NAME", "SIZE");
    for (name, path) in logs {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let old = if previous(&path, 1).exists() { "  (has a previous file)" } else { "" };
        println!("{name:width$}  {:>10}  {}{old}", size_text(meta.len()), clock::stamp(meta.mtime()));
    }
    Ok(())
}

pub fn show(dir: &Path, name: &str, lines: Option<usize>, before: u32) -> Result<(), String> {
    let mut path = find(dir, name)?;
    if before > 0 {
        path = previous(&path, before);
    }
    let text = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let start = match lines {
        Some(n) => tail_start(&text, n),
        None => 0,
    };
    std::io::stdout().write_all(&text[start..]).map_err(|e| e.to_string())
}

/// Where the last `n` lines begin.
fn tail_start(text: &[u8], n: usize) -> usize {
    if n == 0 {
        return text.len();
    }
    let body = text.strip_suffix(b"\n").unwrap_or(text);
    let mut seen = 0;
    for (i, &b) in body.iter().enumerate().rev() {
        if b == b'\n' {
            seen += 1;
            if seen == n {
                return i + 1;
            }
        }
    }
    0
}

/// Lines marked [error], from every log, in time order. `since` is a stamp
/// to start from.
pub fn errors(dir: &Path, since: Option<&str>) -> Result<(), String> {
    let mark = clock::STAMP_LEN + 1;
    let mut found = Vec::new();
    for (name, path) in logs(dir) {
        let Ok(text) = std::fs::read(&path) else { continue };
        for line in String::from_utf8_lossy(&text).lines() {
            if line.get(mark..).is_some_and(|rest| rest.starts_with("[error] ")) && since.is_none_or(|s| &line[..clock::STAMP_LEN] >= s) {
                found.push(format!("{} {name}: {}", &line[..clock::STAMP_LEN], &line[mark + 8..]));
            }
        }
    }
    found.sort();
    let mut out = std::io::stdout().lock();
    for line in found {
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// When this boot started, as a stamp.
pub fn boot_stamp() -> String {
    clock::stamp(clock::now() - clock::micros(libc::CLOCK_BOOTTIME) / 1_000_000)
}

struct Tail {
    name: String,
    path: PathBuf,
    file: Option<File>,
    inode: u64,
    partial: Vec<u8>,
}

impl Tail {
    /// Prints what was added since the last call; picks up a new file when
    /// the old one was moved aside.
    fn pump(&mut self, label: bool, from_start: bool) -> std::io::Result<()> {
        let Ok(meta) = std::fs::metadata(&self.path) else { return Ok(()) };
        if self.file.is_none() || meta.ino() != self.inode {
            let mut file = File::open(&self.path)?;
            if self.file.is_none() && !from_start {
                file.seek(SeekFrom::End(0))?;
            }
            self.inode = meta.ino();
            self.file = Some(file);
            self.partial.clear();
        }
        let Some(file) = &mut self.file else { return Ok(()) };
        if meta.len() < file.stream_position()? {
            file.seek(SeekFrom::Start(0))?;
        }
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        self.partial.extend_from_slice(&buf);
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else { return Ok(()) };
        let whole: Vec<u8> = self.partial.drain(..=end).collect();
        let mut out = std::io::stdout().lock();
        for line in whole.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            if label {
                let (stamp, rest) = line.split_at(clock::STAMP_LEN.min(line.len()));
                out.write_all(stamp)?;
                write!(out, " {}:", self.name)?;
                out.write_all(rest)?;
            } else {
                out.write_all(line)?;
            }
            out.write_all(b"\n")?;
        }
        out.flush()
    }
}

/// Prints lines as they are written. No names: every log, each line
/// labelled with its log's name.
pub fn follow(dir: &Path, names: &[String]) -> Result<(), String> {
    let everything = names.is_empty();
    let mut tails: Vec<Tail> = Vec::new();
    let add = |tails: &mut Vec<Tail>, name: String, path: PathBuf| {
        if !tails.iter().any(|t| t.path == path) {
            tails.push(Tail { name, path, file: None, inode: 0, partial: Vec::new() });
        }
    };
    for name in names {
        let path = find(dir, name)?;
        add(&mut tails, name.strip_suffix(".log").unwrap_or(name).to_string(), path);
    }
    let label = everything || tails.len() > 1;
    let mut round = 0u32;
    loop {
        let mut started = 0;
        if everything && round % 8 == 0 {
            started = tails.len();
            for (name, path) in logs(dir) {
                add(&mut tails, name, path);
            }
        }
        for (i, tail) in tails.iter_mut().enumerate() {
            // A log that shows up while we watch is new: all of it counts.
            let from_start = round > 0 && i >= started && everything && round % 8 == 0;
            if let Err(e) = tail.pump(label, from_start) {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(format!("{}: {e}", tail.path.display()));
            }
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails() {
        let text = b"one\ntwo\nthree\n";
        assert_eq!(&text[tail_start(text, 1)..], b"three\n");
        assert_eq!(&text[tail_start(text, 2)..], b"two\nthree\n");
        assert_eq!(tail_start(text, 9), 0);
        assert_eq!(tail_start(text, 0), text.len());
        assert_eq!(&b"no newline"[tail_start(b"no newline", 1)..], b"no newline");
    }
}
