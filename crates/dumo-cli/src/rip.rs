//! The `rip` command: Stage 2, disc to staging.
//!
//! Conservative by construction:
//!
//! - Pre-flight space check refuses to start rather than filling the disk.
//! - A fresh job directory per rip; never reuses or overwrites one.
//! - Every artifact is hashed after writing, and the hashes are recorded in the job
//!   manifest. Nothing later in the pipeline may delete a source without them.
//! - The disc is never modified, and nothing outside the staging root is touched.

use anyhow::{bail, Context, Result};
use dumo_backends::{makemkv, redumper, BackendError};
use dumo_core::config::{self, Config};
use dumo_core::job::{self, Artifact, Job, JobStage};
use dumo_core::{hash, MediaKind, Rescue, TitleInfo};
use std::io::Write;
use crate::rescue;
use std::path::{Path, PathBuf};

/// Titles shorter than this are skipped by default: on a DVD they are menus, logos, and
/// transition stingers rather than content.
const DEFAULT_MIN_LENGTH_SECS: u32 = 300;

/// How many times a disc is scanned, at most, while its scans meet read errors.
const SCAN_ATTEMPTS: u32 = 3;

pub struct RipArgs {
    pub device: Option<String>,
    /// A disc image to rip instead of a drive: one `ddrescue` made of a disc whose
    /// damage stops a rip from the drive.
    pub image: Option<PathBuf>,
    pub title: Option<u32>,
    pub min_length: u32,
    pub dry_run: bool,
    pub assume_yes: bool,
    pub keep_play_all: bool,
    /// Open the tray once the disc is ripped, so the next one can go in.
    pub eject: bool,
    /// When MakeMKV cannot rip a title from the drive, image the disc and rip the rest
    /// from the image, rather than stopping there.
    pub rescue: bool,
    pub config_file: Option<PathBuf>,
}

impl Default for RipArgs {
    fn default() -> Self {
        Self {
            device: None,
            image: None,
            title: None,
            min_length: DEFAULT_MIN_LENGTH_SECS,
            dry_run: false,
            assume_yes: false,
            keep_play_all: false,
            eject: true,
            rescue: true,
            config_file: None,
        }
    }
}

/// Rip the disc in a drive. Returns the job id, so a caller driving the whole pipeline
/// knows which job to carry forward.
///
/// When the rip completes cleanly the tray is opened, so the next disc can go in. A rip
/// that failed, or was only a dry run, leaves the disc where it is.
pub fn run(mut args: RipArgs) -> Result<Option<String>> {
    // An image needs no drive, so there is none to claim or eject.
    if args.image.is_some() {
        return rip_disc(args);
    }
    let device = match args.device.clone() {
        Some(d) => d,
        None => dumo_drives::enumerate_drives()
            .context("enumerating drives")?
            .first()
            .map(|d| d.path.clone())
            .context("no optical drives found")?,
    };
    args.device = Some(device.clone());
    let (eject, dry_run, config_file) = (args.eject, args.dry_run, args.config_file.clone());

    // Held until the disc is out: two rips of one drive would fight over it, and a
    // `watch` must not start on a disc that a `rip` typed by hand is already reading.
    let _lock = lock_drive(&Config::load(config_file.as_deref())?, &device)?;
    let job_id = rip_disc(args)?;

    if let (true, false, Some(id)) = (eject, dry_run, job_id.as_ref()) {
        let cfg = Config::load(config_file.as_deref())?;
        let ripped = Job::load(&cfg.staging.job_dir(id))
            .map(|j| j.stage == JobStage::Ripped)
            .unwrap_or(false);
        if ripped {
            match dumo_drives::eject(&device) {
                Ok(()) => println!("Ejected {device}."),
                Err(e) => eprintln!("Could not eject {device}: {e}. Eject it by hand."),
            }
        }
    }
    Ok(job_id)
}

/// Claim a drive for one rip, or refuse if another process has it.
///
/// An advisory lock on a file in the staging root, named for the drive; the kernel lets
/// go of it when the holder exits, however it exits, so a crash leaves nothing stale.
fn lock_drive(cfg: &Config, device: &str) -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let name = Path::new(device)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "drive".into());
    let path = cfg.staging.root.join(format!(".rip-{name}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another rip is already using {device}");
    }
    Ok(file)
}

