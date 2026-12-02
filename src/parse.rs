//! What arrives on /dev/log and /dev/kmsg, taken apart.

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub facility: u8,
    pub severity: u8,
    pub tag: String,
    pub text: String,
}

const NO_TAG: &str = "unknown";

/// One syslog datagram, in the old BSD form C libraries send
/// (`<pri>[Mon dd hh:mm:ss ]tag[pid]: text`) or the newer RFC 5424 one.
pub fn syslog(raw: &[u8]) -> Entry {
    let raw = String::from_utf8_lossy(raw);
    let mut rest = raw.trim_end_matches(['\n', '\0', '\r']);
    let mut pri = 13;
    if let Some(r) = rest.strip_prefix('<')
        && let Some(end) = r.find('>')
        && end <= 3
        && let Ok(n) = r[..end].parse::<u32>()
    {
        pri = if n > 191 { 13 } else { n };
        rest = &r[end + 1..];
    }
    let (tag, text) = modern(rest).unwrap_or_else(|| classic(rest));
    Entry { facility: (pri >> 3) as u8, severity: (pri & 7) as u8, tag: tag.to_string(), text: text.to_string() }
}

fn modern(rest: &str) -> Option<(&str, &str)> {
    let mut fields = rest.strip_prefix("1 ")?.splitn(6, ' ');
    let (stamp, _host, app, _pid, _id, tail) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?);
    if stamp != "-" && !stamp.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let text = if let Some(t) = tail.strip_prefix('-') {
        t
    } else if tail.starts_with('[') {
        tail.find("] ").map_or("", |i| &tail[i + 1..])
    } else {
        return None;
    };
    let text = text.strip_prefix(' ').unwrap_or(text);
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    Some((if app == "-" { NO_TAG } else { app }, text))
}

fn classic(mut rest: &str) -> (&str, &str) {
    let b = rest.as_bytes();
    if b.len() > 16 && b[3] == b' ' && b[6] == b' ' && b[9] == b':' && b[12] == b':' && b[15] == b' ' && b[0].is_ascii_uppercase() {
        rest = &rest[16..];
    }
    let Some(end) = rest.find([':', '[', ' ']) else { return (NO_TAG, rest) };
    if end == 0 || end > 64 {
        return (NO_TAG, rest);
    }
    let (tag, after) = rest.split_at(end);
    let text = match after.as_bytes()[0] {
        b':' => &after[1..],
        b'[' => match after.find(']') {
            Some(close) => after[close + 1..].strip_prefix(':').unwrap_or(&after[close + 1..]),
            None => return (NO_TAG, rest),
        },
        _ => return (NO_TAG, rest),
    };
    (tag, text.strip_prefix(' ').unwrap_or(text))
}

/// A tag as a file name: no directories, nothing a shell would trip over.
pub fn file_name(tag: &str) -> String {
    let base = tag.rsplit('/').next().unwrap_or(tag);
    let mut name: String = base
        .chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() || "._-@+".contains(c) { c } else { '_' })
        .collect();
    while name.starts_with('.') {
        name.remove(0);
    }
    if name.is_empty() {
        return NO_TAG.into();
    }
    name.replace(".previous", "_previous")
}

/// Control characters would let a message fake lines or drive a terminal.
pub fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() && c != '\t' { ' ' } else { c }).collect()
}

#[derive(Debug, PartialEq)]
pub struct Kernel {
    pub seq: u64,
    pub usec: u64,
    pub severity: u8,
    pub text: String,
}

/// One /dev/kmsg record: `pri,seq,usec,flags;text`, then lines of details
/// that start with a space.
pub fn kmsg(record: &str) -> Option<Kernel> {
    let (head, body) = record.split_once(';')?;
    let mut fields = head.split(',');
    let pri: u32 = fields.next()?.parse().ok()?;
    let seq = fields.next()?.parse().ok()?;
    let usec = fields.next()?.parse().ok()?;
    let text = body.lines().next().unwrap_or("");
    Some(Kernel { seq, usec, severity: (pri & 7) as u8, text: clean(text) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(raw: &str) -> (u8, u8, String, String) {
        let e = syslog(raw.as_bytes());
        (e.facility, e.severity, e.tag, e.text)
    }

    #[test]
    fn classic_messages() {
        assert_eq!(entry("<30>iwd[937]: Wiphy: 0"), (3, 6, "iwd".into(), "Wiphy: 0".into()));
        assert_eq!(entry("<86>Dec  1 23:02:11 sudo: user : TTY=pts/1\n"), (10, 6, "sudo".into(), "user : TTY=pts/1".into()));
        assert_eq!(entry("<11>getty@tty1: failed"), (1, 3, "getty@tty1".into(), "failed".into()));
        assert_eq!(entry("<13>Dec 11 03:04:05 me[12]:  two spaces"), (1, 5, "me".into(), " two spaces".into()));
    }

    #[test]
    fn odd_messages() {
        assert_eq!(entry("no priority at all"), (1, 5, "unknown".into(), "no priority at all".into()));
        assert_eq!(entry("<14>word"), (1, 6, "unknown".into(), "word".into()));
        assert_eq!(entry("<14>broken[12 never closed"), (1, 6, "unknown".into(), "broken[12 never closed".into()));
        assert_eq!(entry("<999>x: y"), (1, 5, "x".into(), "y".into()));
        assert_eq!(entry("").3, "");
    }

    #[test]
    fn modern_messages() {
        assert_eq!(
            entry("<165>1 2026-12-01T22:14:15.003Z host app 1234 ID47 - it happened"),
            (20, 5, "app".into(), "it happened".into())
        );
        assert_eq!(entry("<34>1 - - - - - [x a=\"b\"] \u{feff}text").3, "text");
        // "1" can also just be a program's name.
        assert_eq!(entry("<34>1 dog: bark").3, "1 dog: bark");
    }

    #[test]
    fn names() {
        assert_eq!(file_name("/usr/bin/sudo"), "sudo");
        assert_eq!(file_name("../../etc/passwd"), "passwd");
        assert_eq!(file_name(".."), "unknown");
        assert_eq!(file_name("a b;c"), "a_b_c");
        assert_eq!(file_name("getty@tty1"), "getty@tty1");
        assert_eq!(file_name("x.previous"), "x_previous");
        assert_eq!(file_name(&"x".repeat(200)).len(), 64);
    }

    #[test]
    fn kernel_records() {
        let k = kmsg("4,1021,5310523,-;usb 3-1: device descriptor read/64, error -71\n SUBSYSTEM=usb\n DEVICE=c189:256\n").unwrap();
        assert_eq!(k, Kernel { seq: 1021, usec: 5310523, severity: 4, text: "usb 3-1: device descriptor read/64, error -71".into() });
        assert_eq!(kmsg("30,7,9,-,caller=T1;from userspace").unwrap().severity, 6);
        assert!(kmsg("garbage").is_none());
    }
}
