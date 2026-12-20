//! The `identify` command: Stage 3, work out what a staged job actually contains.
//!
//! Read-only. It hashes staged artifacts, matches them against datfiles, and prints the
//! proposed naming — it does not rename or move anything. Applying the result is a
//! separate, explicit step.

use anyhow::{bail, Context, Result};
use dumo_backends::chdman;
use dumo_core::config::Config;
use dumo_core::job::Job;
use dumo_core::{hash, Confidence, MediaKind};
use dumo_identify::{es_de_slug, DatfileSet};
use std::io::Write;
use std::path::PathBuf;

pub struct IdentifyArgs {
    /// Job id or fragment. Omit to identify every job.
    pub job: Option<String>,
    pub config_file: Option<PathBuf>,
    /// Move exactly-matched files into `ready/` under their canonical names.
    pub apply: bool,
    /// Search term for a video disc, overriding the guess from the volume label.
    pub show: Option<String>,
    /// Solve all matching video discs together as one set.
    pub set: bool,
    /// Permit filing a video identification, which is always inference.
    ///
    /// Separate from `apply` on purpose. `apply` files hash-exact matches and is safe to
    /// run unattended; this files a judgement call that no hash can confirm, so it must
    /// be asked for by name. `run` never sets it, which is what keeps "only exact
    /// matches are filed unattended" true by construction rather than by vigilance.
    pub accept_inferred: bool,
    /// For an audio CD whose disc ID several MusicBrainz releases share: which one.
    pub release: Option<String>,
    /// `TRACK=JOB`: read an audio CD's track from another rip of the same disc.
    pub take_tracks: Vec<String>,
    /// File an audio CD though some tracks match no AccurateRip pressing, tagging them.
    /// Like `accept_inferred`, asked for by name and never set by `run`.
    pub accept_inaccurate: bool,
    /// Hand-confirmed `TITLE=S00Enn` pairings for a bonus disc.
    pub assign: Vec<String>,
    /// File the episodes as a show of their own, under this name.
    pub as_show: Option<String>,
    /// Languages to keep for this run, on top of the configured ones (ISO 639-2).
    pub keep_languages: Vec<String>,
    /// Match every title against the series' specials, as on a bonus disc, whatever
    /// the label says.
    pub specials: bool,
    /// File a film in its own folder, as Plex wants it once it has extras.
    pub folder: bool,
    /// This disc holds the extras of the film named by `show`, not the film.
    pub extras_disc: bool,
    /// With `extras_disc`: the extras are of the series named by `show`, not a film.
    pub series: bool,
    /// `TITLE=Category/Name` for each title that is an extra of the film or series.
    pub extras: Vec<String>,
    /// `TITLE=TRACK[,TRACK]`: tracks of a film's titles to leave out, by hand.
    pub drop_tracks: Vec<String>,
    /// Place each title by reference subtitles alone, choosing freely among the
    /// season's episodes.
    pub by_reference: bool,
    /// File hand-assigned episodes though the reference subtitles contradict them.
    pub skip_reference_check: bool,
    /// Titles this many seconds or longer are content rather than extras; the analysis'
    /// own threshold when not given.
    pub min_length: Option<u32>,
}

/// What the operator has said about a film disc beyond its name.
#[derive(Default)]
pub struct MovieOptions {
    pub folder: bool,
    pub extras_disc: bool,
    /// The extras disc is a series', filed in the show's folder.
    pub series: bool,
    pub extras: Vec<String>,
    /// Tracks to leave out of a title as it is filed, by mkvmerge track id.
    pub drop_tracks: Vec<TrackDrop>,
    /// Not a film option: place a series disc's titles by reference subtitles alone.
    /// Carried here because it travels the same path to the video identifiers.
    pub by_reference: bool,
    /// Not a film option either: file a series disc's episodes as a show of their own.
    pub own_show: Option<String>,
    /// Languages to keep on top of the configured ones, for a film or series whose
    /// original language is not among them.
    pub keep_languages: Vec<String>,
    /// Not a film option either: a contradiction by the reference subtitles does not stop
    /// a series disc whose every title was placed by hand with `--assign`.
    pub skip_reference_check: bool,
    /// Not a film option either: the content threshold, for a series whose episodes are
    /// shorter than the analysis expects.
    pub min_length: Option<u32>,
}

/// The analysis' tunables, with the content threshold given on the command line.
fn analysis_params(min_length: Option<u32>) -> dumo_identify::video::AnalysisParams {
    let mut params = dumo_identify::video::AnalysisParams::default();
    if let Some(secs) = min_length {
        params.min_main_secs = f64::from(secs);
        params.max_extra_secs = f64::from(secs);
    }
    params
}

/// Tracks to leave out of one title, named by hand with `--drop-track`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDrop {
    pub title: String,
    pub tracks: Vec<u32>,
}

/// Parse `TITLE=TRACK[,TRACK]`.
fn parse_track_drop(spec: &str) -> Result<TrackDrop> {
    let Some((title, ids)) = spec.split_once('=') else {
        bail!("--drop-track {spec:?}: expected TITLE=TRACK, e.g. N1_t00.mkv=2");
    };
    let tracks = ids
        .split(',')
        .map(|n| n.trim().parse::<u32>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("--drop-track {spec:?}: tracks are numbers, e.g. 2 or 2,4"))?;
    let title = title.trim().trim_start_matches("raw/").to_string();
    if title.is_empty() || tracks.is_empty() {
        bail!("--drop-track {spec:?}: expected TITLE=TRACK, e.g. N1_t00.mkv=2");
    }
    Ok(TrackDrop { title, tracks })
}

pub fn run(args: IdentifyArgs) -> Result<()> {
    let cfg = Config::load(args.config_file.as_deref())?;
    let drop_tracks = args
        .drop_tracks
        .iter()
        .map(|s| parse_track_drop(s))
        .collect::<Result<Vec<_>>>()?;
    if !args.keep_languages.is_empty() && (args.set || args.by_reference) {
        bail!("--keep-language is for a film or a single disc; it cannot be combined with --set or --by-reference");
    }
    if args.skip_reference_check && (args.set || args.by_reference || args.assign.is_empty()) {
        bail!(
            "--skip-reference-check is for a single series disc whose titles you placed by hand: \
             give every title a --assign, and do not combine it with --set or --by-reference"
        );
    }
    if args.by_reference && !args.assign.is_empty() {
        bail!(
            "--by-reference places every title by its dialogue and takes no --assign; \
             to place titles by hand, leave out --by-reference"
        );
    }
    if !drop_tracks.is_empty() && (args.set || args.by_reference || args.specials || !args.assign.is_empty()) {
        bail!("--drop-track is for a film disc; it cannot be combined with --set, --by-reference, --specials or --assign");
    }

    let Some(dat_dir) = cfg.datfiles.redump_dir.clone() else {
        bail!(
            "no datfile directory configured.\n\
             Set datfiles.redump_dir in {} to a directory of Redump .dat files.",
            cfg.source_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "your config".into())
        );
    };

    print!("Loading datfiles from {} ... ", dat_dir.display());
    std::io::stdout().flush().ok();
    let set = DatfileSet::load_dir(&dat_dir)
        .with_context(|| format!("loading datfiles from {}", dat_dir.display()))?;

    if set.is_empty() {
        bail!("no .dat files found in {}", dat_dir.display());
    }
    println!("{} games across {} datfile(s)", set.game_count(), set.datfiles().len());
    for d in set.datfiles() {
        println!(
            "  {} ({} games{})",
            d.platform,
            d.games.len(),
            d.version
                .as_ref()
                .map(|v| format!(", {v}"))
                .unwrap_or_default()
        );
    }
    println!();

    let jobs_dir = cfg.staging.jobs_dir();
    if !jobs_dir.is_dir() {
        bail!("no jobs directory at {}", jobs_dir.display());
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&jobs_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    if let Some(filter) = &args.job {
        dirs.retain(|d| {
            d.file_name()
                .map(|n| n.to_string_lossy().contains(filter.as_str()))
                .unwrap_or(false)
        });
        if dirs.is_empty() {
            bail!("no job matching {filter:?}");
        }
    }

    if args.apply {
        println!("Apply mode: exact matches will be moved into {}", cfg.staging.ready_dir().display());
        println!();
    }

    if args.set {
        return solve_video_set(
            &dirs,
            &cfg,
            args.show.as_deref(),
            args.apply && args.accept_inferred,
            args.min_length,
        );
    }

    let movie = MovieOptions {
        folder: args.folder,
        extras_disc: args.extras_disc,
        series: args.series,
        extras: args.extras.clone(),
        drop_tracks: drop_tracks.clone(),
        by_reference: args.by_reference,
        own_show: args.as_show.clone(),
        keep_languages: args.keep_languages.iter().map(|l| l.trim().to_ascii_lowercase()).collect(),
        skip_reference_check: args.skip_reference_check,
        min_length: args.min_length,
    };
    for dir in dirs {
        identify_job(
            &dir,
            &set,
            &cfg,
            args.apply,
            args.show.as_deref(),
            args.accept_inferred,
            args.release.as_deref(),
            &args.assign,
            args.specials,
            &movie,
            &crate::music::AudioOptions {
                take_tracks: args.take_tracks.clone(),
                accept_inaccurate: args.accept_inaccurate,
            },
        )?;
        println!();
    }
    Ok(())
}

/// Where the bytes of a file we are about to file come from.
enum Source {
    /// An artifact sitting in the job directory, to be moved into place.
    Artifact { path: PathBuf, relative: String },
    /// Content rebuilt into Redump's canonical form rather than copied — a cue sheet,
    /// which names its track files and so cannot survive the rename unchanged. These
    /// bytes are only ever used after their digests have been checked against the
    /// datfile, so a reconstruction we got wrong is refused, not written.
    Reconstructed(Vec<u8>),
}

/// A file that has been identified and can be filed under its archival name.
struct Applicable {
    source: Source,
    sha256: String,
    m: dumo_identify::datfile::DatMatch,
}

fn identify_job(
    job_dir: &std::path::Path,
    set: &DatfileSet,
    cfg: &Config,
    apply: bool,
    show: Option<&str>,
    accept_inferred: bool,
    release: Option<&str>,
    assign: &[String],
    specials: bool,
    movie: &MovieOptions,
    audio: &crate::music::AudioOptions,
) -> Result<()> {
    let mut job = Job::load(job_dir)?;
    println!("Job {} ({})", job.id, job.stage);
    if let Some(r) = &job.rescue {
        if !r.titles_from_image.is_empty() {
            println!("  ripped from a disc image: {}", r.reason);
        }
        if r.unread_bytes() > 0 {
            println!(
                "  WARNING: {} of the disc never read and is blank in the image; a title \
                 ripped across it glitches there. Watch these before filing: {}",
                crate::rip::human_size(r.unread_bytes()),
                r.titles_from_image.join(", ")
            );
        }
    }

    // Content pulled off a storage device is identified from what the package says about
    // itself, not by matching a datfile, so it takes an entirely separate path.
    if job.device_source.is_some() {
        return identify_device_content(&mut job, job_dir, cfg, apply, accept_inferred);
    }

    let kind = job
        .probe
        .as_ref()
        .map(|p| p.content.kind)
        .unwrap_or(MediaKind::Unknown);

    // Datfile matching only applies to disc images. Video rips take an entirely
    // different (and fuzzy) identification path.
    if matches!(kind, MediaKind::DvdVideo | MediaKind::BluRayVideo) {
        return analyse_video(
            &job,
            job_dir,
            cfg,
            show,
            apply,
            accept_inferred,
            assign,
            specials,
            movie,
        );
    }
    if kind == MediaKind::AudioCd {
        return crate::music::identify_audio(
            &mut job,
            job_dir,
            cfg,
            apply,
            accept_inferred,
            release,
            audio,
        );
    }
    if !matches!(kind, MediaKind::GameDisc | MediaKind::Data) {
        println!("  {kind} — no identification path for this media type yet.");
        return Ok(());
    }

    // Only content files are worth matching; redumper's sidecars are not in datfiles.
    let candidates: Vec<_> = job
        .artifacts
        .iter()
        .filter(|a| {
            let p = a.relative_path.to_ascii_lowercase();
            p.ends_with(".iso") || p.ends_with(".bin") || p.ends_with(".cue")
        })
        .collect();

    if candidates.is_empty() {
        println!("  no disc images among the artifacts");
        return Ok(());
    }

    // Collected so a multi-file set is only applied once every file is accounted for.
    let mut applicable: Vec<Applicable> = Vec::new();

    for a in candidates {
        let path = job_dir.join(&a.relative_path);
        if !path.is_file() {
            println!("  {} — MISSING", a.relative_path);
            continue;
        }

        print!("  {} — hashing ... ", a.relative_path);
        std::io::stdout().flush().ok();
        let digests = hash::redump_digests(&path)
            .with_context(|| format!("hashing {}", path.display()))?;
        print!("\r  {} — sha1 {}\n", a.relative_path, digests.sha1);

        match set.find(&digests) {
            Some(m) => {
                // A hash can only collide with a size mismatch through corruption or a
                // datfile error; either way it is not a clean identification.
                if m.rom.size != digests.size {
                    println!(
                        "    WARNING: hash matched but size differs ({} vs {} in datfile)",
                        digests.size, m.rom.size
                    );
                    println!("    Treating as unidentified; this needs investigation.");
                    continue;
                }

                println!("    MATCH: {}", m.game.name);
                println!("      platform:   {}", m.platform);
                println!("      matched on: {} (exact)", m.matched_on);
                println!(
                    "      category:   {}",
                    m.game.category.as_deref().unwrap_or("unspecified")
                );
                println!("      datfile:    {}", file_name(&m.source));
                println!(
                    "      confidence: {}{}",
                    m.confidence,
                    if m.confidence.is_auto_acceptable() {
                        "  (eligible for unattended acceptance)"
                    } else {
                        "  (needs confirmation)"
                    }
                );

                if !m.is_complete_set() {
                    println!(
                        "      set:        {} files in the datfile; the rest are resolved below,\n                  \
                         and none are filed until every one is verified.",
                        m.game.roms.len()
                    );
                    for r in &m.game.roms {
                        println!("              - {}", r.name);
                    }
                }

                // Proposed destination: Redump filename inside the ES-DE platform dir.
                match es_de_slug(&m.platform) {
                    Some(slug) => {
                        println!("      proposed:   {slug}/{}", m.rom.name);
                        applicable.push(Applicable {
                            source: Source::Artifact {
                                path: path.clone(),
                                relative: a.relative_path.clone(),
                            },
                            sha256: a.sha256.clone(),
                            m,
                        });
                    }
                    None => {
                        println!(
                            "      proposed:   <unknown platform directory for {:?}>",
                            m.platform
                        );
                        println!(
                            "                  add a mapping before this can be filed."
                        );
                    }
                }
            }
            // A cue sheet naming redumper's file names cannot match a datfile that
            // names Redump's; that is expected, and reconstruct_cues handles it below.
            None if a.relative_path.to_ascii_lowercase().ends_with(".cue") => {
                println!("    no direct match — cue sheets name their track files, so");
                println!("      this one is rebuilt from the identified tracks instead.");
            }
            None => {
                println!("    NO MATCH in any loaded datfile.");
                println!("      This can mean: a disc Redump has not catalogued, a");
                println!("      different revision, a bad dump, or the wrong datfile set.");
                if let Some(g) = job.probe.as_ref().and_then(|p| p.game_serial.as_ref()) {
                    println!("      Disc reports serial {} ({})", g.serial, g.platform);
                }
                println!("      Confidence: {} — manual identification required.", Confidence::Unknown);
            }
        }
    }

    reconstruct_cues(&job, job_dir, &mut applicable);

    if apply {
        apply_matches(&mut job, job_dir, cfg, &applicable)?;
    } else if !applicable.is_empty() {
        println!("  (re-run with --apply to move these into ready/)");
    }

    Ok(())
}

/// How much of a title's subtitle track to read, in seconds.
///
/// Effectively all of it. Reading only the opening quarter-hour was measured to miss
/// what identifies an episode: on a season of a children's series, the monster a
/// synopsis names is introduced after the first act, and the opening minutes were
/// theme song and banter common to every episode.
const DIALOGUE_WINDOW_SECS: u32 = 4 * 3600;

/// Dialogue for one title as word counts, or `None` if it has no usable subtitle track.
/// A title's dialogue words, the "Episode N: Name" cards captioned in it, and whether
/// it is an audio commentary rather than an episode.
type Dialogue = (
    Option<std::collections::HashMap<String, u32>>,
    Vec<dumo_identify::cards::Card>,
    bool,
);