fn rip_disc(args: RipArgs) -> Result<Option<String>> {
    let cfg = Config::load(args.config_file.as_deref())?;

    // Configuration must be sound before we touch a disc.
    let checks = config::check(&cfg);
    let errors: Vec<_> = checks
        .iter()
        .filter(|c| c.level == config::CheckLevel::Error)
        .collect();
    if !errors.is_empty() {
        for e in &errors {
            eprintln!("config error: {} — {}", e.subject, e.detail);
        }
        bail!("configuration is not usable; run 'dump-o-matic config check'");
    }

    let device = match (&args.image, args.device.clone()) {
        (Some(image), _) => image.to_string_lossy().to_string(),
        (None, Some(d)) => d,
        (None, None) => dumo_drives::enumerate_drives()
            .context("enumerating drives")?
            .first()
            .map(|d| d.path.clone())
            .context("no optical drives found")?,
    };

    // --- Stage 1: probe, so the job records what the disc looked like going in ---
    println!("Probing {device} ...");
    let probe = match &args.image {
        Some(image) => dumo_drives::probe_image(image),
        None => dumo_drives::probe_disc(&device),
    }
    .with_context(|| format!("probing {device}"))?;
    println!(
        "  {} — {}",
        probe.content.kind,
        probe.content.title_guess.as_deref().unwrap_or("no title")
    );

    // Route to the backend that suits the medium.
    match probe.content.kind {
        MediaKind::DvdVideo | MediaKind::BluRayVideo => {}
        // An audio CD goes through redumper too: it corrects the drive's read offset and
        // checks C2 errors, which cdparanoia does not, and its per-track .bin/.cue output
        // is the lossless archival record the MP3s are later encoded from.
        MediaKind::GameDisc | MediaKind::Data | MediaKind::AudioCd if args.image.is_some() => bail!(
            "an image is ripped only when it is of a video disc; this one looks like {}",
            probe.content.kind
        ),
        MediaKind::GameDisc | MediaKind::Data | MediaKind::AudioCd => {
            return rip_game(&cfg, &device, &probe, &args);
        }
        // Refused rather than attempted: redumper supports Xbox discs, but only through
        // a drive whose firmware exposes the security sector. Ripping what this drive
        // can see would yield the warning clip under a game's name.
        MediaKind::Xbox360GameDisc => bail!(
            "this is an Xbox 360 disc and only its video partition is readable here. The \
             game is outside the addressable area, so any dump from this drive would \
             contain the warning clip, not the game. Dumping it needs a Kreon-firmware \
             drive (TSSTcorp SH-D162C/D163A/D163B)."
        ),
        MediaKind::XboxGameDisc => bail!(
            "this is an original Xbox disc and only its video partition is readable here. \
             The game is in an XDVDFS partition outside the addressable area, so any dump \
             from this drive would contain the warning clip, not the game. Dumping it needs \
             a Kreon-firmware drive (TSSTcorp SH-D162C/D163A/D163B) or a dump taken from a \
             softmodded console."
        ),
        other => bail!(
            "no backend for {other} yet. Video discs use MakeMKV; game, data and audio \
             discs use redumper."
        ),
    }

    // --- Scan titles ---
    let backend_version = makemkv::version().context("checking makemkvcon")?;
    println!("Backend: {backend_version}");

    let source = match &args.image {
        Some(image) => makemkv::Source::Image(image.clone()),
        None => makemkv::Source::Disc(
            makemkv::find_disc_index(&device).with_context(|| format!("locating {device} in MakeMKV"))?,
        ),
    };

    println!("Scanning titles (this reads the whole disc structure) ...");
    let mut scan = makemkv::scan(&source, args.min_length).context("scanning disc")?;
    // A read error during the scan can make MakeMKV leave out a title it cannot follow,
    // and whether it does varies from one read to the next. So a troubled scan is
    // repeated, keeping whichever found the most titles.
    let mut attempts = 1;
    while scan.read_trouble && attempts < SCAN_ATTEMPTS {
        attempts += 1;
        println!(
            "  the scan met read errors, which can hide a title; scanning again \
             ({attempts} of {SCAN_ATTEMPTS}) ..."
        );
        let again = makemkv::scan(&source, args.min_length).context("scanning disc")?;
        if again.titles.len() >= scan.titles.len() {
            scan = again;
        }
    }
    if scan.read_trouble {
        println!(
            "  WARNING: every scan met read errors, so a title may be missing below.\n  \
             Cleaning the disc and ripping again may recover it."
        );
    }

    if scan.titles.is_empty() {
        bail!(
            "no titles at least {}s long; lower --min-length to include shorter titles",
            args.min_length
        );
    }

    let selected: Vec<u32> = match args.title {
        Some(t) => {
            if !scan.titles.iter().any(|x| x.index == t) {
                bail!("no title with index {t}");
            }
            vec![t]
        }
        None => select_titles(&scan.titles, args.keep_play_all),
    };

    println!();
    println!("Titles found:");
    for t in &scan.titles {
        let mark = if selected.contains(&t.index) { "*" } else { " " };
        println!(
            "  {mark} {:>2}. {:>9}  {:>8}  {} chapter(s)  -> {}",
            t.index,
            t.duration_hms(),
            human_size(t.estimated_bytes),
            t.chapters,
            t.output_name
        );
    }

    // --- Build the job ---
    // A Blu-ray usually has no volume label the probe can read, but MakeMKV names the
    // disc from its own metadata. Recorded as the probe's title guess so identify has
    // something to search for, with evidence saying where it came from.
    let probe = with_disc_name(probe, scan.disc_name.as_deref());
    let label = probe.content.title_guess.clone();
    let job_id = job::new_job_id(label.as_deref());
    let job_dir = cfg.staging.job_dir(&job_id);
    let raw_dir = cfg.staging.job_raw_dir(&job_id);

    let mut job = Job::new(job_id.clone(), device.clone());
    job.probe = Some(probe.clone());
    job.titles = scan.titles.clone();
    job.selected_titles = selected.clone();
    job.backend = Some(backend_version.clone());

    let estimated = job.estimated_bytes();

    // --- Pre-flight space check ---
    println!();
    println!("Job:       {job_id}");
    println!("Staging:   {}", raw_dir.display());
    println!("Estimated: {} for {} title(s)", human_size(estimated), selected.len());

    match config::filesystem_free_bytes(&cfg.staging.root) {
        Some((free, _total)) => {
            let headroom = cfg.staging.min_free_headroom_gb * 1_000_000_000;
            let required = estimated.saturating_add(headroom);
            println!(
                "Free:      {} (need {} incl. {} GB headroom)",
                human_size(free),
                human_size(required),
                cfg.staging.min_free_headroom_gb
            );
            if free < required {
                bail!(
                    "not enough space: {} free, need {}. Free space or lower \
                     staging.min_free_headroom_gb.",
                    human_size(free),
                    human_size(required)
                );
            }
        }
        None => {
            // Unknown is not the same as sufficient; require an explicit override.
            if !args.assume_yes {
                bail!(
                    "cannot determine free space on {}; re-run with --yes to proceed anyway",
                    cfg.staging.root.display()
                );
            }
            println!("Free:      unknown (proceeding because --yes was given)");
        }
    }

    // An image can be corrected where a disc cannot. Checked now, so a dry run says so.
    let image_gaps = match (&args.image, probe.content.kind) {
        (Some(image), MediaKind::DvdVideo) => {
            let mut f = std::fs::File::open(image).with_context(|| format!("opening {}", image.display()))?;
            dumo_drives::find_stc_gaps(&mut f).context("reading the image's navigation")?.len()
        }
        _ => 0,
    };
    if image_gaps > 0 {
        println!(
            "Image:     {image_gaps} cell(s) restart their clock without the STC discontinuity \
             flag, which stops MakeMKV; a corrected copy is ripped instead"
        );
    }

    if args.dry_run {
        println!();
        println!("Dry run: would create {} and rip {} title(s).", job_dir.display(), selected.len());
        println!("Nothing was written.");
        return Ok(None);
    }

    if !args.assume_yes && !confirm("Proceed with rip?")? {
        println!("Aborted; nothing was written.");
        return Ok(None);
    }

    // --- Rip ---
    Job::create_dir(&job_dir)?;
    std::fs::create_dir_all(&raw_dir)?;
    std::fs::create_dir_all(cfg.staging.logs_dir())?;

    job.stage = JobStage::Ripping;
    job.save(&job_dir)?;

    let log_path = cfg.staging.logs_dir().join(format!("{job_id}.log"));
    let mut log = std::fs::File::create(&log_path)?;

    let started = std::time::Instant::now();

    // A disc image given by hand: recorded as the source, and corrected on a copy in the
    // job where its navigation would stop MakeMKV.
    let mut source = source;
    if let Some(image) = &args.image {
        let mut rescue = Rescue {
            reason: "ripped from an image given with --image".into(),
            image: image.canonicalize().unwrap_or_else(|_| image.clone()).to_string_lossy().to_string(),
            bytes: std::fs::metadata(image).map(|m| m.len()).unwrap_or(0),
            ..Rescue::default()
        };
        // ddrescue's map beside it, when there is one, says what was never read.
        if let Ok(map) = dumo_backends::ddrescue::read_map(&image.with_extension("map")) {
            if map.size() > 0 {
                rescue.map = image.with_extension("map").to_string_lossy().to_string();
                rescue.unread = map.unread();
                rescue::report_unread(&rescue);
            }
        }
        if image_gaps > 0 {
            println!();
            println!("Correcting the image's navigation ...");
            let rip_from = rescue::correct_image(image, &job_dir, &mut rescue)?;
            source = makemkv::Source::Image(rip_from);
        }
        rescue.titles_from_image = scan
            .titles
            .iter()
            .filter(|t| selected.contains(&t.index))
            .map(|t| t.output_name.clone())
            .collect();
        job.rescue = Some(rescue);
        job.save(&job_dir)?;
    }

    let rip_result = match rip_titles(&source, &selected, &raw_dir, args.min_length, &mut log) {
        Ok(()) => Ok(()),
        Err((done, e)) if args.rescue && args.image.is_none() && rescuable(&e) => rip_from_image(
            &cfg,
            &args,
            &device,
            &mut job,
            (&job_dir, &raw_dir),
            &scan.titles,
            (&selected[..done], selected[done]),
            &e,
            &mut log,
        ),
        Err((_, e)) => Err(e),
    };

    if let Err(e) = rip_result {
        job.stage = JobStage::Failed;
        job.error = Some(format!("{e:#}"));
        job.save(&job_dir)?;
        eprintln!();
        eprintln!("Rip failed: {e}");
        eprintln!("Partial output left in {} for inspection.", raw_dir.display());
        eprintln!("Backend log: {}", log_path.display());
        eprintln!("Nothing was deleted.");
        return Err(e);
    }

    // --- Hash every artifact ---
    println!();
    println!("Hashing artifacts ...");
    let mut artifacts = Vec::new();
    for entry in std::fs::read_dir(&raw_dir)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        print!("  {name} ... ");
        let _ = std::io::stdout().flush();

        let (sha256, bytes) = hash::sha256_file(&path)
            .with_context(|| format!("hashing {}", path.display()))?;
        println!("{}  {}", human_size(bytes), &sha256[..16]);

        artifacts.push(Artifact {
            relative_path: relative_to(&path, &job_dir),
            bytes,
            sha256,
            hashed_at: unix_now(),
        });
    }

    if artifacts.is_empty() {
        job.stage = JobStage::Failed;
        job.error = Some("backend reported success but produced no files".into());
        job.save(&job_dir)?;
        bail!("backend reported success but produced no output files");
    }

    job.artifacts = artifacts;
    job.stage = JobStage::Ripped;
    job.save(&job_dir)?;

    println!();
    println!(
        "Ripped {} file(s), {} in {}.",
        job.artifacts.len(),
        human_size(job.total_artifact_bytes()),
        fmt_elapsed(started.elapsed())
    );
    println!("Job:      {}", job_dir.display());
    println!("Manifest: {}", job_dir.join(job::MANIFEST_NAME).display());
    if let Some(r) = &job.rescue {
        // Only the images in the job; one given with --image is the operator's own.
        for image in r.images().into_iter().filter(|i| !Path::new(i).is_absolute()) {
            println!(
                "Image:    {} ({}), kept until `clean --discard-unfiled` once the titles are filed",
                job_dir.join(image).display(),
                human_size(r.bytes)
            );
        }
        if r.unread_bytes() > 0 {
            println!(
                "WARNING:  {} of the disc never read; watch the titles before filing them.",
                human_size(r.unread_bytes())
            );
        }
    }
    println!();
    println!("The disc has not been modified and nothing has been deleted.");
    println!("Next: dump-o-matic identify {job_id}");
    println!("      or --set with the other discs of a box set, to solve them together.");

    Ok(Some(job_id))
}

