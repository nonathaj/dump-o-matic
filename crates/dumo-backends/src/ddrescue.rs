//! GNU ddrescue adapter: imaging a disc that a ripping tool could not get through.
//!
//! ddrescue copies what reads, skips what does not, and keeps a map file saying which is
//! which, so a later pass picks up only the gaps. The map, not the exit status, is the
//! record of how much of the disc made it into the image: ddrescue exits 0 with
//! unreadable sectors left blank, which is its job.
//!
//! The drive is the input and is only ever read; the image and map are the outputs.

use crate::{BackendError, Result};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};

const TOOL: &str = "ddrescue";
/// A DVD or Blu-ray sector.
const SECTOR: u32 = 2048;

/// One pass over the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// Copy everything that reads, skipping past errors without retrying them. Fast,
    /// and on a sound disc the only pass needed.
    Copy,
    /// Go back over what the copy skipped: trim and scrape the edges of each bad
    /// area, then retry what is left this many times.
    Retry(u32),
}

/// How a stretch of the disc stands, per the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Rescued,
    NotTried,
    NotTrimmed,
    NotScraped,
    Bad,
}

impl Status {
    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '+' => Self::Rescued,
            '?' => Self::NotTried,
            '*' => Self::NotTrimmed,
            '/' => Self::NotScraped,
            '-' => Self::Bad,
            _ => return None,
        })
    }
}

/// A stretch of the disc, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub pos: u64,
    pub size: u64,
    pub status: Status,
}

/// What a map file says of the image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Map {
    pub blocks: Vec<Block>,
}

impl Map {
    /// The size the map covers: the disc, once a pass has reached its end.
    pub fn size(&self) -> u64 {
        self.blocks.last().map(|b| b.pos + b.size).unwrap_or(0)
    }

    pub fn rescued(&self) -> u64 {
        self.blocks
            .iter()
            .filter(|b| b.status == Status::Rescued)
            .map(|b| b.size)
            .sum()
    }

    /// Stretches not read, merged where they touch, as (offset, length) in bytes. They
    /// are zeros in the image.
    pub fn unread(&self) -> Vec<(u64, u64)> {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for b in self.blocks.iter().filter(|b| b.status != Status::Rescued) {
            match runs.last_mut() {
                Some(last) if last.0 + last.1 == b.pos => last.1 += b.size,
                _ => runs.push((b.pos, b.size)),
            }
        }
        runs
    }

    pub fn is_complete(&self) -> bool {
        !self.blocks.is_empty() && self.unread().is_empty()
    }
}

/// Parse a ddrescue map file.
///
/// Comment lines start with `#`. The first line that is not one is the current
/// position and pass; every line after it is `pos size status`, in hex.
pub fn parse_map(text: &str) -> Map {
    let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok();
    let mut map = Map::default();
    let mut seen_status_line = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !seen_status_line {
            seen_status_line = true;
            continue;
        }
        let mut f = line.split_whitespace();
        let (Some(pos), Some(size), Some(status)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let (Some(pos), Some(size), Some(status)) = (
            hex(pos),
            hex(size),
            status.chars().next().and_then(Status::from_char),
        ) else {
            continue;
        };
        map.blocks.push(Block { pos, size, status });
    }
    map
}

/// Read a map file from disk.
pub fn read_map(path: &Path) -> std::io::Result<Map> {
    Ok(parse_map(&std::fs::read_to_string(path)?))
}

/// Progress through a pass, from ddrescue's status display.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Progress {
    /// Percent of the disc rescued so far.
    pub percent: f64,
    pub read_errors: u64,
}

/// Pick a value out of ddrescue's status display, such as `pct rescued:   12.34%,`.
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = &line[line.find(name)? + name.len()..];
    rest.split(',').next().map(str::trim)
}

/// Update progress from one line of the status display.
pub fn parse_progress(line: &str, progress: &mut Progress) -> bool {
    let mut changed = false;
    if let Some(p) = field(line, "pct rescued:").and_then(|v| v.trim_end_matches('%').parse().ok()) {
        progress.percent = p;
        changed = true;
    }
    if let Some(n) = field(line, "read errors:").and_then(|v| v.parse().ok()) {
        progress.read_errors = n;
        changed = true;
    }
    changed
}

/// Strip the cursor movement ddrescue redraws its display with.
fn strip_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params final-byte
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// ddrescue's version line.
pub fn version() -> Result<String> {
    let out = Command::new(TOOL).arg("--version").output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotInstalled { tool: TOOL }
        } else {
            BackendError::Io { tool: TOOL, source: e }
        }
    })?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .ok_or(BackendError::Failed {
            tool: TOOL,
            detail: "no version output".into(),
        })
}