fn read_dialogue(path: &std::path::Path) -> Dialogue {
    let srt = match dumo_backends::subtitles::extract_text(path, DIALOGUE_WINDOW_SECS) {
        Ok(s) => s,
        Err(dumo_backends::BackendError::NotInstalled { tool }) => {
            // Said once per run: the reason every Blu-ray title after this one also
            // has no dialogue is the same.
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                println!();
                println!(
                    "  (subtitles here are pictures; reading them needs {tool}, which is \
                     not installed — e.g. `sudo apt install tesseract-ocr`)"
                );
            }
            return (None, Vec::new(), false);
        }
        Err(_) => return (None, Vec::new(), false),
    };
    let text = dumo_backends::subtitles::dialogue_text(&srt);
    let words = dumo_backends::subtitles::count_words(&text);
    // A handful of words is a stray forced-subtitle caption, not dialogue; scoring on it
    // would be worse than admitting we have no signal.
    (
        (words.len() >= 20).then_some(words),
        dumo_identify::cards::find(&text),
        dumo_identify::cards::is_commentary(&text),
    )
}

/// Where the contact sheets of a job's titles are written, inside its job directory.
const SHEETS_DIR: &str = "cards";

/// Read the title cards of the `silent` titles — those with no subtitles to read —
/// from their opening frames, and write a contact sheet of those minutes for each.
///
/// What OCR reads of a card is matched against the season's names later, by the
/// matcher; words read on every title are the series' own and are left out first. That
/// takes two titles or more: alone, a title's card cannot be told from its branding.
fn read_cards_on_screen(
    titles: &mut [dumo_identify::matching::DiscTitle],
    silent: &[(usize, std::path::PathBuf)],
    job_dir: &std::path::Path,
) {
    if silent.len() < 2 {
        return;
    }
    if !dumo_backends::ocr::available() {
        println!(
            "  ({} title(s) have no subtitles; reading their title cards needs tesseract, \
             which is not installed — e.g. `sudo apt install tesseract-ocr`)",
            silent.len()
        );
        return;
    }
    println!("  No subtitles on {} title(s); reading their title cards from the picture:", silent.len());
    let sheets = job_dir.join(SHEETS_DIR);
    let mut texts: Vec<Vec<String>> = Vec::new();
    for (i, path) in silent {
        print!("    {} ... ", titles[*i].name);
        std::io::stdout().flush().ok();
        let text = dumo_backends::frames::opening_text(path).unwrap_or_default();
        let sheet = sheets.join(
            std::path::Path::new(&titles[*i].name)
                .with_extension("png")
                .file_name()
                .unwrap_or_default(),
        );
        let sheet_made = std::fs::create_dir_all(&sheets).is_ok()
            && dumo_backends::frames::contact_sheet(path, &sheet).is_ok();
        println!(
            "{} frames read{}",
            text.len(),
            if sheet_made { ", contact sheet written" } else { "" }
        );
        texts.push(text);
    }
    let recurring = dumo_identify::cards::recurring_words(&texts);
    for ((i, _), text) in silent.iter().zip(&texts) {
        if let Some(card) = dumo_identify::cards::from_picture(text, &recurring) {
            titles[*i].cards.push(card);
        }
    }
    println!(
        "  Contact sheets of the opening {} minutes, to read a card the OCR could not: {}",
        dumo_backends::frames::WINDOW_SECS / 60,
        sheets.display()
    );
}

/// The episodes of `season` already filed under `show_folder` (`Name (Year)`) on any
/// destination that takes TV, found by the `SxxEyy` in their file names.
///
/// A disc's episodes follow those already on the shelf: the matcher cannot tell that a
/// disc 2 starts where disc 1 stopped when disc 1 held eight episodes and it assumes
/// five. The shelf can.
fn filed_episodes(cfg: &Config, show_folder: &str, season: u32) -> std::collections::BTreeSet<u32> {
    let tag = format!("S{season:02}E");
    let mut found = std::collections::BTreeSet::new();
    for dest in cfg.destinations.iter().filter(|d| d.accepts("tv")) {
        let dir = crate::migrate::destination_path(
            &dest.root,
            &format!("ready/tv/{show_folder}/Season {season:02}"),
        );
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if let Some(at) = name.find(&tag) {
                let digits: String = name[at + tag.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = digits.parse() {
                    found.insert(n);
                }
            }
        }
    }
    found
}

/// Leave out of each season the episodes already on the shelf, so that a disc is matched
/// against the ones still to come. Says so for any season it changes. Not done when
/// that would leave too few episodes for the disc's titles, or for a job already filed,
/// whose own episodes are the ones on the shelf. Returns whether any season changed.
fn without_filed_episodes(
    seasons: &mut [dumo_identify::tmdb::Season],
    cfg: &Config,
    show_folder: &str,
    titles: usize,
    job: &Job,
) -> bool {
    let mut changed = false;
    if job.stage == dumo_core::job::JobStage::Migrated || job.identification.is_some() {
        return changed;
    }
    for season in seasons.iter_mut() {
        let filed = filed_episodes(cfg, show_folder, season.number);
        if filed.is_empty() {
            continue;
        }
        let rest: Vec<_> = season
            .episodes
            .iter()
            .filter(|e| !filed.contains(&e.number))
            .cloned()
            .collect();
        if rest.len() < titles || rest.len() == season.episodes.len() {
            continue;
        }
        println!(
            "    season {}: {} of {} episodes are already filed, so this disc is matched \
             against the {} still to come",
            season.number,
            season.episodes.len() - rest.len(),
            season.episodes.len(),
            rest.len()
        );
        season.episodes = rest;
        changed = true;
    }
    changed
}

/// Describe a runtime difference, or say there was nothing to compare.
///
/// TMDB publishes no runtime for many documentary episodes, which used to surface as
/// "delta NaN min" — indistinguishable from a bug, and easy to read past. An unmeasured
/// pairing should look unmeasured.
fn delta_note(delta_mins: f64) -> String {
    if delta_mins.is_nan() {
        "no runtime published".to_string()
    } else {
        format!("delta {delta_mins:.0} min")
    }
}

/// Rebuild cue sheets into Redump's canonical form, completing CD sets.
///
/// A CD dump's `.cue` is generated text that names its track files. redumper names them
/// after the image and writes LF endings; Redump names them after the game and writes
/// CRLF. So a bit-perfect CD dump arrives with a cue matching no datfile entry, and
/// without this step every CD title would stay permanently "incomplete" and unfilable —
/// the `.bin` alone is never the whole set.
///
/// The rebuilt cue is *proposed*, not asserted: it is hashed and compared against the
/// datfile's own entry for that game. Only a byte-exact match is added, so if the
/// reconstruction is wrong in any way the set stays incomplete and nothing is filed.
/// Nothing in the job directory is modified — the archival dump is left as it was read.
fn reconstruct_cues(job: &Job, job_dir: &std::path::Path, applicable: &mut Vec<Applicable>) {
    // The cue can only be rebuilt once the track files have archival names to point at.
    let renames: Vec<(String, String)> = applicable
        .iter()
        .filter_map(|i| match &i.source {
            Source::Artifact { path, .. } => Some((
                path.file_name()?.to_string_lossy().to_string(),
                i.m.rom.name.clone(),
            )),
            Source::Reconstructed(_) => None,
        })
        .collect();
    if renames.is_empty() {
        return;
    }

    // Every matched track must belong to one game before rebuilding anything: a cue
    // spanning two different titles is a situation we do not understand well enough to
    // generate a file for.
    let Some(first) = applicable.first() else {
        return;
    };
    if applicable.iter().any(|i| i.m.game.name != first.m.game.name) {
        return;
    }
    let Some(cue_rom) = first
        .m
        .game
        .roms
        .iter()
        .find(|r| r.name.to_ascii_lowercase().ends_with(".cue"))
    else {
        return;
    };
    if applicable
        .iter()
        .any(|i| i.m.rom.name.eq_ignore_ascii_case(&cue_rom.name))
    {
        return; // Already accounted for.
    }

    let Some(src) = job
        .artifacts
        .iter()
        .find(|a| a.relative_path.to_ascii_lowercase().ends_with(".cue"))
    else {
        return;
    };
    let Ok(raw) = std::fs::read(job_dir.join(&src.relative_path)) else {
        return;
    };

    let rebuilt = dumo_identify::cue::retarget(&raw, &renames);
    let digests = hash::redump_digests_of(&rebuilt);

    println!("  {} — rebuilding as {}", src.relative_path, cue_rom.name);
    if digests.sha1 != cue_rom.sha1 || digests.size != cue_rom.size {
        println!("    the rebuilt cue does not match Redump's entry:");
        println!("      ours:   {} bytes, sha1 {}", digests.size, digests.sha1);
        println!("      redump: {} bytes, sha1 {}", cue_rom.size, cue_rom.sha1);
        println!("    leaving the set incomplete rather than filing a cue we invented.");
        return;
    }

    println!("    matches Redump exactly — the set is now complete.");
    applicable.push(Applicable {
        sha256: hash::sha256_of(&rebuilt),
        source: Source::Reconstructed(rebuilt),
        m: dumo_identify::datfile::DatMatch {
            rom: cue_rom.clone(),
            ..first.m.clone()
        },
    });
}

/// Pack a verified CD set into a single CHD, or return `Ok(None)` to file it as-is.
///
/// Why this exists at all is in [`dumo_backends::chdman`]: a `.cue`/`.bin` pair is the
/// right archival form but the wrong library form, and for `ps2` in particular the cue is
/// not even scanned. CHD is one file, read natively, and losslessly reversible.
///
/// That last property is the only reason this is allowed to replace the Redump files, so
/// it is proven rather than assumed. The CHD is extracted straight back out and every
/// track compared against the Redump SHA-1s the dump already matched. If anything
/// differs — or chdman is missing, or the round-trip fails — nothing is filed as a CHD
/// and the caller falls back to filing the original files untouched.
///
/// The job's own `raw/` tree is never modified: track files are hard-linked into a work
/// area, so this costs no extra copy of the source and cannot damage the dump.
fn package_chd(
    job_dir: &std::path::Path,
    cfg: &Config,
    matches: &[Applicable],
) -> Result<Option<(PathBuf, dumo_identify::datfile::DatMatch)>> {
    let Some(first) = matches.first() else {
        return Ok(None);
    };
    let m = &first.m;

    let Some(slug) = es_de_slug(&m.platform) else {
        return Ok(None);
    };
    if !cfg.games.packs_chd(slug) {
        return Ok(None);
    }

    // The container follows the media, not the platform: a PS2 library holds both CD and
    // DVD titles and chdman needs a different subcommand for each.
    let is_cd = m
        .game
        .roms
        .iter()
        .any(|r| r.name.to_ascii_lowercase().ends_with(".cue"));
    let format = if is_cd {
        chdman::DiscFormat::Cd
    } else if m
        .game
        .roms
        .iter()
        .any(|r| r.name.to_ascii_lowercase().ends_with(".iso"))
    {
        chdman::DiscFormat::Dvd
    } else {
        return Ok(None);
    };

    match chdman::version() {
        Ok(v) => println!("  packaging as CHD ({v})"),
        Err(e) => {
            println!("  not packaging as CHD: {e}");
            println!("    filing the .cue/.bin set instead; install chdman (mame-tools) to pack it.");
            return Ok(None);
        }
    }

    let work = job_dir.join("package");
    if work.exists() {
        println!("  not packaging as CHD: {} already exists", work.display());
        return Ok(None);
    }
    std::fs::create_dir_all(&work).context("creating CHD work directory")?;

    // Assemble the set under its archival names. chdman resolves track files relative to
    // the cue, exactly as an emulator would, so the names have to be right here.
    let mut assembled = Ok(());
    for item in matches {
        let dest = work.join(&item.m.rom.name);
        let r = match &item.source {
            Source::Reconstructed(bytes) => {
                dumo_core::fsops::write_verified(&dest, bytes, &item.sha256)
                    .map(|_| ())
                    .map_err(anyhow::Error::from)
            }
            // A hard link costs nothing and shares the bytes with raw/, so packaging a
            // 400 MB track needs no second copy of it.
            Source::Artifact { path, .. } => std::fs::hard_link(path, &dest)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("linking {} into the work area", item.m.rom.name)),
        };
        if let Err(e) = r {
            assembled = Err(e);
            break;
        }
    }
    let cleanup = |work: &std::path::Path| {
        // Only ever removes the work area we just created; raw/ holds the real files and
        // the hard links here are additional names for them, not the data itself.
        std::fs::remove_dir_all(work).ok();
    };
    if let Err(e) = assembled {
        cleanup(&work);
        println!("  not packaging as CHD: {e}");
        return Ok(None);
    }

    // chdman is pointed at the cue for a CD and the iso itself for a DVD.
    let wanted = if is_cd { ".cue" } else { ".iso" };
    let input = m
        .game
        .roms
        .iter()
        .find(|r| r.name.to_ascii_lowercase().ends_with(wanted))
        .map(|r| work.join(&r.name))
        .expect("checked above");
    let title = m.game.name.clone();
    let chd = work.join(format!("{title}.chd"));

    print!("  -> {slug}/{title}.chd ... ");
    std::io::stdout().flush().ok();
    if let Err(e) = chdman::create(&input, &chd, format) {
        println!("FAILED");
        println!("     {e}");
        cleanup(&work);
        return Ok(None);
    }

    // --- Prove the round-trip before trusting the CHD --------------------------------
    let verify_dir = work.join("verify");
    let round = match chdman::verify_roundtrip(&chd, &verify_dir, &title, format) {
        Ok(r) => r,
        Err(e) => {
            println!("FAILED");
            println!("     could not extract the CHD back out: {e}");
            println!("     Filing the original files instead; nothing was deleted.");
            cleanup(&work);
            return Ok(None);
        }
    };

    // Every track Redump lists must come back out with the same SHA-1. Compared as
    // multisets so track order cannot mask a swap.
    // The cue is chdman's own text on the way back out and is regenerated rather than
    // preserved, so only the data files are compared. For a DVD that is the .iso itself.
    let mut expected: Vec<String> = m
        .game
        .roms
        .iter()
        .filter(|r| !r.name.to_ascii_lowercase().ends_with(".cue"))
        .map(|r| r.sha1.to_ascii_lowercase())
        .collect();
    let mut actual: Vec<String> = Vec::new();
    for t in &round.tracks {
        match hash::redump_digests(t) {
            Ok(d) => actual.push(d.sha1.to_ascii_lowercase()),
            Err(e) => {
                println!("FAILED");
                println!("     could not hash the extracted track: {e}");
                cleanup(&work);
                return Ok(None);
            }
        }
    }
    expected.sort();
    actual.sort();

    if expected != actual {
        println!("FAILED");
        println!("     the CHD does not reproduce the dump byte for byte:");
        println!("       redump:    {expected:?}");
        println!("       extracted: {actual:?}");
        println!("     Filing the original files instead; nothing was deleted.");
        cleanup(&work);
        return Ok(None);
    }

    // The extracted copies have served their purpose and are pure duplicates of data we
    // still hold in raw/.
    std::fs::remove_dir_all(&verify_dir).ok();

    let dest = cfg
        .staging
        .ready_category_dir("games")
        .join(slug)
        .join(format!("{title}.chd"));
    match dumo_core::fsops::move_verified(&chd, &dest, None) {
        Ok(_) => {
            println!("packed and verified");
            println!(
                "     round-trip checked: {} track(s) extract back to Redump's SHA-1s",
                actual.len()
            );
            cleanup(&work);
            Ok(Some((dest, m.clone())))
        }
        Err(e) => {
            println!("FAILED");
            println!("     {e}");
            println!("     Nothing was moved or deleted.");
            cleanup(&work);
            Ok(None)
        }
    }
}