/// Choose the titles to rip: all of them, less a play-all.
///
/// A play-all title duplicates the episodes it concatenates, so ripping it doubles the
/// disk cost of the disc for no unique content — and hands identification a title that
/// matches no episode.
fn select_titles(titles: &[TitleInfo], keep_play_all: bool) -> Vec<u32> {
    let play_all = dumo_identify::playall::detect(titles);
    match (&play_all, keep_play_all) {
        (Some(p), false) => {
            println!("Skipping title {}: {}", p.index, p.evidence());
            println!(
                "  saves {:.2} GB; pass --keep-play-all to rip it anyway",
                p.estimated_bytes as f64 / 1e9
            );
            titles.iter().filter(|t| t.index != p.index).map(|t| t.index).collect()
        }
        (Some(p), true) => {
            println!(
                "Keeping title {} despite looking like a play-all (--keep-play-all)",
                p.index
            );
            titles.iter().map(|t| t.index).collect()
        }
        (None, _) => titles.iter().map(|t| t.index).collect(),
    }
}

/// Rip each title in turn into `raw_dir`. On failure, how many were ripped before it,
/// and the error.
fn rip_titles(
    source: &makemkv::Source,
    titles: &[u32],
    raw_dir: &Path,
    min_length: u32,
    log: &mut std::fs::File,
) -> std::result::Result<(), (usize, anyhow::Error)> {
    let mut last_render = std::time::Instant::now();
    for (n, title) in titles.iter().enumerate() {
        println!();
        println!("Ripping title {title} ({} of {}) ...", n + 1, titles.len());
        makemkv::rip(
            source,
            &[*title],
            raw_dir,
            min_length,
            |p| {
                // Throttle redraws; MakeMKV emits progress very frequently.
                if last_render.elapsed().as_millis() < 250 {
                    return;
                }
                last_render = std::time::Instant::now();
                match p.fraction {
                    Some(f) => print!("\r  {:<40} {:>5.1}%", truncate(&p.operation, 40), f * 100.0),
                    None => print!("\r  {:<40}       ", truncate(&p.operation, 40)),
                }
                let _ = std::io::stdout().flush();
            },
            |line| {
                let _ = writeln!(log, "{line}");
            },
        )
        .map_err(|e| (n, anyhow::Error::from(e)))?;
        println!("\r  done{:<45}", "");
    }
    Ok(())
}

