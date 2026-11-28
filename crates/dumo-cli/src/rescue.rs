//! Imaging a video disc that MakeMKV could not rip from the drive, so it can be ripped
//! from the image instead.
//!
//! Two things stop a rip partway, and an image gets past both:
//!
//! - **Sectors the drive cannot read.** MakeMKV gives up on the title. ddrescue reads
//!   on past them, comes back to retry, and leaves what never reads as zeros, so the
//!   title rips with a glitch where the damage is instead of not at all.
//! - **A cell whose clock restarts without the disc saying so.** Nothing is wrong with
//!   the sectors, so no drive does better; the disc's IFO lacks the STC discontinuity
//!   flag on that cell, and MakeMKV fails the title there every time. An image can be
//!   corrected where a disc cannot: the flag is set on a copy of the image, and only
//!   where the disc's own navigation packs prove the clock jumps.
//!
//! The disc is only ever read. The image is kept as ddrescue made it; any correction is
//! made to a copy beside it, so the original read is never lost to a mistaken patch.

use anyhow::{bail, Context, Result};
use dumo_backends::ddrescue;
use dumo_core::config::Config;
use dumo_core::{fsops, hash, Rescue};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Retries of each unreadable sector, after the first pass has read all that it could.
const RETRY_PASSES: u32 = 2;

/// Where in a job its images are kept.
pub const IMAGE_DIR: &str = "image";

/// Image the disc in `device` into the job, returning the record of how it went.
///
/// `capacity` is the disc's size, for the space check: room is needed for the image
/// and for a corrected copy of it, as well as for `then_rip` bytes of titles.
pub fn image_disc(
    cfg: &Config,
    device: &str,
    job_dir: &Path,
    capacity: Option<u64>,
    then_rip: u64,
    reason: &str,
    log: &mut impl Write,
) -> Result<Rescue> {
    let version = ddrescue::version()
        .context("checking ddrescue, which images a disc MakeMKV cannot rip (install the gddrescue package)")?;
    println!("Backend: {version}");
    let capacity = capacity.unwrap_or(0);
    crate::rip::preflight_space(cfg, capacity.saturating_mul(2).saturating_add(then_rip), true)?;

    let dir = job_dir.join(IMAGE_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let (image, map) = (dir.join("disc.iso"), dir.join("disc.map"));
    let _ = writeln!(log, "--- imaging {device} with {version}: {reason}");

    let mut last_render = std::time::Instant::now();
    let mut pass = |p: ddrescue::Pass, label: &str, log: &mut dyn Write| {
        println!("  {label} ...");
        ddrescue::image(
            device,
            &image,
            &map,
            p,
            |pr| {
                if last_render.elapsed().as_millis() < 500 {
                    return;
                }
                last_render = std::time::Instant::now();
                print!("\r  {:>6.2}%  read errors: {:<6}", pr.percent, pr.read_errors);
                let _ = std::io::stdout().flush();
            },
            |line| {
                let _ = writeln!(log, "{line}");
            },
        )
        .map(|m| {
            println!("\r  done{:<40}", "");
            m
        })
    };
    let mut read = pass(ddrescue::Pass::Copy, "reading every sector that reads", log)?;
    if !read.is_complete() {
        println!(
            "  {} could not be read on the first pass; going back over it",
            crate::rip::human_size(read.size() - read.rescued())
        );
        read = pass(ddrescue::Pass::Retry(RETRY_PASSES), "retrying the unread sectors", log)?;
    }

    let rescue = Rescue {
        reason: reason.to_string(),
        image: format!("{IMAGE_DIR}/disc.iso"),
        map: format!("{IMAGE_DIR}/disc.map"),
        imaged_with: version,
        bytes: read.size(),
        unread: read.unread(),
        ..Rescue::default()
    };
    report_unread(&rescue);
    Ok(rescue)
}

/// Say how much of the disc made it into the image.
pub fn report_unread(rescue: &Rescue) {
    if rescue.unread.is_empty() {
        println!("  every sector read: the image is the whole disc");
        return;
    }
    println!(
        "  {} in {} stretch(es) could not be read and is zeros in the image; a title that \
         crosses it will glitch there. Watch it before filing.",
        crate::rip::human_size(rescue.unread_bytes()),
        rescue.unread.len()
    );
    for (pos, len) in rescue.unread.iter().take(5) {
        println!("    sectors {}–{}", pos / 2048, (pos + len) / 2048 - 1);
    }
}

/// Check a DVD image's navigation and, where a cell's clock restarts unflagged, set
/// the flag on a copy of the image in the job. Returns the image to rip.
pub fn correct_image(image: &Path, job_dir: &Path, rescue: &mut Rescue) -> Result<PathBuf> {
    let gaps = {
        let mut f = std::fs::File::open(image).with_context(|| format!("opening {}", image.display()))?;
        dumo_drives::find_stc_gaps(&mut f).context("reading the image's navigation")?
    };
    if gaps.is_empty() {
        println!("  its navigation is consistent; ripping it as it is");
        return Ok(image.to_path_buf());
    }

    println!(
        "  {} cell(s) restart their clock without the STC discontinuity flag, which is \
         where MakeMKV stops:",
        gaps.len()
    );
    let patches: Vec<String> = gaps.iter().map(describe).collect();
    for p in &patches {
        println!("    {p}");
    }

    let stem = image.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "disc".into());
    let relative = format!("{IMAGE_DIR}/{stem}-patched.iso");
    let patched = job_dir.join(&relative);
    println!("  setting it on a copy, {relative} (the image itself is kept as read) ...");
    let (sha256, _) = hash::sha256_file(image).with_context(|| format!("hashing {}", image.display()))?;
    fsops::copy_verified(image, &patched, &sha256).with_context(|| format!("copying to {}", patched.display()))?;

    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&patched)
        .with_context(|| format!("opening {}", patched.display()))?;
    for g in &gaps {
        for &at in &g.offsets {
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(at))?;
            f.read_exact(&mut b)?;
            if b[0] != g.category {
                bail!("byte {at} of the copy is {:#04x}, not the {:#04x} the image has", b[0], g.category);
            }
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&[g.fixed()])?;
        }
    }
    f.sync_all()?;
    drop(f);

    // Read the copy back from the start, as MakeMKV will: every gap must be gone.
    let left = {
        let mut f = std::fs::File::open(&patched)?;
        dumo_drives::find_stc_gaps(&mut f).context("re-reading the corrected copy")?
    };
    if !left.is_empty() {
        bail!("{} cell(s) still lack the flag after correcting the copy", left.len());
    }
    println!("  done; the copy's navigation now reads as consistent");
    rescue.patched_image = Some(relative);
    rescue.patches = patches;
    Ok(patched)
}