/// Move exactly-matched files into `ready/<slug>/<canonical name>`.
///
/// Only exact matches are moved, and only when nothing already occupies the destination.
/// The move itself upholds the data-safety invariant: within one filesystem it is an
/// atomic rename that copies nothing and deletes nothing; across filesystems it copies,
/// verifies by re-reading the destination, and only then removes the source.
fn apply_matches(
    job: &mut Job,
    job_dir: &std::path::Path,
    cfg: &Config,
    matches: &[Applicable],
) -> Result<()> {
    if matches.is_empty() {
        return Ok(());
    }

    // Guard against filing an incomplete multi-file set as though it were whole.
    if let Some(first) = matches.first() {
        let first = &first.m;
        if !first.is_complete_set() && matches.len() < first.game.roms.len() {
            println!(
                "  NOT APPLYING: {} needs {} files but only {} are present here.",
                first.game.name,
                first.game.roms.len(),
                matches.len()
            );
            println!("  Filing a partial set would misrepresent it as a complete dump.");
            return Ok(());
        }
    }

    // Every file in the set must be exact before packaging is even considered; a CHD
    // built from a set we were unsure of would bury that uncertainty in a new file.
    let all_exact = matches.iter().all(|i| i.m.confidence.is_auto_acceptable());
    if all_exact {
        if let Some((dest, m)) = package_chd(job_dir, cfg, matches)? {
            let (sha256, bytes) = hash::sha256_file(&dest).context("hashing the packed CHD")?;
            record_identification(
                job,
                &m,
                vec![dumo_core::ReadyFile {
                    path: relative_to_staging(&dest, &cfg.staging.root),
                    bytes,
                    sha256,
                    ripped_as: None,
                }],
            );
            job.save(job_dir)?;
            // Name what was actually dumped. This used to say ".cue/.bin" for every
            // disc, which is wrong for a DVD, whose archival image is a single .iso.
            let mut kinds: Vec<String> = matches
                .iter()
                .filter_map(|i| {
                    i.m.rom
                        .name
                        .rsplit_once('.')
                        .map(|(_, ext)| format!(".{}", ext.to_ascii_lowercase()))
                })
                .collect();
            kinds.sort();
            kinds.dedup();
            println!("  job stage: identified");
            println!(
                "  the archival {} {} in the job directory as provenance",
                kinds.join("/"),
                if kinds.len() == 1 { "image stays" } else { "files stay" }
            );
            return Ok(());
        }
    }

    // Disc images are the 'games' category; the category is the routing key
    // migrate uses to pick a destination.
    let ready_root = cfg.staging.ready_category_dir("games");
    let mut moved: Vec<dumo_core::ReadyFile> = Vec::new();
    let mut reference: Option<dumo_identify::datfile::DatMatch> = None;

    for item in matches {
        let (sha256, m) = (&item.sha256, &item.m);
        if !m.confidence.is_auto_acceptable() {
            println!("  skipping {} — confidence is not exact", m.rom.name);
            continue;
        }
        let Some(slug) = es_de_slug(&m.platform) else {
            continue;
        };
        let dest = ready_root.join(slug).join(&m.rom.name);

        print!("  -> {}/{} ... ", slug, m.rom.name);
        std::io::stdout().flush().ok();

        // Both paths end the same way: nothing exists at the destination until its
        // content has been read back and proven to match.
        let placed = match &item.source {
            Source::Artifact { path, .. } => {
                dumo_core::fsops::move_verified(path, &dest, Some(sha256)).map(|o| {
                    let how = match o.method {
                        dumo_core::fsops::MoveMethod::Rename => "moved",
                        dumo_core::fsops::MoveMethod::CopyVerified => "copied and verified",
                    };
                    (how, o.bytes)
                })
            }
            Source::Reconstructed(bytes) => dumo_core::fsops::write_verified(&dest, bytes, sha256)
                .map(|_| ("written and verified", bytes.len() as u64)),
        };

        match placed {
            Ok((how, bytes)) => {
                println!("{how}");
                moved.push(dumo_core::ReadyFile {
                    path: relative_to_staging(&dest, &cfg.staging.root),
                    bytes,
                    sha256: sha256.clone(),
                    ripped_as: None,
                });
                reference = Some(m.clone());
            }
            Err(e) => {
                println!("FAILED");
                println!("     {e}");
                println!("     Nothing was moved or deleted for this file.");
            }
        }
    }

    if moved.is_empty() {
        return Ok(());
    }

    // Drop artifacts we relocated from the job's artifact list; they now live in ready/
    // and are tracked there, so the manifest keeps describing reality.
    let moved_names: Vec<String> = matches
        .iter()
        .filter_map(|i| match &i.source {
            Source::Artifact { relative, .. } => Some(relative.clone()),
            // Reconstructed content was never an artifact, so there is nothing to drop.
            Source::Reconstructed(_) => None,
        })
        .collect();
    job.artifacts
        .retain(|a| !moved_names.contains(&a.relative_path));

    if let Some(m) = reference {
        record_identification(job, &m, moved);
        job.save(job_dir)?;
        println!("  job stage: identified");
        println!("  provenance (logs, sector state) stays in the job directory");
    }

    Ok(())
}