/// A failure an image might get past: MakeMKV ran and gave up on the title. Not one
/// where it could not run at all.
fn rescuable(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<BackendError>(),
        Some(BackendError::Reported { .. } | BackendError::Failed { .. })
    )
}

/// After MakeMKV failed a title from the drive: image the disc, correct the image where
/// its navigation would stop MakeMKV again, and rip from it what the drive did not give.
///
/// The titles already ripped from the drive are kept, and not ripped twice: the image is
/// the same disc, so its titles carry the same names.
#[allow(clippy::too_many_arguments)]
fn rip_from_image(
    cfg: &Config,
    args: &RipArgs,
    device: &str,
    job: &mut Job,
    (job_dir, raw_dir): (&Path, &Path),
    disc_titles: &[TitleInfo],
    (done, failed): (&[u32], u32),
    error: &anyhow::Error,
    log: &mut std::fs::File,
) -> Result<()> {
    let name_of = |i: u32| {
        disc_titles
            .iter()
            .find(|t| t.index == i)
            .map(|t| t.output_name.clone())
            .unwrap_or_default()
    };
    let done_names: Vec<String> = done.iter().map(|&i| name_of(i)).collect();
    println!();
    println!("MakeMKV could not rip title {failed} from the drive: {error:#}");
    println!("Imaging the disc instead, to rip it from the image.");

    // What MakeMKV left of the failed title would be hashed in with the rest.
    let partial = raw_dir.join(name_of(failed));
    if partial.is_file() {
        let aside = job_dir.join("partial");
        std::fs::create_dir_all(&aside)?;
        std::fs::rename(&partial, aside.join(name_of(failed)))?;
        println!("  the drive's partial rip of title {failed} is set aside in {}", aside.display());
    }

    let remaining: u64 = disc_titles
        .iter()
        .filter(|t| job.selected_titles.contains(&t.index) && !done.contains(&t.index))
        .map(|t| t.estimated_bytes)
        .sum();
    let mut rescue = rescue::image_disc(
        cfg,
        device,
        job_dir,
        job.probe.as_ref().and_then(|p| p.capacity_bytes),
        remaining,
        &format!("MakeMKV failed title {failed} from the drive: {error:#}"),
        log,
    )?;
    job.rescue = Some(rescue.clone());
    job.save(job_dir)?;

    let image = job_dir.join(&rescue.image);
    let rip_from = if job.probe.as_ref().map(|p| p.content.kind) == Some(MediaKind::DvdVideo) {
        println!("Checking the image's navigation ...");
        rescue::correct_image(&image, job_dir, &mut rescue)?
    } else {
        image
    };
    job.rescue = Some(rescue.clone());
    job.save(job_dir)?;

    let source = makemkv::Source::Image(rip_from);
    println!("Scanning the image ...");
    let scan = makemkv::scan(&source, args.min_length).context("scanning the image")?;
    let wanted: Vec<u32> = match args.title {
        Some(t) => {
            let name = name_of(t);
            scan.titles.iter().filter(|x| x.output_name == name).map(|x| x.index).collect()
        }
        None => select_titles(&scan.titles, args.keep_play_all),
    };
    let todo: Vec<&TitleInfo> = scan
        .titles
        .iter()
        .filter(|t| wanted.contains(&t.index) && !done_names.contains(&t.output_name))
        .collect();
    if todo.is_empty() {
        bail!("the image has no title left to rip beyond what the drive already gave");
    }
    job.titles = scan.titles.clone();
    job.selected_titles = scan
        .titles
        .iter()
        .filter(|t| done_names.contains(&t.output_name) || todo.iter().any(|d| d.index == t.index))
        .map(|t| t.index)
        .collect();
    rescue.titles_from_image = todo.iter().map(|t| t.output_name.clone()).collect();
    job.rescue = Some(rescue);
    job.save(job_dir)?;

    let indices: Vec<u32> = todo.iter().map(|t| t.index).collect();
    rip_titles(&source, &indices, raw_dir, args.min_length, log)
        .map_err(|(_, e)| e.context("ripping from the image, after the drive failed"))
}