/// One line for a corrected cell, saying what proved it and what changed.
fn describe(g: &dumo_drives::StcGap) -> String {
    let at = g.offsets.iter().map(|o| o.to_string()).collect::<Vec<_>>().join(", ");
    format!(
        "{} PGC {} cell {}: picks up at {} after the cell before ends at {}; \
         category {:#04x} -> {:#04x} at byte {at}",
        g.ifo,
        g.pgc,
        g.cell,
        ptm(g.start_ptm),
        ptm(g.prev_end_ptm),
        g.category,
        g.fixed()
    )
}

/// A presentation time, in 90 kHz ticks, as h:mm:ss.cc.
fn ptm(ticks: u32) -> String {
    let cs = u64::from(ticks) / 900;
    format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_presentation_time_reads_as_a_clock() {
        assert_eq!(ptm(25_257), "0:00:00.28");
        assert_eq!(ptm(37_616_811), "0:06:57.96");
        assert_eq!(ptm(90_000 * 3_661), "1:01:01.00");
    }

    #[test]
    fn a_corrected_cell_says_what_proved_it() {
        let g = dumo_drives::StcGap {
            ifo: "VTS_01_0.IFO".into(),
            pgc: 1,
            cell: 3,
            prev_end_ptm: 37_616_811,
            start_ptm: 25_257,
            category: 0,
            offsets: vec![971_240, 5_148_756_456],
        };
        assert_eq!(
            describe(&g),
            "VTS_01_0.IFO PGC 1 cell 3: picks up at 0:00:00.28 after the cell before ends at \
             0:06:57.96; category 0x00 -> 0x02 at byte 971240, 5148756456"
        );
    }
}