/// Record what a job was identified as, and which files now carry it.
///
/// Shared by both filing routes — the plain move and the CHD package — so the manifest
/// says the same things about a job however its content was packaged.
fn record_identification(
    job: &mut Job,
    m: &dumo_identify::datfile::DatMatch,
    files: Vec<dumo_core::ReadyFile>,
) {
    job.identification = Some(dumo_core::Identification {
        title: m.game.name.clone(),
        platform: m.platform.clone(),
        platform_slug: es_de_slug(&m.platform).unwrap_or("unknown").to_string(),
        matched_on: m.matched_on.to_string(),
        confidence: m.confidence,
        source: file_name(&m.source),
        files,
        superseded: Vec::new(),
        trimmed: Vec::new(),
        identified_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    job.stage = dumo_core::JobStage::Identified;
}

/// Identify content that was pulled off a storage device.
///
/// No datfile can settle this. Redump's Xbox 360 hashes describe a whole disc — video
/// partition, security sectors and all — while a Games-on-Demand package holds only the
/// game partition, so the two can never be compared however faithfully the package was
/// copied. That is a permanent property of the source, not a gap to be closed later.
///
/// What is available instead is genuinely strong, and is reported as what it is: the
/// package names its title and media ID, the game's own executable repeats both
/// independently, and every block copied was checked against the hash tree the console
/// wrote. Two independent signals agreeing is [`Confidence::Strong`] — enough to name the
/// file with confidence, and deliberately not enough to file unattended. Filing it needs
/// `--accept-inferred`, exactly as an inferred video identification does.
fn identify_device_content(
    job: &mut Job,
    job_dir: &std::path::Path,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
) -> Result<()> {
    let source = match job.device_source.clone() {
        Some(s) => s,
        None => return Ok(()),
    };

    println!("  from {} ({})", source.device, source.layout);
    println!("  package: {} ({})", source.name, source.title_id);
    println!("    {}, {}, media {}", source.content_kind, source.signature, source.media_id);
    println!(
        "    {} block(s) verified against the package's own hash tree",
        source.blocks_verified
    );

    // The cross-check is what lifts this above taking the package's word for it.
    let agrees = match (&source.xex_title_id, &source.xex_media_id) {
        (Some(t), Some(m)) => {
            let ok = *t == source.title_id && *m == source.media_id;
            println!(
                "    executable declares title {t} media {m} — {}",
                if ok { "agrees" } else { "DISAGREES" }
            );
            ok
        }
        _ => {
            println!("    executable could not be read, so the package's claim stands alone");
            false
        }
    };

    let confidence = if agrees {
        Confidence::Strong
    } else {
        Confidence::Weak
    };
    println!("  confidence: {confidence}");
    println!("    no Redump match is possible: their Xbox 360 hashes cover a whole disc,");
    println!("    while a package holds only the game partition — identified, not verified.");

    let images: Vec<(String, u64, String)> = job
        .artifacts
        .iter()
        .filter(|a| a.relative_path.to_ascii_lowercase().ends_with(".iso"))
        .map(|a| (a.relative_path.clone(), a.bytes, a.sha256.clone()))
        .collect();

    if images.is_empty() {
        println!("  no single image to file — this job holds the package in its archival form.");
        println!("  The package stays in the job directory, where `verify` re-checks it.");
        return Ok(());
    }

    let platform = "Microsoft - Xbox 360";
    let Some(slug) = es_de_slug(platform) else {
        bail!("no directory mapping for {platform}");
    };
    let ready_root = cfg.staging.ready_category_dir("games");

    for (relative, _, sha256) in &images {
        let name = format!("{}.iso", sanitise(&source.name));
        let dest = ready_root.join(slug).join(&name);
        println!("  proposes {slug}/{name}");

        if !apply {
            continue;
        }
        if !accept_inferred {
            println!("  NOT APPLYING: this is an identification, not a verified dump.");
            println!("  Re-run with --apply --accept-inferred once you are satisfied it is right.");
            continue;
        }

        let path = job_dir.join(relative);
        if !path.is_file() {
            println!("  {relative} — MISSING");
            continue;
        }
        print!("  -> {slug}/{name} ... ");
        std::io::stdout().flush().ok();
        match dumo_core::fsops::move_verified(&path, &dest, Some(sha256)) {
            Ok(outcome) => {
                println!("ok ({} bytes)", outcome.bytes);
                job.identification = Some(dumo_core::Identification {
                    title: sanitise(&source.name),
                    platform: platform.to_string(),
                    platform_slug: slug.to_string(),
                    matched_on: format!(
                        "package metadata (title {}) cross-checked against the executable",
                        source.title_id
                    ),
                    confidence,
                    source: format!("{} on {}", source.package_path, source.device),
                    files: vec![dumo_core::ReadyFile {
                        path: relative_to_staging(&dest, &cfg.staging.root),
                        bytes: outcome.bytes,
                        sha256: sha256.clone(),
                        ripped_as: None,
                    }],
                    superseded: Vec::new(),
                    trimmed: Vec::new(),
                    identified_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                });
                // The artifact is no longer in the job directory: it has become the file in
                // ready/, recorded above with the same hash. Move its entry to `reclaimed`
                // so the manifest keeps describing what is actually on disk — otherwise
                // `verify` reports a file it filed itself as missing. Disc jobs never hit
                // this, because packaging leaves their archival files in place.
                job.mark_filed(relative);
                job.stage = dumo_core::JobStage::Identified;
                job.save(job_dir)?;
                println!("  job stage: identified");
            }
            Err(e) => println!("FAILED: {e}"),
        }
    }
    Ok(())
}

/// Express a path relative to the staging root, for storage in the manifest.
fn relative_to_staging(path: &std::path::Path, staging_root: &std::path::Path) -> String {
    path.strip_prefix(staging_root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.display().to_string())
}

/// Analyse a video job's structure: what is content, what is an extra, and whether the
/// disc looks like a film or a set of episodes.
///
/// This is offline inference from duration and chapter layout. It deliberately stops
/// short of naming anything — that needs an online lookup, and it is a fuzzy match that
/// must always be confirmed.
fn analyse_video(
    job: &Job,
    job_dir: &std::path::Path,
    cfg: &Config,
    show_override: Option<&str>,
    apply: bool,
    accept_inferred: bool,
    assign: &[String],
    specials: bool,
    movie: &MovieOptions,
) -> Result<()> {
    use dumo_identify::video::{self, TitleInput};

    let media: Vec<_> = job
        .artifacts
        .iter()
        .filter(|a| {
            let p = a.relative_path.to_ascii_lowercase();
            p.ends_with(".mkv") || p.ends_with(".mp4") || p.ends_with(".m2ts")
        })
        .collect();

    if media.is_empty() {
        println!("  no video files among the artifacts");
        return Ok(());
    }

    let mut inputs = Vec::new();
    for a in &media {
        let path = job_dir.join(&a.relative_path);
        if !path.is_file() {
            println!("  {} — MISSING", a.relative_path);
            continue;
        }
        let f = dumo_backends::ffprobe::probe(&path)
            .with_context(|| format!("probing {}", path.display()))?;
        inputs.push(TitleInput {
            name: a.relative_path.clone(),
            duration_secs: f.duration_secs,
            chapters: f.chapter_count(),
            display_aspect: f.display_aspect(),
        });
    }

    // Present titles in disc order, which is the ordering an episode set follows.
    inputs.sort_by(|a, b| a.name.cmp(&b.name));

    let params = analysis_params(movie.min_length);
    let mut analysis = video::analyse(&inputs, params);
    // Feature-length "episodes" may be one film twice, as a decoy playlist; their
    // dialogue says which. Not where titles are named by hand as episodes or specials.
    if assign.is_empty() && !specials && !movie.extras_disc && video::may_be_one_film(&analysis, params) {
        let dialogue: Vec<(String, dumo_identify::transcript::Phrases)> = analysis
            .main_titles()
            .map(|t| {
                print!("  reading dialogue from {} to compare ... ", t.name);
                std::io::stdout().flush().ok();
                let p = dumo_backends::subtitles::extract_text(&job_dir.join(&t.name), DIALOGUE_WINDOW_SECS)
                    .map(|srt| {
                        dumo_identify::transcript::Phrases::from_text(&dumo_backends::subtitles::dialogue_text(&srt))
                    })
                    .unwrap_or_else(|_| dumo_identify::transcript::Phrases::from_text(""));
                println!("{} phrases", p.len());
                (t.name.clone(), p)
            })
            .collect();
        if let Some(one) = video::one_film(&analysis, params, &dialogue) {
            analysis = one;
        }
    }

    println!("  Disc shape: {}", analysis.shape);
    if let Some(c) = analysis.category {
        println!("  Category:   {} (proposed)", c.slug());
    } else {
        println!("  Category:   undetermined");
    }
    println!(
        "  Confidence: {}  (structural inference — always requires confirmation)",
        analysis.confidence
    );

    println!("  Titles:");
    for t in &analysis.titles {
        println!(
            "    {:<16} {:>9}  {:<8} {}",
            t.name.trim_start_matches("raw/"),
            t.duration_hms(),
            t.role.to_string(),
            t.why
        );
    }

    println!("  Reasoning:");
    for e in &analysis.evidence {
        println!("    - {e}");
    }

    // --- Online lookup ---
    let label = job
        .probe
        .as_ref()
        .and_then(|p| p.content.title_guess.clone())
        .unwrap_or_default();
    let query = show_override.map(str::to_string).unwrap_or_else(|| {
        dumo_identify::matching::search_terms(&dumo_identify::matching::query_from_label(&label))
    });

    if query.trim().is_empty() {
        println!("  No search term: pass --show to name this disc's content.");
        return Ok(());
    }

    let client = match dumo_identify::tmdb::TmdbClient::from_config(&cfg.api) {
        Ok(c) => c,
        Err(e) => {
            println!("  Naming unavailable: {e}");
            return Ok(());
        }
    };

    // A disc of one feature is a film. So, often, is a disc the analysis could not
    // place: a feature with long extras beside it looks like neither a film nor a
    // season. That one is tried as a film first and kept as one only if a film's
    // listed runtime fits its longest title; otherwise it goes on to be matched as
    // episodes, where a feature length title would fit nothing anyway.
    if movie.extras_disc && movie.series {
        return identify_series_extras(job, &analysis, &client, &query, cfg, apply, accept_inferred, movie);
    }
    if movie.extras_disc {
        identify_film_extras(job, &analysis, &client, &query, cfg, apply, accept_inferred, movie)?;
        return Ok(());
    }
    if movie.series {
        bail!("--series names whose extras a disc holds, so it goes with --extras-disc");
    }
    // A film's extras can be filed beside it, but a series disc's episodes are matched
    // and filed on their own; its extras are filed in a run of their own.
    let series_extras_hint = || {
        anyhow::anyhow!(
            "--extra on a series disc: file its episodes first, then its extras from the \
             same job with --extras-disc --series --extra ..."
        )
    };
    if movie.by_reference {
        if !movie.extras.is_empty() {
            return Err(series_extras_hint());
        }
        let season = dumo_identify::matching::season_number_from_label(&label);
        return identify_by_reference(job, &analysis, &client, &query, season, cfg, apply, accept_inferred);
    }
    // Episodes named by hand say what the disc is, whatever its shape: it is not a film
    // to try first. A burned DVD holding five episodes as one 151 min title looks like a
    // film, and its `--assign A1_t00.mkv=S01E01-E05` was ignored while it was matched
    // as one, which found no film of the series' name.
    match analysis.category {
        _ if !assign.is_empty() => {
            if analysis.category == Some(video::MediaCategory::Movies) {
                println!("  Episodes are assigned by hand, so the disc is matched as a series, not a film.");
            }
        }
        Some(video::MediaCategory::Movies) => {
            identify_movie(job, &analysis, &client, &query, cfg, apply, accept_inferred, false, movie)?;
            return Ok(());
        }
        None => {
            if identify_movie(job, &analysis, &client, &query, cfg, apply, accept_inferred, true, movie)? {
                return Ok(());
            }
        }
        Some(video::MediaCategory::Tv) => {}
    }
    if !movie.extras.is_empty() {
        return Err(series_extras_hint());
    }

    println!();
    println!("  Searching TMDB for {query:?} ...");
    let shows = client.search_tv(&query).context("searching TMDB")?;
    if shows.is_empty() {
        println!("  No series matched. Try --show \"<title>\".");
        return Ok(());
    }
    // The disc number in the volume label is an independent ordering signal, and
    // runtimes tie often enough that it earns its keep.
    let disc_hint = match dumo_identify::matching::disc_number_from_label(&label) {
        Some(d) => {
            println!("  Disc {d} of a set, per the volume label");
            Some(d)
        }
        None => {
            // The backend names each title from the disc's own metadata, which often
            // carries the disc number where the volume label does not: a disc labelled
            // only "WONDER_WOMAN_SEASON_3" produced titles named "WONDER WOMAN SEASON 3
            // DISC 1-C1_t01.mkv". Without this the episode offset falls back to a
            // default, which looks like an answer but is not evidence.
            let from_titles = analysis
                .main_titles()
                .filter_map(|t| dumo_identify::matching::disc_number_from_label(&t.name))
                .next();
            if let Some(d) = from_titles {
                println!("  Disc {d} of a set, per the ripped title names");
            }
            from_titles
        }
    };
    // Part 2 of a season numbers its discs from 1 again, so its disc 1 is not the
    // season's start, and the disc number says nothing about where it sits.
    let disc_hint = match dumo_identify::matching::part_number_from_label(&label) {
        Some(part) if part > 1 && disc_hint.is_some() => {
            println!(
                "  Part {part} of the season, per the volume label: its discs are numbered \
                 from 1 again, so the disc number is not used as a position"
            );
            None
        }
        _ => disc_hint,
    };
    // The label usually names the season outright, and the publisher's own statement
    // outranks a runtime fit: episode runtimes across seasons of one show differ by
    // seconds, so they tie routinely, while the label does not.
    let season_hint = dumo_identify::matching::season_number_from_label(&label);
    if let Some(n) = season_hint {
        println!("  Season {n}, per the volume label");
    }

    // Dialogue, not just runtime. Episodes of one series run to the same minute, so
    // runtime alone routinely cannot separate one alignment from twenty others; the
    // words spoken can. This path used to pass None and score on runtime only, which
    // left the strongest available signal unread on a single disc.
    // On a bonus disc every title is a candidate: the content-length threshold that
    // separates episodes from extras would discard the short specials such a disc
    // exists to hold — a 14 minute fan retrospective is a listed special.
    let bonus = specials || dumo_identify::specials::is_bonus_label(&label);
    let mut titles: Vec<dumo_identify::matching::DiscTitle> = Vec::new();
    let mut silent: Vec<(usize, std::path::PathBuf)> = Vec::new();
    for t in analysis
        .titles
        .iter()
        .filter(|t| bonus || t.role != dumo_identify::video::TitleRole::Extra)
    {
        let path = job_dir.join(&t.name);
        print!("  reading dialogue from {} ... ", t.name);
        std::io::stdout().flush().ok();
        let (dialogue, cards, commentary) = read_dialogue(&path);
        if commentary {
            println!("an audio commentary, not an episode: set aside");
            continue;
        }
        match &dialogue {
            Some(w) => print!("{} words", w.len()),
            None => print!("no usable text subtitle track"),
        }
        match dumo_identify::cards::first(&cards) {
            Some(c) => println!(", {}", c.describe()),
            None => println!(),
        }
        if dialogue.is_none() {
            silent.push((titles.len(), path.clone()));
        }
        titles.push(dumo_identify::matching::DiscTitle {
            name: t.name.trim_start_matches("raw/").to_string(),
            duration_secs: t.duration_secs,
            dialogue,
            cards,
        });
    }
    read_cards_on_screen(&mut titles, &silent, job_dir);
    if titles.is_empty() {
        println!("  No main titles to match.");
        return Ok(());
    }
    dumo_identify::matching::sort_by_title_index(&mut titles);

    // A bonus disc holds specials, in no episode order; matching it against a season's
    // consecutive run of episodes can only produce confident nonsense.
    if bonus {
        if specials {
            println!("  Matching every title against the series' specials, as asked");
        } else {
            println!("  Bonus disc, per the volume label: matching against the series' specials");
        }
        return identify_bonus_disc(
            job,
            &titles,
            &shows,
            &client,
            cfg,
            apply,
            accept_inferred,
            assign,
            &movie.keep_languages,
        );
    }

    // Judge candidates by how well their episodes actually fit these runtimes, not by
    // TMDB's search ranking. Searching "espn 30 for 30" puts a different, similarly
    // named series first; only the runtimes reveal which one is really on the disc.
    const MAX_CANDIDATES: usize = 4;
    let considered: Vec<_> = shows.iter().take(MAX_CANDIDATES).collect();
    println!(
        "  Considering {} candidate series by how well episode runtimes fit:",
        considered.len()
    );

    let mut evaluated: Vec<(&dumo_identify::tmdb::TvResult, Vec<dumo_identify::matching::SeasonMatch>)> =
        Vec::new();
    for c in &considered {
        let season_numbers = match client.tv_season_numbers(c.id) {
            Ok(n) => n,
            Err(e) => {
                println!("    {} — unavailable: {e}", c.name);
                continue;
            }
        };
        let mut seasons = Vec::new();
        for n in season_numbers.iter().filter(|n| **n > 0) {
            if let Ok(s) = client.season(c.id, *n) {
                seasons.push(s);
            }
        }
        let show_folder = format!(
            "{}{}",
            sanitise(&c.name),
            c.year().map(|y| format!(" ({y})")).unwrap_or_default()
        );
        // A disc number says where a disc sits among all of a season's episodes; with the
        // filed ones gone, the next disc is simply the first of those left.
        let on_shelf = without_filed_episodes(&mut seasons, cfg, &show_folder, titles.len(), job);
        let results = dumo_identify::matching::match_seasons(
            &titles,
            &seasons,
            if on_shelf { Some(0) } else { disc_hint },
        );
        match results.first() {
            Some(b) => {
                println!(
                    "    {:<34} {:>5.1} min/episode average difference",
                    truncate(&format!("{} ({})", c.name,
                        c.year().map(|y| y.to_string()).unwrap_or("?".into())), 34),
                    b.mean_delta
                );
                evaluated.push((c, results));
            }
            None => println!(
                "    {:<34} no season with {} or more episodes",
                truncate(&c.name, 34),
                titles.len()
            ),
        }
    }

    evaluated.sort_by(|a, b| {
        a.1[0]
            .mean_delta
            .partial_cmp(&b.1[0].mean_delta)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let Some((candidate, results)) = evaluated.first() else {
        println!("  No candidate series could be matched.");
        return Ok(());
    };
    // Runtime ranking picks the series; the label, where it names one, picks the season.
    let runtime_best = &results[0];
    let best = match season_hint {
        Some(n) => match results.iter().find(|r| r.season == n) {
            Some(r) => r,
            None => {
                println!(
                    "  Volume label names season {n}, but this series has no season {n} \
                     holding {} or more episodes — using the runtime fit instead",
                    titles.len()
                );
                runtime_best
            }
        },
        None => runtime_best,
    };

    println!();
    println!(
        "  Series: {} ({})  [tmdb:{}]",
        candidate.name,
        candidate.year().map(|y| y.to_string()).unwrap_or("?".into()),
        candidate.id
    );
    if let Some((runner, rres)) = evaluated.get(1) {
        let gap = rres[0].mean_delta - best.mean_delta;
        println!(
            "    chosen over {} by {:.1} min/episode",
            truncate(&runner.name, 40),
            gap
        );
    }

    if best.season != runtime_best.season {
        println!(
            "    season {} taken from the label over season {}, which fit runtimes better \
             by {:.1} min/episode — too small a margin to outweigh the printed label",
            best.season,
            runtime_best.season,
            best.mean_delta - runtime_best.mean_delta
        );
    }
    let mut best = best.clone();
    let by_hand = assign_episodes(&mut best, assign, &client, candidate.id)?;

    println!();
    // From what is proposed now: --assign may have moved or removed titles.
    let numbers = best.matches.iter().map(|m| m.episode.number);
    println!(
        "  Best match: season {}, episodes {}–{}",
        best.season,
        numbers.clone().min().unwrap_or(best.first_episode),
        numbers.max().unwrap_or(best.first_episode)
    );
    for m in &best.matches {
        println!(
            "    {:<16} {:>5.0} min  ->  {} {:<44} ({})",
            m.title_name,
            m.title_mins,
            m.code(),
            truncate(&m.episode.name, 44),
            delta_note(m.delta_mins)
        );
    }
    println!(
        "  Confidence: {}  ({})",
        best.confidence,
        // "strong (needs confirmation)" reads as a contradiction without saying why. It
        // is not a hedge on the evidence: video identification is inference, and only
        // hash identity is ever filed unattended.
        if best.confidence.is_auto_acceptable() {
            "eligible for unattended acceptance"
        } else {
            "inferred — only exact hash matches are filed unattended"
        }
    );
    for e in &best.evidence {
        println!("    - {e}");
    }
    if best.disc_hint_used {
        println!("    - the disc's place in the set decided this, not the runtimes");
    }


    println!();
    println!("  Proposed names:");
    let year = candidate
        .year()
        .map(|y| format!(" ({y})"))
        .unwrap_or_default();
    // Named and numbered for the shelf. The reference check below still reads the
    // episodes as TMDB lists them, so a show of its own is numbered only after it.
    let (shelf, show, id) = match movie.own_show.as_deref() {
        Some(name) => (renumbered_as_own_show(&best.matches)?, sanitise(name), None),
        None => (
            best.matches.clone(),
            format!("{}{}", sanitise(&candidate.name), year),
            Some(candidate.id),
        ),
    };
    let folder = show_folder(cfg, &show, id);
    for m in &shelf {
        println!(
            "    tv/{folder}/Season {:02}/{show} {} - {}.mkv",
            m.episode.season,
            m.code(),
            sanitise(&m.episode.name)
        );
    }
    println!();
    let proposals: Vec<_> = best.matches.iter().map(|m| (job.id.as_str(), m)).collect();
    let outcome = crate::refsubs::check(cfg, candidate.id, &proposals)?;
    let mut overridden = false;
    if movie.skip_reference_check && outcome == crate::refsubs::Outcome::Contradicted {
        // Only for a proposal every title of which was named by hand: the operator has
        // read each title's card or watched it, and says the reference is what is wrong.
        let by_hand: std::collections::HashSet<&str> = assign
            .iter()
            .filter_map(|a| a.split_once('=').map(|(t, _)| t.trim().trim_start_matches("raw/")))
            .collect();
        if let Some(m) = best.matches.iter().find(|m| !by_hand.contains(m.title_name.as_str())) {
            anyhow::bail!(
                "--skip-reference-check needs every title placed by hand, and {} was not; \
                 give it an --assign, or leave the check on",
                m.title_name
            );
        }
        println!();
        println!(
            "  FILING AGAINST THE REFERENCE CHECK: every title above was placed by hand with \
             --assign, and --skip-reference-check says the reference subtitles are what \
             disagree. The job records it."
        );
        overridden = true;
    } else if !crate::refsubs::permits_filing(outcome) {
        return Ok(());
    }
    println!();
    if !apply {
        println!("  Nothing was filed. Re-run with --apply --accept-inferred to file these.");
        return Ok(());
    }
    if !accept_inferred {
        // The same gate the set path uses: a video match is a judgement, so filing it
        // takes an explicit statement that the proposal above has been reviewed.
        println!("  --apply given without --accept-inferred, so nothing was filed.");
        println!("  This match is inference, not a hash identity; --accept-inferred is how");
        println!("  you say you have read the proposal and accept it.");
        return Ok(());
    }

    println!("Filing {} title(s) as an inferred match.", shelf.len());
    let failures = file_episodes(
        &job.id,
        &shelf,
        &show,
        &folder,
        movie.own_show.as_deref().unwrap_or(&candidate.name),
        &{
            let how = if by_hand > 0 {
                format!("inference (runtime + dialogue, single disc; {by_hand} assigned by hand)")
            } else {
                "inference (runtime + dialogue, single disc)".to_string()
            };
            let how = if overridden {
                format!("{how}; filed against the reference subtitles' check (--skip-reference-check)")
            } else {
                how
            };
            match movie.own_show {
                Some(_) => format!("{how}; filed as a show of its own, listed by TMDB under {}", candidate.name),
                None => how,
            }
        },
        best.confidence,
        &movie.keep_languages,
        cfg,
    )?;
    println!();
    if failures > 0 {
        println!("{failures} title(s) were not filed; everything else is in ready/tv.");
    }
    println!(
        "Filed as {}. Run `dump-o-matic migrate` to place them.",
        best.confidence
    );
    Ok(())
}

/// The episodes numbered from 1, in the order TMDB lists them, for filing as a show of
/// their own (`--as-show`): a series TMDB lists only as episodes of another, such as the
/// Legend of Zelda cartoon inside The Super Mario Bros. Super Show!. They must be from
/// one season, and none a run, or the numbering would mean nothing.
fn renumbered_as_own_show(
    matches: &[dumo_identify::matching::TitleMatch],
) -> Result<Vec<dumo_identify::matching::TitleMatch>> {
    let Some(first) = matches.first() else {
        anyhow::bail!("--as-show: there are no episodes to file");
    };
    if matches.iter().any(|m| m.episode.season != first.episode.season) {
        anyhow::bail!("--as-show needs every episode from one season");
    }
    if matches.iter().any(|m| m.through.is_some()) {
        anyhow::bail!("--as-show cannot be combined with an episode run");
    }
    let mut own = matches.to_vec();
    own.sort_by_key(|m| m.episode.number);
    for (i, m) in own.iter_mut().enumerate() {
        m.episode.number = i as u32 + 1;
    }
    Ok(own)
}

/// Apply `--assign TITLE=SxxEyy` pairings to a proposal, returning how many there were.
///
/// For a placement checked by hand, by watching or by reading the captions, where the
/// proposal's own placement is doubtful or wrong. Each named title gets that episode;
/// two titles may not end up with the same one. `TITLE=extra` takes a title out of the
/// proposal instead, for an extra the match counted as an episode; it stays in the job,
/// unfiled.
fn assign_episodes(
    best: &mut dumo_identify::matching::SeasonMatch,
    assign: &[String],
    client: &dumo_identify::tmdb::TmdbClient,
    tv_id: u64,
) -> Result<usize> {
    let mut seasons: std::collections::HashMap<u32, dumo_identify::tmdb::Season> =
        Default::default();
    // The half of a two-part episode each such title was assigned.
    let mut parts: std::collections::HashMap<String, u8> = Default::default();
    for a in assign {
        let Some((title_name, code)) = a.split_once('=') else {
            anyhow::bail!("--assign {a:?}: expected TITLE=SxxEyy");
        };
        let code = code.trim().to_ascii_uppercase();
        if code == "EXTRA" {
            let before = best.matches.len();
            best.matches.retain(|m| m.title_name != title_name.trim());
            if best.matches.len() == before {
                anyhow::bail!("--assign {a:?}: this disc has no title named {title_name:?}");
            }
            continue;
        }
        // `S02E04PT1`: one half of a two-part episode TMDB lists as one.
        let (code, part) = split_part(&code);
        if let Some(p) = part {
            parts.insert(title_name.trim().to_string(), p);
        }
        // `S01E01-E03`: one title holding a run of episodes.
        let (code, last) = match code.split_once('-') {
            Some((first, last)) => {
                let last = last
                    .trim_start_matches('E')
                    .parse::<u32>()
                    .with_context(|| format!("--assign {a:?}: expected a run like S01E01-E03"))?;
                (first.to_string(), Some(last))
            }
            None => (code, None),
        };
        let (season, number) = code
            .strip_prefix('S')
            .and_then(|r| r.split_once('E'))
            .and_then(|(s, e)| Some((s.parse::<u32>().ok()?, e.parse::<u32>().ok()?)))
            .with_context(|| format!("--assign {a:?}: expected an episode like S02E04"))?;
        let Some(m) = best
            .matches
            .iter_mut()
            .find(|m| m.title_name == title_name.trim())
        else {
            anyhow::bail!("--assign {a:?}: this disc has no title named {title_name:?}");
        };
        if !seasons.contains_key(&season) {
            let s = client
                .season(tv_id, season)
                .with_context(|| format!("--assign {a:?}: fetching season {season}"))?;
            seasons.insert(season, s);
        }
        let Some(episode) = seasons[&season].episodes.iter().find(|e| e.number == number) else {
            anyhow::bail!("--assign {a:?}: season {season} lists no episode {number}");
        };
        m.episode = episode.clone();
        m.through = None;
        // A half runs half the listed time, and is named as the shelf names halves:
        // "Name - pt1", as the Friends two-parters are.
        if let Some(p) = part {
            m.episode.runtime_mins = episode.runtime_mins.map(|rt| rt / 2);
            m.episode.name = format!("{} - pt{p}", episode.name);
        }
        m.delta_mins = m
            .episode
            .runtime_mins
            .map(|rt| (m.title_mins - f64::from(rt)).abs())
            .unwrap_or(f64::NAN);
        if let Some(last) = last {
            if last <= number {
                anyhow::bail!("--assign {a:?}: the run must end after episode {number}");
            }
            let run: Vec<_> = seasons[&season]
                .episodes
                .iter()
                .filter(|e| (number..=last).contains(&e.number))
                .collect();
            if run.len() as u32 != last - number + 1 {
                anyhow::bail!("--assign {a:?}: season {season} does not list episodes {number} to {last}");
            }
            // One file, so its title is the run's own: "Act 1, Act 2, Act 3".
            m.episode.name = run.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ");
            m.episode.runtime_mins = Some(run.iter().filter_map(|e| e.runtime_mins).sum());
            m.through = Some(last);
            m.delta_mins = m
                .episode
                .runtime_mins
                .map(|rt| (m.title_mins - f64::from(rt)).abs())
                .unwrap_or(f64::NAN);
        }
    }
    if assign.is_empty() {
        return Ok(0);
    }
    let mut seen = std::collections::HashSet::new();
    for m in &best.matches {
        for number in m.episode.number..=m.through.unwrap_or(m.episode.number) {
            // Two titles may share an episode only as its two different halves.
            let half = parts.get(&m.title_name).copied();
            if !seen.insert((m.episode.season, number, half)) {
                anyhow::bail!(
                    "--assign leaves two titles as S{:02}E{number:02}; assign the other one too",
                    m.episode.season
                );
            }
        }
    }
    best.evidence.push(format!(
        "{} title(s) placed by hand with --assign, overriding the proposal",
        assign.len()
    ));
    Ok(assign.len())
}

/// Split an `--assign` episode code into the code and the half it names, if any:
/// `S02E04PT1` is `("S02E04", Some(1))`. Only halves 1 and 2 exist.
fn split_part(code: &str) -> (String, Option<u8>) {
    let code = code.trim().to_ascii_uppercase();
    for p in [1u8, 2] {
        for suffix in [format!("-PT{p}"), format!("PT{p}")] {
            if let Some(rest) = code.strip_suffix(&suffix) {
                return (rest.to_string(), Some(p));
            }
        }
    }
    (code, None)
}

/// Name a feature film disc: its longest main title, matched to a TMDB movie by name
/// and checked by runtime.
///
/// With `only_if_runtime_fits`, nothing is printed or filed unless a film's runtime
/// fits, and `false` is returned so the caller can try the disc as episodes instead.
#[allow(clippy::too_many_arguments)]
fn identify_movie(
    job: &Job,
    analysis: &dumo_identify::DiscAnalysis,
    client: &dumo_identify::tmdb::TmdbClient,
    query: &str,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
    only_if_runtime_fits: bool,
    opts: &MovieOptions,
) -> Result<bool> {
    use dumo_identify::{extras, movie};

    // The longest main title, and the first of equals in disc order: a Blu-ray often
    // carries the feature twice, as two playlists differing only in an opening logo.
    let mut feature: Option<&dumo_identify::video::AnalysedTitle> = None;
    for t in analysis.main_titles() {
        if feature.map(|f| t.duration_secs > f.duration_secs + 1.0).unwrap_or(true) {
            feature = Some(t);
        }
    }
    let Some(feature) = feature else {
        if !only_if_runtime_fits {
            println!("  No main title to match.");
        }
        return Ok(false);
    };
    let title_mins = feature.duration_secs / 60.0;
    let (name, year) = movie::split_year(query);

    println!();
    println!("  Searching TMDB movies for {name:?} ...");
    let found = client.search_movie(&name).context("searching TMDB")?;
    // Search results carry no runtime; the details do. Fetched for the few that are
    // weighed, falling back to the search result if a lookup fails.
    let candidates: Vec<_> = found
        .iter()
        .filter(|m| year.map(|y| m.year() == Some(y)).unwrap_or(true))
        .take(movie::CANDIDATES)
        .map(|m| client.movie(m.id).unwrap_or_else(|_| m.clone()))
        .collect();
    let best = movie::match_movie(title_mins, &candidates, year);
    if only_if_runtime_fits && !best.as_ref().map(|b| b.runtime_fits).unwrap_or(false) {
        println!("  No film's runtime fits the longest title; trying it as a series.");
        return Ok(false);
    }
    if only_if_runtime_fits {
        println!(
            "  Matched as a film: {} fits the longest title, {:.0} min",
            feature.name.trim_start_matches("raw/"),
            title_mins
        );
    }
    for c in &candidates {
        println!(
            "    {:<44} {:>6}  [tmdb:{}]",
            truncate(
                &format!(
                    "{} ({})",
                    c.title,
                    c.year().map(|y| y.to_string()).unwrap_or_else(|| "?".into())
                ),
                44
            ),
            c.runtime_mins
                .map(|r| format!("{r} min"))
                .unwrap_or_else(|| "? min".into()),
            c.id
        );
    }
    let Some(best) = best else {
        println!("  No film matched. Try --show \"<title> (<year>)\".");
        return Ok(true);
    };

    let film = &best.movie;
    let year_part = film.year().map(|y| format!(" ({y})")).unwrap_or_default();
    let ext = std::path::Path::new(&feature.name)
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "mkv".into());
    let feature_name = feature.name.trim_start_matches("raw/").to_string();
    let named = read_extras(analysis, &opts.extras, Some(&feature_name))?;
    // A film with extras has to live in a folder for Plex to find them.
    let in_folder = opts.folder || !named.is_empty();
    let folder = library_name(cfg, "movies", film.id)
        .unwrap_or_else(|| extras::film_folder(&sanitise(&film.title), film.year(), film.id));
    let rel = if in_folder {
        extras::feature_path(&folder, &ext)
    } else {
        format!("ready/movies/{folder}.{ext}")
    };
    let file_name = rel.trim_start_matches("ready/movies/").to_string();

    println!();
    println!(
        "  Film: {}{}  [tmdb:{}]   {:.0} min on the disc{}",
        film.title,
        year_part,
        film.id,
        title_mins,
        best.delta_mins
            .map(|d| format!(", {d:+.0} min against the listing"))
            .unwrap_or_default()
    );
    println!(
        "  Confidence: {}  (inferred — only exact hash matches are filed unattended)",
        best.confidence
    );
    for e in &best.evidence {
        println!("    - {e}");
    }
    println!();
    println!("  Proposed names:");
    println!("    movies/{file_name}");
    let mut items = vec![(feature_name.clone(), rel)];
    for x in &named {
        let rel = extras::extra_path(&folder, x.category, &sanitise(&x.name), &extension_of(analysis, &x.title_name));
        println!("    movies/{}   <- {}", rel.trim_start_matches("ready/movies/"), x.title_name);
        items.push((x.title_name.clone(), rel));
    }
    let skipped: Vec<_> = analysis
        .titles
        .iter()
        .map(|t| t.name.trim_start_matches("raw/"))
        .filter(|n| !items.iter().any(|(t, _)| t == n))
        .collect();
    if !skipped.is_empty() {
        println!("  Left in the job directory: {}", skipped.join(", "));
    }
    show_track_drops(job, cfg, &items, &opts.drop_tracks)?;
    println!();
    if !apply {
        println!("  Nothing was filed. Re-run with --apply --accept-inferred to file it.");
        return Ok(true);
    }
    if !accept_inferred {
        println!("  --apply given without --accept-inferred, so nothing was filed.");
        return Ok(true);
    }

    // Names given by hand corroborate nothing, so they cap the whole filing.
    let confidence = if named.is_empty() {
        best.confidence
    } else {
        best.confidence.min(Confidence::Weak)
    };
    let failures = file_titles(
        &job.id,
        &items,
        &format!("{}{year_part}", film.title),
        "movies",
        if named.is_empty() {
            "inference (title + runtime, movie)"
        } else {
            "inference (title + runtime, movie; extras named by hand)"
        },
        confidence,
        &format!("tmdb movie {}", film.id),
        &opts.drop_tracks,
        &opts.keep_languages,
        cfg,
    )?;
    println!();
    if failures > 0 {
        println!("The film was not filed.");
    } else {
        println!(
            "Filed as {confidence}. Run `dump-o-matic migrate` to place {}.",
            if items.len() > 1 { "them" } else { "it" }
        );
    }
    Ok(true)
}

/// The extras the operator named, checked against the titles the job holds.
///
/// `feature` is the title filed as the film itself, if this disc has one; it cannot also
/// be an extra.
fn read_extras(
    analysis: &dumo_identify::DiscAnalysis,
    specs: &[String],
    feature: Option<&str>,
) -> Result<Vec<dumo_identify::extras::Extra>> {
    let mut named: Vec<dumo_identify::extras::Extra> = Vec::new();
    for spec in specs {
        let x = dumo_identify::extras::parse_spec(spec).map_err(anyhow::Error::msg)?;
        if !analysis
            .titles
            .iter()
            .any(|t| t.name.trim_start_matches("raw/") == x.title_name)
        {
            bail!("--extra {spec:?}: this disc has no title named {:?}", x.title_name);
        }
        if feature == Some(x.title_name.as_str()) {
            bail!("--extra {spec:?}: that title is the film itself");
        }
        if let Some(d) = named.iter().find(|n| {
            n.title_name == x.title_name || (n.category == x.category && n.name.eq_ignore_ascii_case(&x.name))
        }) {
            bail!("--extra {spec:?} clashes with {:?}; each title and each name is used once", d.title_name);
        }
        named.push(x);
    }
    Ok(named)
}

/// Check each `--drop-track` against the titles being filed and their tracks, and say
/// what will be left out, so a mistyped number fails before anything is filed.
fn show_track_drops(job: &Job, cfg: &Config, items: &[(String, String)], drops: &[TrackDrop]) -> Result<()> {
    let job_dir = cfg.staging.job_dir(&job.id);
    for d in drops {
        if !items.iter().any(|(t, _)| t.trim_start_matches("raw/") == d.title) {
            bail!("--drop-track: {:?} is not among the titles being filed", d.title);
        }
        let src = title_source(&job_dir, &d.title);
        let tracks = dumo_backends::mkvmerge::tracks(&src)
            .with_context(|| format!("reading the tracks of {}", d.title))?;
        let mut selection = crate::languages::keep_all(&tracks);
        crate::languages::drop_by_hand(&mut selection, &tracks, &d.tracks)
            .map_err(|e| anyhow::anyhow!("--drop-track {}: {e}", d.title))?;
        println!("  Leaving out of {}: {}", d.title, selection.dropped.join(", "));
    }
    Ok(())
}

/// The file extension of a title as staged.
fn extension_of(analysis: &dumo_identify::DiscAnalysis, title_name: &str) -> String {
    analysis
        .titles
        .iter()
        .find(|t| t.name.trim_start_matches("raw/") == title_name)
        .and_then(|t| std::path::Path::new(&t.name).extension())
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "mkv".into())
}

/// A disc of a film's extras: the film itself is on another disc.
///
/// The film is found by `query` ("Title (Year)") so the extras land in its folder, and
/// every title is listed with its length so each can be named with `--extra`. Nothing
/// here can be inferred from the titles, which is why a title left unnamed is simply
/// left in the job.
#[allow(clippy::too_many_arguments)]
fn identify_film_extras(
    job: &Job,
    analysis: &dumo_identify::DiscAnalysis,
    client: &dumo_identify::tmdb::TmdbClient,
    query: &str,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
    opts: &MovieOptions,
) -> Result<()> {
    use dumo_identify::{extras, movie};

    let (name, year) = movie::split_year(query);
    println!();
    println!("  Extras disc: searching TMDB movies for {name:?} ...");
    let found = client.search_movie(&name).context("searching TMDB")?;
    let Some(film) = found
        .iter()
        .find(|m| year.map(|y| m.year() == Some(y)).unwrap_or(true))
    else {
        println!("  No film matched. Name it with --show \"<title> (<year>)\".");
        return Ok(());
    };
    if year.is_none() && found.iter().filter(|m| m.title == film.title).count() > 1 {
        println!("  Several films share that name; add the year to --show, e.g. \"Title (1986)\".");
        return Ok(());
    }

    let folder = library_name(cfg, "movies", film.id)
        .unwrap_or_else(|| extras::film_folder(&sanitise(&film.title), film.year(), film.id));
    println!("  Film: {folder}  [tmdb:{}]  — extras go in movies/{folder}/", film.id);
    let year_part = film.year().map(|y| format!(" ({y})")).unwrap_or_default();
    file_named_extras(
        job,
        analysis,
        cfg,
        (apply, accept_inferred),
        opts,
        NamedExtras {
            title: &format!("{}{year_part}", film.title),
            slug: "movies",
            matched_on: "inference (film named by hand; extras named by hand)",
            source: &format!("tmdb movie {}", film.id),
            path: &|category, name, ext| extras::extra_path(&folder, category, name, ext),
        },
    )
}

/// A disc of a series' extras, or the extras left in a job once its episodes are filed.
///
/// The series is found by `query` ("Name" or "Name (Year)") so the extras land in the
/// show's own folder, where Plex reads a show's extras from a subfolder per kind. As with
/// a film's, nothing names an extra but the operator, so a title left unnamed stays in
/// the job.
#[allow(clippy::too_many_arguments)]
fn identify_series_extras(
    job: &Job,
    analysis: &dumo_identify::DiscAnalysis,
    client: &dumo_identify::tmdb::TmdbClient,
    query: &str,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
    opts: &MovieOptions,
) -> Result<()> {
    use dumo_identify::{extras, movie};

    let (name, year) = movie::split_year(query);
    println!();
    println!("  Extras of a series: searching TMDB for {name:?} ...");
    let found = client.search_tv(&name).context("searching TMDB")?;
    let exact: Vec<_> = found
        .iter()
        .filter(|s| s.name.eq_ignore_ascii_case(name.trim()))
        .filter(|s| year.map(|y| s.year() == Some(y)).unwrap_or(true))
        .collect();
    let series = match (exact.as_slice(), found.first()) {
        ([one], _) => *one,
        ([], Some(first)) if year.map(|y| first.year() == Some(y)).unwrap_or(true) => first,
        ([], _) => {
            println!("  No series matched. Name it with --show \"<name>\" or \"<name> (<year>)\".");
            return Ok(());
        }
        (_, _) => {
            println!("  Several series share that name; add the year to --show, e.g. \"Name (2005)\".");
            return Ok(());
        }
    };
    let show = match series.year() {
        Some(y) => format!("{} ({y})", sanitise(&series.name)),
        None => sanitise(&series.name),
    };
    let folder = show_folder(cfg, &show, Some(series.id));
    println!("  Series: {folder}  [tmdb:{}]  — extras go in tv/{folder}/", series.id);
    file_named_extras(
        job,
        analysis,
        cfg,
        (apply, accept_inferred),
        opts,
        NamedExtras {
            title: &show,
            slug: "tv",
            matched_on: "inference (series named by hand; extras named by hand)",
            source: &format!("tmdb series {}", series.id),
            path: &|category, name, ext| extras::show_extra_path(&folder, category, name, ext),
        },
    )
}

/// Where a disc's extras go and how their filing is recorded.
struct NamedExtras<'a> {
    /// The film or series, as its filings record it: `Name (Year)`.
    title: &'a str,
    /// `movies` or `tv`.
    slug: &'a str,
    matched_on: &'a str,
    source: &'a str,
    /// The staging-relative path of an extra, from its kind, name and extension.
    path: &'a dyn Fn(dumo_identify::extras::Category, &str, &str) -> String,
}

/// List a disc's titles with the extra each was named as, and file those that were.
fn file_named_extras(
    job: &Job,
    analysis: &dumo_identify::DiscAnalysis,
    cfg: &Config,
    (apply, accept_inferred): (bool, bool),
    opts: &MovieOptions,
    to: NamedExtras,
) -> Result<()> {
    use dumo_identify::extras;

    let named = read_extras(analysis, &opts.extras, None)?;
    let shown = format!("ready/{}/", to.slug);
    let mut items = Vec::new();
    println!();
    println!("  Titles:");
    for t in &analysis.titles {
        let n = t.name.trim_start_matches("raw/");
        match named.iter().find(|x| x.title_name == n) {
            Some(x) => {
                let rel = (to.path)(x.category, &sanitise(&x.name), &extension_of(analysis, n));
                println!("    {n:<16} {:>9}  -> {}", t.duration_hms(), rel.trim_start_matches(shown.as_str()));
                items.push((n.to_string(), rel));
            }
            None => println!("    {n:<16} {:>9}  not named; stays in the job", t.duration_hms()),
        }
    }
    println!();
    if !items.is_empty() {
        show_track_drops(job, cfg, &items, &opts.drop_tracks)?;
    }
    if items.is_empty() {
        println!("  Name each extra with --extra \"TITLE=Category/Name\", where Category is one of:");
        println!("    {}", extras::Category::ALL.map(|c| c.folder()).join(", "));
        return Ok(());
    }
    if !apply {
        println!("  Nothing was filed. Re-run with --apply --accept-inferred to file it.");
        return Ok(());
    }
    if !accept_inferred {
        println!("  --apply given without --accept-inferred, so nothing was filed.");
        return Ok(());
    }
    let failures = file_titles(
        &job.id,
        &items,
        to.title,
        to.slug,
        to.matched_on,
        Confidence::Weak,
        to.source,
        &opts.drop_tracks,
        &opts.keep_languages,
        cfg,
    )?;
    println!();
    if failures > 0 {
        println!("{failures} extra(s) were not filed.");
    } else {
        println!("Filed as weak. Run `dump-o-matic migrate` to place them.");
    }
    Ok(())
}

/// Place each title of a series disc by its dialogue alone, against reference subtitles
/// of every episode of the season.
///
/// For a disc the episode matcher cannot handle: one holding more titles than the season
/// has episodes, in no order runtime or disc position can follow. Each title goes to the
/// episode whose reference it shares most with, and only where that clears the same bar
/// the reference check uses to confirm a proposal. Two titles placed at one episode are
/// two copies of it and are not filed until a person chooses; titles placed nowhere
/// stay in the job.
#[allow(clippy::too_many_arguments)]
fn identify_by_reference(
    job: &Job,
    analysis: &dumo_identify::DiscAnalysis,
    client: &dumo_identify::tmdb::TmdbClient,
    query: &str,
    season: Option<u32>,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
) -> Result<()> {
    use dumo_identify::transcript::{self, Verdict};

    let Some(season) = season else {
        println!("  The label names no season, which placing by reference needs.");
        return Ok(());
    };
    println!();
    println!("  Searching TMDB for {query:?} ...");
    let shows = client.search_tv(query).context("searching TMDB")?;
    let Some(series) = shows.first() else {
        println!("  No series matched. Try --show \"<title>\".");
        return Ok(());
    };
    let show = format!(
        "{}{}",
        sanitise(&series.name),
        series.year().map(|y| format!(" ({y})")).unwrap_or_default()
    );
    let folder = show_folder(cfg, &show, Some(series.id));
    let listing = client
        .season(series.id, season)
        .with_context(|| format!("fetching season {season}"))?;
    println!(
        "  Series: {show}  [tmdb:{}]; season {season}, {} episodes",
        series.id,
        listing.episodes.len()
    );

    let keys: Vec<(u32, u32)> = listing.episodes.iter().map(|e| (season, e.number)).collect();
    println!("  Fetching reference subtitles for the season ...");
    let Some(mut references) = crate::refsubs::references_for(cfg, series.id, &keys)? else {
        println!("  Reference subtitles are not configured, so nothing can be placed this way.");
        return Ok(());
    };
    let have = references.iter().filter(|r| r.is_some()).count();
    println!("  {have} of {} episodes have a reference", keys.len());

    let mut dialogue: std::collections::HashMap<String, transcript::Phrases> = Default::default();
    for t in &analysis.titles {
        let name = t.name.trim_start_matches("raw/").to_string();
        let phrases = crate::refsubs::title_phrases(cfg, &job.id, &name);
        dialogue.insert(name, phrases);
    }

    // A two-part episode TMDB lists as one is two on OpenSubtitles, which puts every
    // later episode a number higher there. The listing suggests it; the titles decide,
    // by which numbering confirms more of them.
    let mut mapped_halves: Option<Vec<Option<(transcript::Phrases, transcript::Phrases, bool)>>> = None;
    let entries: Vec<(u32, Option<u32>)> =
        listing.episodes.iter().map(|e| (e.number, e.runtime_mins)).collect();
    if let Some(numbers) = dumo_identify::numbering::subtitle_numbers(&entries) {
        let doubles: Vec<String> = numbers
            .iter()
            .zip(&listing.episodes)
            .filter(|(n, _)| n.len() == 2)
            .map(|(_, e)| format!("E{:02}", e.number))
            .collect();
        println!(
            "  TMDB lists {} as one episode of double length; OpenSubtitles numbers a two-parter's \
             halves apart, which would put the episodes after it one number higher there.",
            doubles.join(" and ")
        );
        if let Some(m) = crate::refsubs::references_mapped(cfg, series.id, season, &numbers)? {
            let confirmed = |refs: &[Option<transcript::Phrases>]| {
                dialogue
                    .values()
                    .filter(|p| matches!(transcript::place(p, refs), Some((_, Verdict::Confirmed { .. }))))
                    .count()
            };
            let (plain, shifted) = (confirmed(&references), confirmed(&m.references));
            println!("  Titles confirmed by TMDB's numbering: {plain}; by the shifted numbering: {shifted}");
            if shifted > plain {
                println!("  Placing by the shifted numbering.");
                references = m.references;
                mapped_halves = Some(m.halves);
            } else {
                println!("  Keeping TMDB's numbering.");
            }
        }
    }

    println!();
    println!("  Titles:");
    let mut placed: Vec<dumo_identify::matching::TitleMatch> = Vec::new();
    for t in &analysis.titles {
        let name = t.name.trim_start_matches("raw/").to_string();
        let phrases = dialogue.get(&name).cloned().unwrap_or_else(|| transcript::Phrases::from_text(""));
        let line = match transcript::place(&phrases, &references) {
            Some((at, Verdict::Confirmed { share, .. }))
                if dumo_identify::versions::is_clip(
                    t.duration_secs,
                    listing.episodes[at].runtime_mins.map(|m| f64::from(m) * 60.0),
                ) =>
            {
                let e = &listing.episodes[at];
                format!(
                    "not placed: a clip of S{season:02}E{:02} ({:.0}%), {:.0} min of its {} min",
                    e.number,
                    share * 100.0,
                    t.duration_secs / 60.0,
                    e.runtime_mins.unwrap_or_default()
                )
            }
            Some((at, Verdict::Confirmed { share, next_best })) => {
                let e = &listing.episodes[at];
                placed.push(dumo_identify::matching::TitleMatch {
                    through: None,
                    title_name: name.clone(),
                    title_mins: t.duration_secs / 60.0,
                    episode: e.clone(),
                    delta_mins: e
                        .runtime_mins
                        .map(|rt| (t.duration_secs / 60.0 - f64::from(rt)).abs())
                        .unwrap_or(f64::NAN),
                });
                format!(
                    "-> S{season:02}E{:02} {}  ({:.0}%, next {:.0}%)",
                    e.number,
                    truncate(&e.name, 40),
                    share * 100.0,
                    next_best * 100.0
                )
            }
            Some((at, Verdict::Inconclusive { share, next_best }))
            | Some((at, Verdict::Contradicted { share, better_share: next_best, .. })) => format!(
                "not placed: closest S{season:02}E{:02} at {:.0}%, next {:.0}%",
                listing.episodes[at].number,
                share * 100.0,
                next_best * 100.0
            ),
            Some((_, Verdict::Unchecked)) | None => {
                "not placed: too little dialogue to compare".to_string()
            }
        };
        println!("    {name:<34} {:>9}  {line}", t.duration_hms());
    }

    // An episode found in several titles is kept once. Some are the same playlist
    // twice, some carry commentaries, some are an extended cut in standard definition;
    // the sharpest picture without commentaries is kept. And some are not versions but
    // the two halves of an episode the listing counts as one, which the halves of its
    // reference subtitle tell apart: those are kept as part 1 and part 2.
    use dumo_identify::versions::{self, Candidate, Piece};
    let job_dir = cfg.staging.job_dir(&job.id);
    let candidate = |title: &str| -> Candidate {
        let f = dumo_backends::ffprobe::probe(&title_source(&job_dir, title)).ok();
        Candidate {
            name: title.to_string(),
            height: f
                .as_ref()
                .and_then(|f| f.streams.iter().filter(|s| s.kind == "video").filter_map(|s| s.height).max())
                .unwrap_or(0),
            audio_tracks: f
                .as_ref()
                .map(|f| f.streams.iter().filter(|s| s.kind == "audio").count())
                .unwrap_or(0),
            duration_secs: f.as_ref().map(|f| f.duration_secs).unwrap_or(0.0),
        }
    };
    let mut by_episode: std::collections::BTreeMap<u32, Vec<&dumo_identify::matching::TitleMatch>> =
        Default::default();
    for m in &placed {
        by_episode.entry(m.episode.number).or_default().push(m);
    }

    // (title, episode, part) for every title kept.
    let mut kept: Vec<(dumo_identify::matching::TitleMatch, Option<u8>)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for (number, matches) in &by_episode {
        let episode = &matches[0].episode;
        let runtime = episode.runtime_mins.map(|m| f64::from(m) * 60.0);
        if matches.len() == 1 {
            kept.push((matches[0].clone(), None));
            continue;
        }
        let at = listing.episodes.iter().position(|e| e.number == *number);
        let halves = match (&mapped_halves, at) {
            (Some(h), Some(i)) => h[i].clone(),
            _ => crate::refsubs::reference_halves(cfg, series.id, season, *number)
                .map(|(a, b)| (a, b, false)),
        };
        let piece_of = |m: &dumo_identify::matching::TitleMatch| match (&halves, dialogue.get(&m.title_name)) {
            (Some((a, b, true)), Some(t)) => versions::piece_of_separate(t, a, b),
            (Some((a, b, false)), Some(t)) => versions::piece(t, a, b),
            _ => Piece::Whole,
        };
        let mut groups: std::collections::BTreeMap<Option<u8>, Vec<&dumo_identify::matching::TitleMatch>> =
            Default::default();
        for m in matches {
            let part = match piece_of(m) {
                Piece::Whole => None,
                Piece::Part(p) => Some(p),
            };
            groups.entry(part).or_default().push(m);
        }
        // The whole episode in one title is preferred over its halves when both exist.
        let chosen: Vec<(Option<u8>, Vec<&dumo_identify::matching::TitleMatch>)> = match groups.remove(&None) {
            Some(whole) => vec![(None, whole)],
            None => groups.into_iter().collect(),
        };
        let mut said = Vec::new();
        for (part, titles) in chosen {
            let cands: Vec<Candidate> = titles.iter().map(|m| candidate(&m.title_name)).collect();
            let target = if part.is_some() { runtime.map(|r| r / 2.0) } else { runtime };
            let Some(i) = versions::keep(&cands, target) else { continue };
            let c = &cands[i];
            said.push(format!(
                "{}{} ({}p, {} audio, {:.0} min; of {})",
                part.map(|p| format!("pt{p} ")).unwrap_or_default(),
                c.name.rsplit_once('_').map(|(_, t)| t).unwrap_or(&c.name),
                c.height,
                c.audio_tracks,
                c.duration_secs / 60.0,
                titles.len()
            ));
            kept.push((titles[i].clone(), part));
        }
        notes.push(format!("S{season:02}E{number:02}: kept {}", said.join(", ")));
    }

    let missing: Vec<String> = listing
        .episodes
        .iter()
        .filter(|e| !by_episode.contains_key(&e.number))
        .map(|e| format!("E{:02}", e.number))
        .collect();
    println!();
    println!(
        "  {} title(s) placed at {} episode(s); {} not placed. Keeping {} title(s):",
        placed.len(),
        by_episode.len(),
        analysis.titles.len() - placed.len(),
        kept.len()
    );
    for n in &notes {
        println!("    {n}");
    }
    if !missing.is_empty() {
        println!("    Not on this disc: {}", missing.join(" "));
    }

    let items: Vec<(String, String)> = kept
        .iter()
        .map(|(m, part)| {
            let ext = title_source(&job_dir, &m.title_name)
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_else(|| "mkv".into());
            let name = format!(
                "{show} S{:02}E{:02} - {}{}.{ext}",
                m.episode.season,
                m.episode.number,
                sanitise(&m.episode.name),
                part.map(|p| format!(" - pt{p}")).unwrap_or_default()
            );
            (
                m.title_name.clone(),
                format!("ready/tv/{folder}/Season {:02}/{name}", m.episode.season),
            )
        })
        .collect();
    println!();
    println!("  Proposed names:");
    for (title, rel) in &items {
        println!("    {:<36} {}", title, rel.trim_start_matches("ready/"));
    }
    println!();
    if !apply {
        println!("  Nothing was filed. Re-run with --apply --accept-inferred to file these.");
        return Ok(());
    }
    if !accept_inferred {
        println!("  --apply given without --accept-inferred, so nothing was filed.");
        return Ok(());
    }
    let failures = file_titles(
        &job.id,
        &items,
        &show,
        "tv",
        "reference subtitles (each title placed by its dialogue)",
        Confidence::Strong,
        &format!("tmdb series {}", series.id),
        &[],
        &[],
        cfg,
    )?;
    println!();
    if failures > 0 {
        println!("{failures} title(s) were not filed.");
    } else {
        println!("Filed as strong. Run `dump-o-matic migrate` to place them.");
    }
    Ok(())
}

/// Match a bonus disc's titles against the specials (season 0) of the candidate series.
///
/// Each candidate's specials are tried and the one matching the most titles wins. Titles
/// that fit no special stay in the job directory, as extras do.
fn identify_bonus_disc(
    job: &Job,
    titles: &[dumo_identify::matching::DiscTitle],
    shows: &[dumo_identify::tmdb::TvResult],
    client: &dumo_identify::tmdb::TmdbClient,
    cfg: &Config,
    apply: bool,
    accept_inferred: bool,
    assign: &[String],
    keep_languages: &[String],
) -> Result<()> {
    const MAX_CANDIDATES: usize = 4;
    let mut best: Option<(
        &dumo_identify::tmdb::TvResult,
        dumo_identify::tmdb::Season,
        dumo_identify::specials::SpecialsMatch,
    )> = None;
    for c in shows.iter().take(MAX_CANDIDATES) {
        let Ok(specials) = client.season(c.id, 0) else {
            println!("    {:<34} no specials listed", truncate(&c.name, 34));
            continue;
        };
        let r = dumo_identify::specials::match_specials(titles, &specials);
        println!(
            "    {:<34} {} of {} title(s) match one of {} specials",
            truncate(&c.name, 34),
            r.matched.len(),
            titles.len(),
            specials.episodes.len()
        );
        if best.as_ref().map(|(_, _, b)| r.matched.len() > b.matched.len()).unwrap_or(true) {
            best = Some((c, specials, r));
        }
    }
    let Some((candidate, specials, mut result)) =
        best.filter(|(_, _, r)| !r.matched.is_empty() || !assign.is_empty())
    else {
        println!("  No title matched a special. They stay in the job directory as extras.");
        return Ok(());
    };

    // Hand-confirmed pairings replace whatever the dialogue proposed for those titles.
    let mut by_hand = 0usize;
    for a in assign {
        let Some((title_name, code)) = a.split_once('=') else {
            anyhow::bail!("--assign {a:?}: expected TITLE=S00Enn");
        };
        // `TITLE=extra` leaves a title out, as on an episode disc: one the dialogue matched
        // to a special it is not, such as an episode filed from this disc already.
        if code.trim().eq_ignore_ascii_case("extra") {
            if !titles.iter().any(|t| t.name == title_name.trim()) {
                anyhow::bail!("--assign {a:?}: this disc has no title named {title_name:?}");
            }
            result.matched.retain(|(m, _)| m.title_name != title_name.trim());
            continue;
        }
        let number = code
            .trim()
            .to_ascii_uppercase()
            .strip_prefix("S00E")
            .and_then(|n| n.parse::<u32>().ok())
            .with_context(|| format!("--assign {a:?}: expected a special like S00E14"))?;
        let Some(title) = titles.iter().find(|t| t.name == title_name.trim()) else {
            anyhow::bail!("--assign {a:?}: this disc has no title named {title_name:?}");
        };
        let Some(episode) = specials.episodes.iter().find(|e| e.number == number) else {
            anyhow::bail!("--assign {a:?}: {} lists no special {number}", candidate.name);
        };
        result.matched.retain(|(m, _)| m.title_name != title.name);
        result.unmatched.retain(|(name, _)| *name != title.name);
        // Two titles assigned the one special is a mistake; a title the dialogue put
        // there gives way to the one placed by hand, and is left unplaced.
        if let Some(i) = result.matched.iter().position(|(m, _)| m.episode.number == number) {
            if result.matched[i].1.is_nan() {
                anyhow::bail!("--assign {a:?}: another title is also assigned S00E{number:02}");
            }
            let (m, margin) = result.matched.remove(i);
            result.unmatched.push((m.title_name.clone(), Some((m, margin))));
        }
        let mins = title.duration_secs / 60.0;
        result.matched.push((
            dumo_identify::matching::TitleMatch {
                through: None,
                title_name: title.name.clone(),
                title_mins: mins,
                episode: episode.clone(),
                delta_mins: episode
                    .runtime_mins
                    .map(|rt| (mins - f64::from(rt)).abs())
                    .unwrap_or(f64::NAN),
            },
            f64::NAN,
        ));
        by_hand += 1;
    }
    if by_hand > 0 {
        result.evidence.insert(
            0,
            format!("{by_hand} title(s) assigned by hand with --assign, not by the dialogue match"),
        );
    }

    let year = candidate
        .year()
        .map(|y| format!(" ({y})"))
        .unwrap_or_default();
    println!();
    println!("  Series: {}{}  [tmdb:{}]", candidate.name, year, candidate.id);
    for (m, margin) in &result.matched {
        let how = if margin.is_nan() {
            "assigned by hand".to_string()
        } else {
            format!("fit +{margin:.1}")
        };
        println!(
            "    {:<16} {:>5.0} min  ->  S00E{:02} {:<44} ({how}, {})",
            m.title_name,
            m.title_mins,
            m.episode.number,
            truncate(&m.episode.name, 44),
            delta_note(m.delta_mins)
        );
    }
    for (name, closest) in &result.unmatched {
        match closest {
            Some((m, x)) => println!(
                "    {name:<16} {:>5.0} min  ->  not matched; closest S00E{:02} {} only +{x:.1}",
                m.title_mins,
                m.episode.number,
                truncate(&m.episode.name, 36)
            ),
            None => println!("    {name:<16}           ->  not matched; no special fits at all"),
        }
    }
    println!(
        "  Confidence: {}  (inferred — only exact hash matches are filed unattended)",
        result.confidence
    );
    for e in &result.evidence {
        println!("    - {e}");
    }
    println!();
    println!("  Proposed names:");
    let show = format!("{}{}", sanitise(&candidate.name), year);
    let folder = show_folder(cfg, &show, Some(candidate.id));
    for (m, _) in &result.matched {
        println!(
            "    tv/{folder}/Season {:02}/{show} S{:02}E{:02} - {}.mkv",
            m.episode.season,
            m.episode.season,
            m.episode.number,
            sanitise(&m.episode.name)
        );
    }
    println!();
    let proposals: Vec<_> = result.matched.iter().map(|(m, _)| (job.id.as_str(), m)).collect();
    if !crate::refsubs::permits_filing(crate::refsubs::check(cfg, candidate.id, &proposals)?) {
        return Ok(());
    }
    println!();
    if !apply {
        println!("  Nothing was filed. Re-run with --apply --accept-inferred to file these.");
        return Ok(());
    }
    if !accept_inferred {
        println!("  --apply given without --accept-inferred, so nothing was filed.");
        return Ok(());
    }
    let matches: Vec<_> = result.matched.iter().map(|(m, _)| m.clone()).collect();
    println!("Filing {} title(s) as an inferred match.", matches.len());
    let failures = file_episodes(
        &job.id,
        &matches,
        &show,
        &folder,
        &candidate.name,
        &if by_hand > 0 {
            format!("inference (dialogue, bonus disc against specials; {by_hand} assigned by hand)")
        } else {
            "inference (dialogue, bonus disc against specials)".to_string()
        },
        result.confidence,
        keep_languages,
        cfg,
    )?;
    println!();
    if failures > 0 {
        println!("{failures} title(s) were not filed; everything else is in ready/tv.");
    }
    println!("Filed as {}. Run `dump-o-matic migrate` to place them.", result.confidence);
    Ok(())
}

/// Strip characters that are awkward or illegal in filenames.
fn sanitise(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' => '-',
            ':' => ' ',
            '?' | '*' | '"' | '<' | '>' | '|' => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The folder a show is filed in, tagged with its TMDB ID as Plex asks: the library's
/// own folder for that ID where there is one, so a show it spells differently is not
/// split in two, and otherwise `Name (Year) {tmdb-ID}`. A show of its own (`--as-show`)
/// is no TMDB entry, and is filed under its name alone.
fn show_folder(cfg: &Config, show: &str, id: Option<u64>) -> String {
    match id {
        Some(id) => library_name(cfg, "tv", id)
            .unwrap_or_else(|| dumo_identify::plexname::folder_name(show, None, id)),
        None => show.to_string(),
    }
}

/// The name the library already gives the show or film with this TMDB ID: a folder's
/// name, or a film file's without its extension.
fn library_name(cfg: &Config, category: &str, id: u64) -> Option<String> {
    cfg.destinations
        .iter()
        .filter(|d| d.accepts(category))
        .filter_map(|d| std::fs::read_dir(&d.root).ok())
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            match e.path().is_dir() {
                true => name,
                false => name.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or(name),
            }
        })
        .find(|n| dumo_identify::plexname::tmdb_id(n) == Some(id))
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Identify several video discs together, using the constraint that a box set holds
/// consecutive, non-overlapping episodes in disc order.
///
/// This is materially stronger than matching discs one at a time. Runtimes routinely
/// tie between adjacent windows; requiring the whole set to be consistent usually
/// leaves exactly one arrangement standing.
fn solve_video_set(
    dirs: &[PathBuf],
    cfg: &Config,
    show_override: Option<&str>,
    accept_inferred: bool,
    min_length: Option<u32>,
) -> Result<()> {
    use dumo_identify::discset::{self, GroupInput};
    use dumo_identify::matching::{self, DiscTitle};
    use dumo_identify::video::{self as vid, TitleInput};

    let mut inputs: Vec<GroupInput> = Vec::new();

    for dir in dirs {
        let job = match Job::load(dir) {
            Ok(j) => j,
            Err(_) => continue,
        };
        let kind = job.probe.as_ref().map(|p| p.content.kind);
        if !matches!(kind, Some(MediaKind::DvdVideo) | Some(MediaKind::BluRayVideo)) {
            continue;
        }
        let label = job
            .probe
            .as_ref()
            .and_then(|p| p.content.title_guess.clone())
            .unwrap_or_default();

        let mut title_inputs = Vec::new();
        for a in job.artifacts.iter().filter(|a| {
            let p = a.relative_path.to_ascii_lowercase();
            p.ends_with(".mkv") || p.ends_with(".mp4") || p.ends_with(".m2ts")
        }) {
            let path = dir.join(&a.relative_path);
            if !path.is_file() {
                continue;
            }
            let f = dumo_backends::ffprobe::probe(&path)
                .with_context(|| format!("probing {}", path.display()))?;
            title_inputs.push(TitleInput {
                name: a.relative_path.clone(),
                duration_secs: f.duration_secs,
                chapters: f.chapter_count(),
                display_aspect: f.display_aspect(),
            });
        }
        if title_inputs.is_empty() {
            continue;
        }

        let analysis = vid::analyse(&title_inputs, analysis_params(min_length));
        // Pull dialogue for each main title. This is what lets the solver do better
        // than runtime alone: two episodes of a series often run to the same minute, but
        // they do not say the same words. Extras have no subtitle track and score on
        // runtime as before.
        let mut titles: Vec<DiscTitle> = Vec::new();
        let mut silent: Vec<(usize, std::path::PathBuf)> = Vec::new();
        for t in analysis.main_titles() {
            let path = dir.join(&t.name);
            print!("  reading dialogue from {} ... ", t.name);
            std::io::stdout().flush().ok();
            let (dialogue, cards, commentary) = read_dialogue(&path);
            if commentary {
                println!("an audio commentary, not an episode: set aside");
                continue;
            }
            match &dialogue {
                Some(w) => print!("{} words", w.len()),
                None => print!("no subtitle track"),
            }
            match dumo_identify::cards::first(&cards) {
                Some(c) => println!(", {}", c.describe()),
                None => println!(),
            }
            if dialogue.is_none() {
                silent.push((titles.len(), path.clone()));
            }
            titles.push(DiscTitle {
                name: t.name.trim_start_matches("raw/").to_string(),
                duration_secs: t.duration_secs,
                dialogue,
                cards,
            });
        }
        read_cards_on_screen(&mut titles, &silent, &dir);
        if titles.is_empty() {
            continue;
        }
        matching::sort_by_title_index(&mut titles);

        inputs.push(GroupInput {
            job_id: job.id.clone(),
            label,
            titles,
        });
    }

    if inputs.is_empty() {
        println!("No video jobs with main titles found.");
        return Ok(());
    }

    // Decide what a set is from the discs themselves, not from however the caller
    // happened to filter the job list. Grouping unrelated series together would turn a
    // selection accident into confident episode assignments.
    let groups = discset::group_into_sets(&inputs);
    println!("Grouped {} disc(s) into {} set(s):", inputs.len(), groups.len());
    for g in &groups {
        println!();
        println!("  Set {:?}", g.series_key);
        for d in &g.discs {
            println!(
                "    disc {:<3} {} main title(s)  {}",
                if d.disc_number == 0 {
                    "?".to_string()
                } else {
                    d.disc_number.to_string()
                },
                d.titles.len(),
                d.job_id
            );
        }
        for e in &g.evidence {
            println!("      - {e}");
        }
        for w in &g.warnings {
            println!("      ! {w}");
        }
        if !g.is_orderable() {
            println!(
                "      -> not solved as a set: {}",
                if g.discs.len() < 2 {
                    "a single disc gains nothing from the set constraint"
                } else {
                    "the ordering is not established, so the constraint would be a guess"
                }
            );
        }
    }

    let solvable: Vec<&discset::SetGroup> = groups.iter().filter(|g| g.is_orderable()).collect();
    if solvable.is_empty() {
        println!();
        println!("No set can be solved jointly. Identify these discs individually instead");
        println!("(drop --set), or correct the volume labels.");
        return Ok(());
    }
    if solvable.len() > 1 {
        println!();
        println!("Several independent sets found; solving each separately.");
    }

    for group in solvable {
        solve_one_set(group, cfg, show_override, accept_inferred)?;
    }
    Ok(())
}

/// Solve a single, verified set against TMDB.
fn solve_one_set(
    group: &dumo_identify::discset::SetGroup,
    cfg: &Config,
    show_override: Option<&str>,
    accept_inferred: bool,
) -> Result<()> {
    use dumo_identify::discset;

    let discs = &group.discs;
    let query = show_override
        .map(str::to_string)
        .unwrap_or_else(|| dumo_identify::matching::search_terms(&group.series_key));
    if query.trim().is_empty() {
        println!("No search term for this set; pass --show.");
        return Ok(());
    }

    let client = match dumo_identify::tmdb::TmdbClient::from_config(&cfg.api) {
        Ok(c) => c,
        Err(e) => {
            println!("Naming unavailable: {e}");
            return Ok(());
        }
    };

    println!();
    println!("Searching TMDB for {query:?} ...");
    let shows = client.search_tv(&query).context("searching TMDB")?;
    if shows.is_empty() {
        println!("No series matched. Try --show \"<title>\".");
        return Ok(());
    }

    // Rank candidate series by how well the whole set fits, not by search position.
    let mut best: Option<(&dumo_identify::tmdb::TvResult, discset::SetSolution)> = None;
    for c in shows.iter().take(4) {
        let Ok(nums) = client.tv_season_numbers(c.id) else {
            continue;
        };
        let mut seasons = Vec::new();
        for n in nums.iter().filter(|n| **n > 0) {
            if let Ok(s) = client.season(c.id, *n) {
                seasons.push(s);
            }
        }
        if let Some(sol) = discset::solve(&discs, &seasons) {
            println!(
                "  {:<34} score {:>5.3}   runtimes {:>4.1} min/title out",
                truncate(&format!("{} ({})", c.name,
                    c.year().map(|y| y.to_string()).unwrap_or("?".into())), 34),
                1.0 - sol.mean_cost,
                sol.mean_delta
            );
            // Rank on the combined signal, not runtime alone: a series whose episode
            // lengths happen to line up should not beat one whose dialogue matches.
            if best.as_ref().map(|(_, b)| sol.mean_cost < b.mean_cost).unwrap_or(true) {
                best = Some((c, sol));
            }
        }
    }

    let Some((series, solution)) = best else {
        println!("No candidate series could hold this set.");
        return Ok(());
    };

    let year = series.year().map(|y| format!(" ({y})")).unwrap_or_default();
    println!();
    println!("Series: {}{}  [tmdb:{}]", series.name, year, series.id);
    println!("Season: {}", solution.season);
    println!(
        "Confidence: {}  ({})",
        solution.confidence,
        if solution.confidence.is_auto_acceptable() {
            "eligible for unattended acceptance"
        } else {
            "inferred — only exact hash matches are filed unattended"
        }
    );
    for e in &solution.evidence {
        println!("  - {e}");
    }

    // Show the signals separately. Where they disagree, that disagreement is the most
    // useful thing on screen — it is what a reviewer should be looking at.
    println!();
    println!(
        "  {:<18} {:>8} {:>9}   {:<7} {:<8}",
        "title", "runtime", "dialogue", "rt pick", "dlg pick"
    );
    for v in &solution.verdicts {
        println!(
            "  {:<18} {:>8.2} {:>9}   E{:02}     {:<8} {}",
            truncate(&v.title_name, 18),
            v.scores.runtime,
            v.scores
                .subtitle
                .map(|s| format!("{s:.2}"))
                .unwrap_or_else(|| "-".into()),
            v.runtime_pick,
            v.subtitle_pick
                .map(|p| format!("E{p:02}"))
                .unwrap_or_else(|| "-".into()),
            match (v.subtitle_confirms(), v.runtime_confirms()) {
                (true, true) => "both confirm",
                (true, false) => "dialogue confirms",
                (false, true) => "runtime confirms",
                (false, false) => "",
            }
        );
    }

    println!();
    let show = format!("{}{}", sanitise(&series.name), year);
    let folder = show_folder(cfg, &show, Some(series.id));
    for p in &solution.placements {
        println!("Disc {} ({})", p.disc_number, p.job_id);
        for m in &p.matches {
            println!(
                "  {:<16} {:>5.0} min  ->  S{:02}E{:02} {:<40} ({})",
                m.title_name,
                m.title_mins,
                m.episode.season,
                m.episode.number,
                truncate(&m.episode.name, 40),
                delta_note(m.delta_mins)
            );
        }
        for m in &p.matches {
            println!(
                "    tv/{folder}/Season {:02}/{show} S{:02}E{:02} - {}.mkv",
                m.episode.season,
                m.episode.season,
                m.episode.number,
                sanitise(&m.episode.name)
            );
        }
        println!();
    }
    let proposals: Vec<_> = solution
        .placements
        .iter()
        .flat_map(|p| p.matches.iter().map(move |m| (p.job_id.as_str(), m)))
        .collect();
    if !crate::refsubs::permits_filing(crate::refsubs::check(cfg, series.id, &proposals)?) {
        return Ok(());
    }
    println!();
    if !accept_inferred {
        println!("Review the above, then re-run with --apply --accept-inferred to file it.");
        return Ok(());
    }
    apply_video_set(&solution, &series.name, &year, &folder, cfg)
}

/// File a solved set under the TV naming convention.
///
/// Every safeguard the game path has applies here, and one more. There is no hash to
/// check a video identification against — it is a judgement about runtimes and dialogue —
/// so the operator's explicit `--accept-inferred` *is* the verification, and the files
/// are recorded at the confidence the solver actually reached rather than promoted to
/// something they are not.
///
/// Nothing is deleted and nothing is overwritten: `move_verified` refuses an occupied
/// destination, and a title that fails to move leaves the rest of the set alone.
/// File one disc's titles under their episode names, and record it on the job.
///
/// Shared by the single-disc and box-set paths. They differ only in how the episode
/// numbers were reached — which `matched_on` records — not in what filing means, and
/// keeping one implementation is what stops the two drifting: the artifact-retention
/// rule below was fixed once here and would otherwise have to be fixed twice.
fn file_episodes(
    job_id: &str,
    matches: &[dumo_identify::matching::TitleMatch],
    show: &str,
    folder: &str,
    series: &str,
    matched_on: &str,
    confidence: dumo_core::Confidence,
    keep_languages: &[String],
    cfg: &Config,
) -> Result<usize> {
    let job_dir = cfg.staging.job_dir(job_id);
    let items: Vec<(String, String)> = matches
        .iter()
        .map(|m| {
            let ext = title_source(&job_dir, &m.title_name)
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_else(|| "mkv".into());
            let name = format!(
                "{show} {} - {}.{ext}",
                m.code(),
                sanitise(&m.episode.name)
            );
            let rel = format!("ready/tv/{folder}/Season {:02}/{name}", m.episode.season);
            (m.title_name.clone(), rel)
        })
        .collect();
    file_titles(
        job_id,
        &items,
        show,
        "tv",
        matched_on,
        confidence,
        &format!("tmdb series {series}"),
        &[],
        keep_languages,
        cfg,
    )
}

/// Where a ripped title lives: under `raw/`, or at the top level of an older job.
fn title_source(job_dir: &std::path::Path, title_name: &str) -> std::path::PathBuf {
    let src = job_dir.join("raw").join(title_name);
    if src.is_file() {
        src
    } else {
        job_dir.join(title_name)
    }
}

/// The wanted languages once `--keep-language` adds to them. With none configured every
/// track is kept already, so there is nothing to add to.
fn with_languages_kept(configured: Option<Vec<String>>, keep: &[String]) -> Option<Vec<String>> {
    let mut all = configured?;
    for l in keep {
        if !all.iter().any(|a| a.eq_ignore_ascii_case(l)) {
            all.push(l.clone());
        }
    }
    Some(all)
}

/// Move each `(title name, staging-relative destination)` into `ready/` and record the
/// identification on the job. Returns how many titles failed to move.
#[allow(clippy::too_many_arguments)]
fn file_titles(
    job_id: &str,
    items: &[(String, String)],
    title: &str,
    slug: &str,
    matched_on: &str,
    confidence: dumo_core::Confidence,
    source: &str,
    drops: &[TrackDrop],
    keep_languages: &[String],
    cfg: &Config,
) -> Result<usize> {
    let job_dir = cfg.staging.job_dir(job_id);
    let mut job = Job::load(&job_dir).with_context(|| format!("loading job {job_id}"))?;
    let mut filed: Vec<dumo_core::ReadyFile> = Vec::new();
    let mut moved_sources: Vec<String> = Vec::new();
    let mut trimmed: Vec<dumo_core::Trimmed> = Vec::new();
    let mut failures = 0usize;
    let languages = with_languages_kept(cfg.video.languages_for(title), keep_languages);

    for (title_name, rel) in items {
        // The solver reports the title by its staging-relative name.
        let src = title_source(&job_dir, title_name);
        let rel = rel.clone();
        let dest = cfg.staging.root.join(&rel);

        print!("  {} -> {} ... ", title_name, rel);
        std::io::stdout().flush().ok();

        if !src.is_file() {
            println!("SKIPPED — source is missing");
            failures += 1;
            continue;
        }
        let recorded = job
            .artifacts
            .iter()
            .find(|a| src.ends_with(&a.relative_path))
            .map(|a| a.sha256.clone());

        // Tracks in languages nobody asked for, or named by hand, are dropped by filing
        // a remuxed copy; the rip itself stays in the job until that copy is verified
        // at the destination, because it is the only one holding what was dropped.
        let by_hand = drops
            .iter()
            .find(|d| d.title == title_name.trim_start_matches("raw/"));
        if languages.is_some() || by_hand.is_some() {
            let tracks = match dumo_backends::mkvmerge::tracks(&src) {
                Ok(tracks) => tracks,
                Err(e) => {
                    println!("FAILED");
                    println!("     could not read its tracks: {e}");
                    println!("     Nothing was moved or deleted for this title.");
                    failures += 1;
                    continue;
                }
            };
            let mut selection = match &languages {
                Some(langs) => crate::languages::choose(&tracks, langs),
                None => crate::languages::keep_all(&tracks),
            };
            if let Some(d) = by_hand {
                if let Err(e) = crate::languages::drop_by_hand(&mut selection, &tracks, &d.tracks) {
                    println!("FAILED");
                    println!("     --drop-track: {e}");
                    println!("     Nothing was moved or deleted for this title.");
                    failures += 1;
                    continue;
                }
            }
            for note in &selection.kept_whole {
                print!("[{note}] ");
            }
            if selection.trims() {
                if dest.exists() {
                    println!("FAILED");
                    println!("     {} already exists; refusing to overwrite", dest.display());
                    failures += 1;
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let partial = dumo_core::fsops::partial_path(&dest);
                let placed = dumo_backends::mkvmerge::remux_keeping(
                    &src,
                    &partial,
                    &selection.audio,
                    &selection.subtitles,
                )
                .map_err(anyhow::Error::from)
                .and_then(|()| {
                    dumo_core::fsops::place_written(&dest).map_err(anyhow::Error::from)
                });
                match placed {
                    Ok(sha256) => {
                        let bytes = std::fs::metadata(&dest)?.len();
                        println!("trimmed: dropped {}", selection.dropped.join(", "));
                        filed.push(dumo_core::ReadyFile {
                            path: rel.clone(),
                            bytes,
                            sha256,
                            ripped_as: None,
                        });
                        let original = src
                            .strip_prefix(&job_dir)
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|_| title_name.clone());
                        trimmed.push(dumo_core::Trimmed {
                            original,
                            filed: rel,
                        });
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&partial);
                        println!("FAILED");
                        println!("     {e}");
                        println!("     Nothing was moved or deleted for this title.");
                        failures += 1;
                    }
                }
                continue;
            }
        }

        match dumo_core::fsops::move_verified(&src, &dest, recorded.as_deref()) {
            Ok(outcome) => {
                println!(
                    "{}",
                    match outcome.method {
                        dumo_core::fsops::MoveMethod::Rename => "moved",
                        dumo_core::fsops::MoveMethod::CopyVerified => "copied and verified",
                    }
                );
                let sha256 = match recorded {
                    Some(h) => h,
                    None => hash::sha256_file(&dest)?.0,
                };
                filed.push(dumo_core::ReadyFile {
                    path: rel,
                    bytes: outcome.bytes,
                    sha256,
                    ripped_as: Some(title_name.clone()),
                });
                moved_sources.push(title_name.clone());
            }
            Err(e) => {
                println!("FAILED");
                println!("     {e}");
                println!("     Nothing was moved or deleted for this title.");
                failures += 1;
            }
        }
    }

    if filed.is_empty() {
        return Ok(failures);
    }
    // Drop the artifacts that moved, matched on the name they had *here*. Matching on
    // the destination name instead is the bug this replaces: an artifact called
    // "B1_t01.mkv" never ends with "Show S01E01 - Title.mkv", so nothing was removed
    // and verify then reported every filed episode as missing from raw/.
    job.artifacts
        .retain(|a| !moved_sources.iter().any(|src| a.relative_path.ends_with(src)));

    let now = dumo_core::Identification {
        title: title.to_string(),
        platform: "TMDB".into(),
        platform_slug: slug.into(),
        matched_on: matched_on.to_string(),
        // Recorded as reached, never promoted. A filed file does not become proven
        // by having been filed.
        confidence,
        source: source.to_string(),
        files: filed,
        superseded: Vec::new(),
        trimmed,
        identified_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    job.identification = Some(merged_identification(job.identification.take(), now));
    // Filing more of a job that was already migrated leaves it with files still to place.
    job.stage = dumo_core::JobStage::Identified;
    job.save(&job_dir)?;
    Ok(failures)
}

/// The job's record once more of its titles are filed: what an earlier filing of the same
/// title recorded, with the new files added.
///
/// A disc can be filed in more than one go — a series' episodes, then its specials, each
/// with its own `identify`. Recording only the latest left the first go's files in
/// `ready/` but out of the manifest, so `migrate` never carried them to the NAS. A record
/// of a different title is not merged: that is a re-identification, which replaces.
/// The merged record claims no more than its weakest part.
fn merged_identification(
    earlier: Option<dumo_core::Identification>,
    mut now: dumo_core::Identification,
) -> dumo_core::Identification {
    let Some(earlier) =
        earlier.filter(|e| e.title == now.title && e.platform_slug == now.platform_slug)
    else {
        return now;
    };
    let mut files: Vec<_> = earlier
        .files
        .into_iter()
        .filter(|f| !now.files.iter().any(|n| n.path == f.path))
        .collect();
    files.append(&mut now.files);
    let mut trimmed: Vec<_> = earlier
        .trimmed
        .into_iter()
        .filter(|t| !now.trimmed.iter().any(|n| n.filed == t.filed))
        .collect();
    trimmed.append(&mut now.trimmed);
    let mut superseded = earlier.superseded;
    for path in std::mem::take(&mut now.superseded) {
        if !superseded.contains(&path) {
            superseded.push(path);
        }
    }
    if earlier.matched_on != now.matched_on {
        now.matched_on = format!("{}; {}", earlier.matched_on, now.matched_on);
    }
    now.confidence = earlier.confidence.min(now.confidence);
    now.files = files;
    now.trimmed = trimmed;
    now.superseded = superseded;
    now
}

fn apply_video_set(
    solution: &dumo_identify::discset::SetSolution,
    series: &str,
    year: &str,
    folder: &str,
    cfg: &Config,
) -> Result<()> {
    let show = format!("{}{}", sanitise(series), year);

    println!();
    println!("Filing {} title(s) as an inferred match.", solution.placements.iter().map(|p| p.matches.len()).sum::<usize>());

    let mut failures = 0usize;
    for p in &solution.placements {
        failures += file_episodes(
            &p.job_id,
            &p.matches,
            &show,
            folder,
            series,
            "inference (runtime + dialogue, joint set solve)",
            solution.confidence,
            &[],
            cfg,
        )?;
    }
    println!();
    if failures > 0 {
        println!("{failures} title(s) were not filed; everything else is in ready/tv.");
    }
    println!("Filed as {}. Run `dump-o-matic migrate` to place them.", solution.confidence);
    println!("The extras and provenance stay in their job directories.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_half_of_a_two_parter_is_named_in_an_assign_code() {
        assert_eq!(split_part("S02E04PT1"), ("S02E04".to_string(), Some(1)));
        assert_eq!(split_part("s02e04-pt2"), ("S02E04".to_string(), Some(2)));
        assert_eq!(split_part("S02E04"), ("S02E04".to_string(), None));
        // A run is not a half, and only two halves exist.
        assert_eq!(split_part("S01E01-E03"), ("S01E01-E03".to_string(), None));
        assert_eq!(split_part("S02E04PT3"), ("S02E04PT3".to_string(), None));
    }

    use super::*;

    /// House of Flying Daggers: Mandarin original, English dub; the setting keeps English.
    #[test]
    fn keep_language_adds_to_the_configured_languages() {
        let eng = Some(vec!["eng".to_string()]);
        assert_eq!(
            with_languages_kept(eng.clone(), &["chi".into()]),
            Some(vec!["eng".to_string(), "chi".to_string()])
        );
        // Already wanted: not listed twice. None configured: everything is kept anyway.
        assert_eq!(with_languages_kept(eng.clone(), &["ENG".into()]), eng);
        assert_eq!(with_languages_kept(None, &["chi".into()]), None);
        assert_eq!(with_languages_kept(eng.clone(), &[]), eng);
    }

    fn placed(season: u32, number: u32, name: &str) -> dumo_identify::matching::TitleMatch {
        dumo_identify::matching::TitleMatch {
            title_name: format!("t{number:02}.mkv"),
            title_mins: 17.0,
            episode: dumo_identify::tmdb::Episode {
                season,
                number,
                name: name.into(),
                runtime_mins: Some(22),
                air_date: None,
                overview: None,
            },
            delta_mins: 5.0,
            through: None,
        }
    }

    /// The Legend of Zelda cartoon, which TMDB lists as every fifth episode of the
    /// Super Mario Bros. Super Show.
    #[test]
    fn episodes_filed_as_a_show_of_their_own_are_numbered_from_one_in_tmdb_order() {
        let listed = [placed(1, 15, "The White Knight"), placed(1, 5, "The Ringer"), placed(1, 10, "Cold Spells")];
        let own = renumbered_as_own_show(&listed).unwrap();
        let names: Vec<_> = own.iter().map(|m| (m.episode.number, m.episode.name.as_str())).collect();
        assert_eq!(names, [(1, "The Ringer"), (2, "Cold Spells"), (3, "The White Knight")]);
        // Each keeps its own title file.
        assert_eq!(own[0].title_name, "t05.mkv");

        assert!(renumbered_as_own_show(&[placed(1, 5, "A"), placed(2, 5, "B")]).is_err());
        assert!(renumbered_as_own_show(&[]).is_err());
        let mut run = placed(1, 5, "A");
        run.through = Some(6);
        assert!(renumbered_as_own_show(&[run]).is_err());
    }

    fn record(
        title: &str,
        files: &[&str],
        confidence: dumo_core::Confidence,
    ) -> dumo_core::Identification {
        dumo_core::Identification {
            title: title.into(),
            platform: "TMDB".into(),
            platform_slug: "tv".into(),
            matched_on: "inference".into(),
            confidence,
            source: "tmdb".into(),
            files: files
                .iter()
                .map(|f| dumo_core::ReadyFile {
                    path: (*f).into(),
                    bytes: 1,
                    sha256: "x".into(),
                    ripped_as: None,
                })
                .collect(),
            superseded: Vec::new(),
            trimmed: files
                .iter()
                .map(|f| dumo_core::Trimmed {
                    original: "raw/a.mkv".into(),
                    filed: (*f).into(),
                })
                .collect(),
            identified_at: 0,
        }
    }

    /// Dr. Horrible's disc: the series' episode, then a special, each an `identify` run.
    #[test]
    fn a_second_filing_of_the_same_title_adds_to_the_first() {
        use dumo_core::Confidence::{Strong, Weak};
        let first = record("Show (2008)", &["ready/tv/Show/Season 01/S01E01-E03.mkv"], Strong);
        let second = record("Show (2008)", &["ready/tv/Show/Season 00/S00E06.mkv"], Weak);
        let merged = merged_identification(Some(first), second);
        let paths: Vec<_> = merged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["ready/tv/Show/Season 01/S01E01-E03.mkv", "ready/tv/Show/Season 00/S00E06.mkv"]
        );
        assert_eq!(merged.trimmed.len(), 2);
        // No more sure than its weakest part, whichever came first.
        assert_eq!(merged.confidence, Weak);
        let first = record("Show (2008)", &["a"], Weak);
        let second = record("Show (2008)", &["b"], Strong);
        assert_eq!(merged_identification(Some(first), second).confidence, Weak);
    }

    #[test]
    fn a_file_filed_again_is_recorded_once_and_another_title_replaces() {
        use dumo_core::Confidence::Strong;
        let first = record("Show (2008)", &["a", "b"], Strong);
        let again = record("Show (2008)", &["b", "c"], Strong);
        let merged = merged_identification(Some(first), again);
        let paths: Vec<_> = merged.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a", "b", "c"]);
        assert_eq!(merged.trimmed.len(), 3);

        // A different title is a re-identification: nothing of the old record is kept.
        let first = record("Other (1999)", &["old"], Strong);
        let merged = merged_identification(Some(first), record("Show (2008)", &["new"], Strong));
        assert_eq!(merged.files.len(), 1);
        assert_eq!(merged.files[0].path, "new");
        assert!(merged_identification(None, record("Show (2008)", &["new"], Strong)).files.len() == 1);
    }

    #[test]
    fn episodes_already_on_the_shelf_are_found_by_their_names() {
        let root = std::env::temp_dir().join(format!("dumo-shelf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("Show (2013)/Season 03");
        std::fs::create_dir_all(&dir).unwrap();
        for n in [
            "Show (2013) S03E01 - A.mkv",
            "Show (2013) S03E02 - B.mkv",
            ".Show (2013) S03E03 - C.mkv.dumo-partial",
            "notes.txt",
        ] {
            std::fs::write(dir.join(n), b"").unwrap();
        }
        let cfg: Config = toml::from_str(&format!(
            "[staging]\nroot = \"/tmp/x\"\n\n[[destination]]\nname = \"nas\"\nroot = {:?}\nmedia = [\"tv\"]\n\n\
             [[destination]]\nname = \"games\"\nroot = \"/nonexistent\"\nmedia = [\"games\"]\n",
            root.display().to_string()
        ))
        .unwrap();
        let got: Vec<u32> = filed_episodes(&cfg, "Show (2013)", 3).into_iter().collect();
        assert_eq!(got, vec![1, 2]);
        assert!(filed_episodes(&cfg, "Show (2013)", 2).is_empty());
        assert!(filed_episodes(&cfg, "Other (2020)", 3).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn disc(names: &[&str]) -> dumo_identify::DiscAnalysis {
        use dumo_identify::video::{AnalysedTitle, DiscShape, TitleRole};
        dumo_identify::DiscAnalysis {
            shape: DiscShape::ExtrasOnly,
            category: None,
            confidence: Confidence::Weak,
            titles: names
                .iter()
                .map(|n| AnalysedTitle {
                    name: format!("raw/{n}"),
                    duration_secs: 600.0,
                    chapters: 1,
                    role: TitleRole::Extra,
                    why: String::new(),
                })
                .collect(),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn extras_are_read_against_the_titles_the_disc_holds() {
        let d = disc(&["t00.mkv", "t01.mkv", "t02.mkv"]);
        let ok = read_extras(
            &d,
            &["t01.mkv=Featurettes/Making Of".into(), "t02.mkv=trailer/Teaser".into()],
            Some("t00.mkv"),
        )
        .unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[1].category, dumo_identify::extras::Category::Trailers);

        let err = |specs: &[&str]| {
            let specs: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
            read_extras(&d, &specs, Some("t00.mkv")).unwrap_err().to_string()
        };
        assert!(err(&["t09.mkv=Featurettes/X"]).contains("no title named"));
        assert!(err(&["t00.mkv=Featurettes/X"]).contains("the film itself"));
        assert!(err(&["t01.mkv=Featurettes/X", "t01.mkv=Shorts/Y"]).contains("clashes"));
        assert!(err(&["t01.mkv=Featurettes/X", "t02.mkv=featurette/x"]).contains("clashes"));
    }
}