/// Rip a game or data disc with redumper, producing an archival image.
fn rip_game(
    cfg: &Config,
    device: &str,
    probe: &dumo_core::DiscProbe,
    args: &RipArgs,
) -> Result<Option<String>> {
    let backend_version = dumo_backends::redumper::version()
        .context("checking redumper (install it from https://github.com/superg/redumper)")?;
    println!("Backend: {backend_version}");

    let is_audio = probe.content.kind == MediaKind::AudioCd;
    if let Some(g) = &probe.game_serial {
        println!("Serial:  {} ({})", g.serial, g.platform);
    } else if is_audio {
        let id = probe.toc.as_ref().and_then(|t| t.musicbrainz_discid.as_deref());
        println!("Disc ID: {} (MusicBrainz)", id.unwrap_or("not computed"));
    } else {
        println!("Serial:  none found — this will be dumped as a generic data disc");
    }

    // The medium's own sector count is the size to plan for; a disc image is the whole
    // disc, unlike a video rip where only selected titles are copied.
    let estimated = probe.capacity_bytes.unwrap_or(0);

    let label = probe
        .game_serial
        .as_ref()
        .map(|g| format!("{}-{}", g.platform, g.serial))
        .or_else(|| probe.content.title_guess.clone())
        .or_else(|| is_audio.then(|| "audio-cd".to_string()));
    let job_id = job::new_job_id(label.as_deref());
    let job_dir = cfg.staging.job_dir(&job_id);
    let raw_dir = cfg.staging.job_raw_dir(&job_id);

    let mut job = Job::new(job_id.clone(), device.to_string());
    job.probe = Some(probe.clone());
    job.backend = Some(backend_version.clone());

    println!();
    println!("Job:       {job_id}");
    println!("Staging:   {}", raw_dir.display());
    println!("Estimated: {} (full disc image)", human_size(estimated));

    // redumper writes the image plus state/log sidecars; leave room for them.
    let overhead = estimated / 10;
    preflight_space(cfg, estimated.saturating_add(overhead), args.assume_yes)?;

    if args.dry_run {
        println!();
        println!(
            "Dry run: would create {} and dump the full disc.",
            job_dir.display()
        );
        println!("Nothing was written.");
        return Ok(None);
    }

    if !args.assume_yes && !confirm("Proceed with dump?")? {
        println!("Aborted; nothing was written.");
        return Ok(None);
    }

    Job::create_dir(&job_dir)?;
    std::fs::create_dir_all(&raw_dir)?;
    std::fs::create_dir_all(cfg.staging.logs_dir())?;

    job.stage = JobStage::Ripping;
    job.save(&job_dir)?;

    let log_path = cfg.staging.logs_dir().join(format!("{job_id}.log"));
    let mut log = std::fs::File::create(&log_path)?;

    // Name the image after the serial when we have one, so the raw output is already
    // meaningful; stage 3 still renames it to the full Redump convention.
    let image_name = probe
        .game_serial
        .as_ref()
        .map(|g| g.serial.clone())
        .unwrap_or_else(|| if is_audio { "audio" } else { "disc" }.to_string());

    let started = std::time::Instant::now();
    let mut last_render = std::time::Instant::now();

    println!();
    println!("Dumping (this reads every sector; errors are retried) ...");

    let result = dumo_backends::redumper::dump(
        device,
        &raw_dir,
        &image_name,
        // No override configured: let redumper measure the sector order rather than
        // assume it. Assuming is what made every sector of a CD fail.
        None,
        cfg.drives.read_offset,
        |p: &dumo_backends::redumper::DumpProgress| {
            if last_render.elapsed().as_millis() < 250 {
                return;
            }
            last_render = std::time::Instant::now();
            print!(
                "\r  {:>3}%  LBA {}/{}  errors: SCSI {} EDC {}   ",
                p.percent, p.current_lba, p.total_lba, p.scsi_errors, p.edc_errors
            );
            let _ = std::io::stdout().flush();
        },
        |line: &str| {
            let _ = writeln!(log, "{line}");
        },
        // Warnings are shown as they happen. Held to the end they are useless: an
        // unknown drive decides whether the dump can work at all.
        |w: &str| {
            println!("\r  {w:<70}");
        },
    );

    let outcome = match result {
        Ok(o) => o,
        Err(e) => {
            job.stage = JobStage::Failed;
            job.error = Some(e.to_string());
            job.save(&job_dir)?;
            eprintln!();
            eprintln!("Dump failed: {e}");
            eprintln!("Partial output left in {} for inspection.", raw_dir.display());
            eprintln!("Log: {}", log_path.display());
            eprintln!("Nothing was deleted.");
            return Err(e.into());
        }
    };
    println!("\r  done{:<50}", "");

    // --- Integrity gates -------------------------------------------------------
    // redumper exits successfully even when sectors failed to read, so a clean exit is
    // not sufficient evidence of an archival dump.
    let mut problems: Vec<String> = Vec::new();

    // What the image *should* measure. The shape (one .iso versus tiled .bin tracks)
    // follows from what redumper produced; the expected length comes from the TOC this
    // tool read off the drive itself, so the two are independent of each other.
    let expected_geometry = if outcome
        .files
        .iter()
        .any(|p| p.extension().map(|e| e == "cue").unwrap_or(false))
    {
        redumper::ExpectedGeometry::CdTracks {
            leadout_lba: probe.toc.as_ref().map(|t| u64::from(t.leadout_lba)).unwrap_or(0),
        }
    } else {
        redumper::ExpectedGeometry::Iso
    };

    match &outcome.state {
        Some(s) if !s.is_complete() => {
            let runs = s.interior_runs();
            problems.push(format!(
                "{} unreadable {}(s) inside the data, in {} run(s); first at {}",
                s.interior_bad(),
                s.unit_noun(),
                runs.len(),
                runs.first().map(|r| r.0).unwrap_or(0)
            ));
        }
        Some(_) => {}
        None => problems.push("no .state file; cannot verify every sector was read".into()),
    }
    if let Err(e) = redumper::verify_image_size(&outcome, expected_geometry) {
        problems.push(e);
    }

    for w in &outcome.warnings {
        println!("  note: {w}");
    }

    // Corrections are recovered errors, not damage. Report them so a flaky disc is
    // visible, but never fail the dump on them.
    if outcome.corrections_scsi > 0 || outcome.corrections_edc > 0 {
        println!(
            "  note: redumper corrected {} SCSI and {} EDC read error(s) by re-reading; \
             all sectors were ultimately recovered",
            outcome.corrections_scsi, outcome.corrections_edc
        );
    }
    if let Some(s) = &outcome.state {
        println!(
            "  {} of {} {}s read successfully",
            s.total_sectors - s.bad_sectors(),
            s.total_sectors,
            s.unit_noun()
        );
        // On a CD the lead-in and lead-out sit outside the emitted tracks and are often
        // unreachable. Say so plainly, so a clean dump does not look alarming.
        if s.edge_bad() > 0 && s.interior_bad() == 0 {
            println!(
                "  {} unread {}(s) are all in the lead-in/lead-out, outside the tracks; \
                 the track data is complete",
                s.edge_bad(),
                s.unit_noun()
            );
        }
    }
    // Record how the drive was configured: on raw CD reads the dump's correctness
    // depends on it entirely.
    if let Some(order) = &outcome.drive.sector_order {
        println!(
            "  drive sector order: {order}{}{}",
            if outcome.drive.auto_detected {
                " (measured)"
            } else {
                " (assumed)"
            },
            if outcome.drive.generic {
                ", drive not in redumper's database"
            } else {
                ""
            }
        );
    }
    let m = &outcome.metadata;
    if m.serial.is_some() || m.region.is_some() {
        println!(
            "  disc metadata: serial {}, region {}, version {}",
            m.serial.as_deref().unwrap_or("?"),
            m.region.as_deref().unwrap_or("?"),
            m.version.as_deref().unwrap_or("?")
        );
    }

    // --- Hash every produced file ---
    println!();
    println!("Hashing artifacts ...");
    let mut artifacts = Vec::new();
    for path in &outcome.files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        print!("  {name} ... ");
        let _ = std::io::stdout().flush();
        let (sha256, bytes) =
            hash::sha256_file(path).with_context(|| format!("hashing {}", path.display()))?;
        println!("{}  {}", human_size(bytes), &sha256[..16]);
        artifacts.push(Artifact {
            relative_path: relative_to(path, &job_dir),
            bytes,
            sha256,
            hashed_at: unix_now(),
        });
    }
    job.artifacts = artifacts;

    if !outcome.hashes.is_empty() {
        println!();
        println!("Redump-comparable hashes:");
        for h in &outcome.hashes {
            println!("  {}", h.name);
            println!("    size  {}", h.size);
            println!("    crc32 {}", h.crc32);
            println!("    md5   {}", h.md5);
            println!("    sha1  {}", h.sha1);
        }
    }

    if problems.is_empty() {
        job.stage = JobStage::Ripped;
        job.save(&job_dir)?;
        println!();
        println!(
            "Dumped {} file(s), {} in {}.",
            job.artifacts.len(),
            human_size(job.total_artifact_bytes()),
            fmt_elapsed(started.elapsed())
        );
        println!("Dump is clean: every sector read successfully and the image length");
        println!("matches the medium exactly.");
    } else {
        // Keep everything, but do not let an unclean dump pass as verified.
        job.stage = JobStage::Failed;
        job.error = Some(problems.join("; "));
        job.save(&job_dir)?;
        println!();
        println!("Dump completed but did NOT pass integrity checks:");
        for p in &problems {
            println!("  - {p}");
        }
        println!();
        println!("The image is kept at {} for inspection, and the job is", raw_dir.display());
        println!("marked failed so nothing downstream treats it as archival.");
        println!("Consider cleaning the disc and re-running, or 'redumper refine' to retry sectors.");
    }

    println!();
    println!("Job:      {}", job_dir.display());
    println!("Manifest: {}", job_dir.join(job::MANIFEST_NAME).display());
    println!("Log:      {}", log_path.display());
    println!("The disc has not been modified and nothing has been deleted.");

    if problems.is_empty() {
        println!();
        println!("Next: dump-o-matic identify {job_id}");
    }
    Ok(Some(job_id))
}

