use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    directory: Option<PathBuf>,
    #[serde(default)]
    services: Rule,
    #[serde(default)]
    kernel: Rule,
    #[serde(default)]
    logins: Rule,
    #[serde(default)]
    program: BTreeMap<String, Rule>,
    #[serde(default)]
    pub other: Vec<Other>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Rule {
    max_size: Option<Size>,
    new_file: Option<NewFile>,
    keep: Option<u32>,
    discard: Option<bool>,
}

/// A file some other program writes, kept from growing without end.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Other {
    pub path: PathBuf,
    pub max_size: Size,
    pub keep: Option<u32>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NewFile {
    Boot,
    Day,
    Week,
    Month,
    Never,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSize {
    Bytes(u64),
    Text(String),
}

/// Bytes; `u64::MAX` for no limit.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawSize")]
pub struct Size(pub u64);

impl TryFrom<RawSize> for Size {
    type Error = String;

    fn try_from(raw: RawSize) -> Result<Size, String> {
        let text = match raw {
            RawSize::Bytes(n) => return Ok(Size(n)),
            RawSize::Text(t) => t,
        };
        let t = text.trim();
        if t.eq_ignore_ascii_case("unlimited") {
            return Ok(Size(u64::MAX));
        }
        let (digits, unit) = match t.find(|c: char| !c.is_ascii_digit() && c != '.') {
            Some(i) => (&t[..i], t[i..].trim()),
            None => (t, ""),
        };
        let factor: u64 = match unit.to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
            "" => 1,
            "K" => 1 << 10,
            "M" => 1 << 20,
            "G" => 1 << 30,
            _ => return Err(format!("\"{text}\" isn't a size (write it like \"500K\", \"5M\", \"1G\" or \"unlimited\")")),
        };
        match digits.parse::<f64>() {
            Ok(n) if n >= 0.0 => Ok(Size((n * factor as f64) as u64)),
            _ => Err(format!("\"{text}\" isn't a size (write it like \"500K\", \"5M\", \"1G\" or \"unlimited\")")),
        }
    }
}

/// What applies to one log file once the defaults are filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_size: u64,
    pub new_file: NewFile,
    pub keep: u32,
    pub discard: bool,
}

impl Rule {
    fn over(&self, base: Limits) -> Limits {
        Limits {
            max_size: self.max_size.map_or(base.max_size, |s| s.0),
            new_file: self.new_file.unwrap_or(base.new_file),
            keep: self.keep.unwrap_or(base.keep),
            discard: self.discard.unwrap_or(base.discard),
        }
    }
}

const SERVICES: Limits = Limits { max_size: 5 << 20, new_file: NewFile::Never, keep: 1, discard: false };
const KERNEL: Limits = Limits { max_size: u64::MAX, new_file: NewFile::Boot, keep: 1, discard: false };
const LOGINS: Limits = Limits { max_size: u64::MAX, new_file: NewFile::Never, keep: 1, discard: false };

impl Config {
    /// A missing file means the defaults.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.message().to_string())?;
        for rule in [&config.services, &config.kernel, &config.logins] {
            if rule.discard.is_some() {
                return Err("discard only goes under [program.NAME]".into());
            }
        }
        if !config.directory().is_absolute() {
            return Err("directory has to be a full path".into());
        }
        for other in &config.other {
            if !other.path.is_absolute() {
                return Err(format!("{}: [[other]] path has to be a full path", other.path.display()));
            }
        }
        Ok(config)
    }

    pub fn directory(&self) -> &Path {
        self.directory.as_deref().unwrap_or(Path::new("/var/log"))
    }

    pub fn kernel(&self) -> Limits {
        self.kernel.over(KERNEL)
    }

    pub fn logins(&self) -> Limits {
        self.logins.over(LOGINS)
    }

    pub fn program(&self, name: &str) -> Limits {
        let base = self.services.over(SERVICES);
        self.program.get(name).map_or(base, |rule| rule.over(base))
    }

    pub fn programs(&self) -> impl Iterator<Item = &str> {
        self.program.keys().map(String::as_str)
    }
}

impl Limits {
    pub fn describe(&self) -> String {
        if self.discard {
            return "thrown away".into();
        }
        let mut parts = Vec::new();
        match self.new_file {
            NewFile::Boot => parts.push("a new file each boot".to_string()),
            NewFile::Day => parts.push("a new file each day".to_string()),
            NewFile::Week => parts.push("a new file each week".to_string()),
            NewFile::Month => parts.push("a new file each month".to_string()),
            NewFile::Never => {}
        }
        if self.max_size != u64::MAX {
            parts.push(format!("a new file at {}", size_text(self.max_size)));
        }
        if parts.is_empty() {
            return "kept forever in one file".into();
        }
        parts.push(match self.keep {
            0 => "no old files kept".to_string(),
            1 => "the previous file kept".to_string(),
            n => format!("{n} old files kept"),
        });
        parts.join(", ")
    }
}

pub fn size_text(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MiB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KiB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.directory(), Path::new("/var/log"));
        assert_eq!(c.program("iwd"), SERVICES);
        assert_eq!(c.kernel(), KERNEL);
        assert_eq!(c.logins(), LOGINS);
    }

    #[test]
    fn rules_stack() {
        let c = Config::parse(
            "[services]\nmax-size = \"1M\"\nkeep = 3\n[program.earlyoom]\nmax-size = 2048\n[program.noisy]\ndiscard = true\n[kernel]\nnew-file = \"week\"\nmax-size = \"unlimited\"\n",
        )
        .unwrap();
        assert_eq!(c.program("iwd"), Limits { max_size: 1 << 20, new_file: NewFile::Never, keep: 3, discard: false });
        assert_eq!(c.program("earlyoom").max_size, 2048);
        assert_eq!(c.program("earlyoom").keep, 3);
        assert!(c.program("noisy").discard);
        assert_eq!(c.kernel().new_file, NewFile::Week);
        assert_eq!(c.kernel().max_size, u64::MAX);
    }

    #[test]
    fn sizes() {
        let size = |t: &str| Size::try_from(RawSize::Text(t.into()));
        assert_eq!(size("500K"), Ok(Size(500 << 10)));
        assert_eq!(size("1.5 MiB"), Ok(Size(3 << 19)));
        assert_eq!(size("2g"), Ok(Size(2 << 30)));
        assert_eq!(size("12"), Ok(Size(12)));
        assert!(size("5 parsecs").is_err());
        assert!(size("").is_err());
    }

    #[test]
    fn mistakes_are_refused() {
        assert!(Config::parse("[services]\nmax-sise = 5\n").is_err());
        assert!(Config::parse("[kernel]\ndiscard = true\n").is_err());
        assert!(Config::parse("directory = \"logs\"\n").is_err());
        assert!(Config::parse("[kernel]\nnew-file = \"hourly\"\n").is_err());
        assert!(Config::parse("[[other]]\npath = \"/var/log/wtmp\"\n").is_err());
    }
}