/// The arguments for one pass.
fn args(device: &str, image: &Path, map: &Path, pass: Pass) -> Vec<String> {
    let mut a = vec![format!("--sector-size={SECTOR}")];
    match pass {
        Pass::Copy => a.push("--no-scrape".into()),
        Pass::Retry(n) => a.push(format!("--retry-passes={n}")),
    }
    a.extend([
        device.to_string(),
        image.to_string_lossy().to_string(),
        map.to_string_lossy().to_string(),
    ]);
    a
}

/// Run one pass of ddrescue from `device` into `image`, keeping `map`. A later pass
/// with the same image and map carries on from where the map says it stands.
///
/// Returns the map as the pass left it.
pub fn image(
    device: &str,
    image: &Path,
    map: &Path,
    pass: Pass,
    mut on_progress: impl FnMut(&Progress),
    mut on_log: impl FnMut(&str),
) -> Result<Map> {
    let mut child = Command::new(TOOL)
        .args(args(device, image, map, pass))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                BackendError::NotInstalled { tool: TOOL }
            } else {
                BackendError::Io { tool: TOOL, source: e }
            }
        })?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    // Read stderr alongside, so a chatty failure cannot fill its pipe and stall the run.
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    // The display is redrawn in place with carriage returns and cursor movement; each
    // redraw is split back into its lines.
    let mut progress = Progress::default();
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut last_logged = String::new();
    loop {
        buf.clear();
        match reader.read_until(b'\r', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let chunk = strip_escapes(&String::from_utf8_lossy(&buf));
        let mut changed = false;
        for line in chunk.split('\n').map(|l| l.trim_end_matches('\r')) {
            changed |= parse_progress(line, &mut progress);
            // The status display redraws every second; the log keeps the lines that say
            // something else, such as which phase is running.
            let t = line.trim();
            if !t.is_empty() && !is_status_line(t) && t != last_logged {
                on_log(t);
                last_logged = t.to_string();
            }
        }
        if changed {
            on_progress(&progress);
        }
    }

    let status = child.wait().map_err(|e| BackendError::Io { tool: TOOL, source: e })?;
    let err_text = errors.join().unwrap_or_default();
    for l in err_text.lines().filter(|l| !l.trim().is_empty()) {
        on_log(l);
    }
    if !status.success() {
        let detail = err_text
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .unwrap_or_else(|| format!("exited with {status}"));
        return Err(BackendError::Failed { tool: TOOL, detail });
    }
    read_map(map).map_err(|e| BackendError::Io { tool: TOOL, source: e })
}

/// One of the lines ddrescue redraws every second.
fn is_status_line(t: &str) -> bool {
    ["ipos:", "opos:", "non-tried:", "rescued:", "pct rescued:", "time since last"]
        .iter()
        .any(|k| t.starts_with(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = "# Mapfile. Created by GNU ddrescue version 1.27\n\
        # Command line: ddrescue -b 2048 -n /dev/sr0 disc.iso disc.map\n\
        # current_pos  current_status  current_pass\n\
        0x1EBF50000     +               1\n\
        #      pos        size  status\n\
        0x00000000  0x1EBF5B000  +\n";

    #[test]
    fn a_clean_map_is_complete() {
        let m = parse_map(CLEAN);
        assert_eq!(m.size(), 0x1EBF5B000);
        assert_eq!(m.rescued(), 8_253_714_432);
        assert!(m.is_complete());
        assert!(m.unread().is_empty());
    }

    #[test]
    fn unread_stretches_are_merged_where_they_touch() {
        let m = parse_map(
            "0x0 ? 1\n0x0 0x1000 +\n0x1000 0x800 -\n0x1800 0x800 /\n0x2000 0x1000 +\n0x3000 0x800 ?\n",
        );
        assert!(!m.is_complete());
        assert_eq!(m.unread(), vec![(0x1000, 0x1000), (0x3000, 0x800)]);
        assert_eq!(m.rescued(), 0x2000);
        assert_eq!(m.size(), 0x3800);
    }

    #[test]
    fn an_empty_map_is_not_complete() {
        assert!(!parse_map("").is_complete());
    }

    #[test]
    fn progress_is_read_from_the_status_display() {
        let mut p = Progress::default();
        let line = strip_escapes(
            "\x1b[A\x1b[Apct rescued:   42.50%, read errors:        3,  remaining time:  6m",
        );
        assert!(parse_progress(&line, &mut p));
        assert_eq!(p, Progress { percent: 42.5, read_errors: 3 });
        assert!(!parse_progress("Copying non-tried blocks... Pass 1 (forwards)", &mut p));
    }

    #[test]
    fn a_copy_pass_skips_scraping_and_a_retry_pass_retries() {
        let a = args("/dev/sr0", Path::new("d.iso"), Path::new("d.map"), Pass::Copy);
        assert_eq!(a, ["--sector-size=2048", "--no-scrape", "/dev/sr0", "d.iso", "d.map"]);
        let a = args("/dev/sr0", Path::new("d.iso"), Path::new("d.map"), Pass::Retry(2));
        assert_eq!(a[1], "--retry-passes=2");
    }
}