/// Shared pre-flight space check.
pub fn preflight_space(cfg: &Config, required_content: u64, assume_yes: bool) -> Result<()> {
    match config::filesystem_free_bytes(&cfg.staging.root) {
        Some((free, _)) => {
            let headroom = cfg.staging.min_free_headroom_gb * 1_000_000_000;
            let required = required_content.saturating_add(headroom);
            println!(
                "Free:      {} (need {} incl. {} GB headroom)",
                human_size(free),
                human_size(required),
                cfg.staging.min_free_headroom_gb
            );
            if free < required {
                bail!(
                    "not enough space: {} free, need {}",
                    human_size(free),
                    human_size(required)
                );
            }
            Ok(())
        }
        None => {
            if !assume_yes {
                bail!(
                    "cannot determine free space on {}; re-run with --yes to proceed anyway",
                    cfg.staging.root.display()
                );
            }
            println!("Free:      unknown (proceeding because --yes was given)");
            Ok(())
        }
    }
}

/// Fill in a missing title guess from the disc name MakeMKV reported.
///
/// Only when the probe found none: a volume label the probe read is the disc's own
/// statement and is kept. A blank name is no name.
fn with_disc_name(mut probe: dumo_core::DiscProbe, disc_name: Option<&str>) -> dumo_core::DiscProbe {
    if probe.content.title_guess.is_some() {
        return probe;
    }
    if let Some(name) = disc_name.map(str::trim).filter(|n| !n.is_empty()) {
        probe.content.title_guess = Some(name.to_string());
        probe
            .content
            .evidence
            .push(format!("no volume label; MakeMKV's disc name {name:?} used as title guess"));
    }
    probe
}

fn relative_to(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}

fn fmt_elapsed(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

pub fn human_size(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.0} MB", b / MB)
    }
}

pub fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dumo_core::{Confidence, ContentHint, DiscProbe};

    fn probe(title: Option<&str>) -> DiscProbe {
        let mut content = ContentHint::new(MediaKind::BluRayVideo, Confidence::Strong);
        content.title_guess = title.map(str::to_string);
        DiscProbe {
            device: "/dev/sr0".into(),
            profile: None,
            content,
            volume: None,
            toc: None,
            game_serial: None,
            capacity_bytes: None,
            root_entries: Vec::new(),
            probe_millis: 0,
        }
    }

    #[test]
    fn disc_name_fills_a_missing_title_guess() {
        let p = with_disc_name(probe(None), Some("The Substance"));
        assert_eq!(p.content.title_guess.as_deref(), Some("The Substance"));
        assert!(p.content.evidence.iter().any(|e| e.contains("MakeMKV")));
    }

    #[test]
    fn a_volume_label_wins_over_the_disc_name() {
        let p = with_disc_name(probe(Some("THE_THIN_RED_LINE")), Some("Something Else"));
        assert_eq!(p.content.title_guess.as_deref(), Some("THE_THIN_RED_LINE"));
        assert!(p.content.evidence.is_empty());
    }

    #[test]
    fn a_blank_disc_name_is_no_name() {
        let p = with_disc_name(probe(None), Some("  "));
        assert_eq!(p.content.title_guess, None);
    }
}
