//! `dump-o-matic` command-line interface.
//!
//! The four pipeline stages, plus the tools to inspect them: probe a disc (1), rip it
//! into staging (2), identify and package what came off it (3), and migrate it to
//! permanent storage (4).
//!
//! Help text is part of the safety story here, not decoration. Several commands write,
//! and `migrate` can remove files — so each command's help says plainly what it can
//! destroy, and the ones that cannot say that too. Keep those statements true when
//! changing behaviour.

mod adopt;
mod clean;
mod devices;
mod identify;
mod import;
mod languages;
mod migrate;
mod music;
mod refsubs;
mod repack;
mod rescue;
mod rip;
mod run;
mod split;
mod tag;
mod verify;
mod watch;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dumo_core::config::{self, CheckLevel};
use dumo_core::{Config, DiscProbe, MediaKind};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "dump-o-matic",
    version,
    about = "Staged media ripping pipeline: probe, rip, identify, migrate",
    long_about = "\
Staged media ripping pipeline for discs: probe (1), rip to staging (2), identify and
package (3), migrate to permanent storage (4).

Most commands only read. Those that write say so in their own help. Only `migrate` ever
removes anything, and only after the replacement copy has been written to its destination
and verified by reading it back.

Content is never deleted to make room, and an existing file is never overwritten."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List optical drives and their current state.
    Drives {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Probe the disc in a drive and report what it appears to be.
    ///
    /// Fast and strictly read-only: reads a handful of sectors, never the whole disc.
    Probe {
        /// Device to probe. Defaults to the first drive found.
        device: Option<String>,
        /// Emit JSON instead of a report.
        #[arg(long)]
        json: bool,
    },
    /// List attached storage devices that may hold console content.
    ///
    /// The counterpart of `drives` for media that is a filesystem rather than a disc: USB
    /// drives and memory cards a console has written to. Read-only; devices are opened
    /// read-only and never mounted.
    Devices {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// List the content on a storage device.
    ///
    /// The counterpart of `probe`: says what a device holds and what of it can be pulled
    /// off. Strictly read-only — it reads package headers and directory tables, never the
    /// whole of anything.
    Catalog {
        /// Device node (e.g. /dev/sdd) or a directory holding an already-mounted device.
        /// Omit to use whichever attached device holds recognisable content.
        device: Option<String>,
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Pull content off a storage device into staging (stage 2).
    ///
    /// The counterpart of `rip`, producing an ordinary job that `identify`, `migrate` and
    /// `verify` then handle unchanged. Writes only inside the staging root and never
    /// modifies the device.
    ///
    /// Every block read is checked against the hash tree the console recorded in the
    /// package, and the written image is read back and re-hashed before the job is
    /// recorded. What this cannot do is match a dump against Redump: a package holds only
    /// the game partition, so its content is identified from the package's own metadata and
    /// filed as inference, never as a verified dump.
    Pull {
        /// Device node (e.g. /dev/sdd) or a directory holding an already-mounted device.
        /// Omit to use whichever attached device holds recognisable content.
        device: Option<String>,
        /// Title ID, or a unique fragment of a title's name. Omit when the device holds
        /// exactly one game.
        #[arg(long)]
        title: Option<String>,
        /// What to write: a converted single-file image, the package exactly as the console
        /// wrote it, or both.
        ///
        /// The `.iso` is what ordinary tools and emulators read. The package is the
        /// faithful archival form: its hash tree travels with it, so it stays verifiable
        /// long after extraction, which a converted image does not.
        #[arg(long, value_enum, default_value_t = devices::PullFormat::Iso)]
        format: devices::PullFormat,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Rip a disc into the staging area (stage 2).
    ///
    /// Writes only inside the configured staging root, never modifies the disc, and
    /// never deletes anything.
    Rip {
        /// Device to rip. Defaults to the first drive found.
        device: Option<String>,
        /// Rip a disc image instead of a drive, a DVD or Blu-ray video one.
        ///
        /// For a disc whose damage stops MakeMKV partway: `ddrescue` copies it to an
        /// image, retrying the bad patches and reading on past what it cannot get, and
        /// MakeMKV rips the image. What could not be read is blank in the image, so the
        /// title it falls in has a glitch there rather than failing outright. A rip does
        /// this by itself when the drive fails (see --no-rescue); this is for an image
        /// made by hand. A DVD image whose navigation would stop MakeMKV is corrected on
        /// a copy in the job, and the image itself is left as it is.
        #[arg(long, conflicts_with = "device", value_name = "FILE")]
        image: Option<PathBuf>,
        /// Rip only this title index. Default: every title long enough to qualify.
        #[arg(long)]
        title: Option<u32>,
        /// Ignore titles shorter than this many seconds.
        #[arg(long, default_value_t = 300)]
        min_length: u32,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Rip a "play all" title too, instead of skipping it as redundant.
        ///
        /// TV discs often offer one title that plays the episodes back to back. It holds
        /// no unique content but costs as much disk as the rest of the disc, so it is
        /// skipped by default when detected.
        #[arg(long)]
        keep_play_all: bool,
        /// Leave the disc in the drive when the rip is done.
        ///
        /// By default the tray opens after a clean rip, so the next disc can go in. A rip
        /// that failed always leaves the disc where it is.
        #[arg(long)]
        no_eject: bool,
        /// Stop when MakeMKV cannot rip a title from the drive, instead of imaging it.
        ///
        /// By default a DVD or Blu-ray that MakeMKV fails partway is imaged with
        /// ddrescue, which reads on past damage and retries it, and the titles not yet
        /// ripped are ripped from the image. On a DVD whose navigation stops MakeMKV (a
        /// cell restarting its clock without the flag that says so), the flag is set on a
        /// copy of the image first. The image is kept in the job until `clean
        /// --discard-unfiled`.
        #[arg(long)]
        no_rescue: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Rip the disc in a drive and take it as far through the pipeline as it can go.
    ///
    /// Runs rip, identify, repack and migrate in sequence, stopping at the first stage
    /// that cannot proceed without you and saying why. Exact hash matches go all the way
    /// to permanent storage unattended; anything identified by inference — every video
    /// disc, for now — stops after ripping for you to confirm.
    ///
    /// Stopping early is a normal outcome, not a failure, and does not exit non-zero.
    Run {
        /// Device to rip. Defaults to the first drive found.
        device: Option<String>,
        /// Ignore titles shorter than this many seconds.
        #[arg(long, default_value_t = 300)]
        min_length: u32,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Rip a "play all" title too, instead of skipping it as redundant.
        ///
        /// TV discs often offer one title that plays the episodes back to back. It holds
        /// no unique content but costs as much disk as the rest of the disc, so it is
        /// skipped by default when detected.
        #[arg(long)]
        keep_play_all: bool,
        /// Leave the disc in the drive when the rip is done.
        ///
        /// By default the tray opens after a clean rip, so the next disc can go in. A rip
        /// that failed always leaves the disc where it is.
        #[arg(long)]
        no_eject: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Tag the shows and films already in the library with their TMDB IDs, as Plex asks:
    /// `Bones` becomes `Bones (2005) {tmdb-1911}`.
    ///
    /// `identify` files everything with the tag, and `migrate` holds back a show filed
    /// with it while the library has the same show without; this brings the library
    /// level. A name is tagged only where TMDB leaves no doubt: one entry of that title
    /// (and year, where the name has one), or for a film without a year, one whose
    /// runtime fits the file. The rest are listed with their candidates, to be settled
    /// with --id. Only names change; job manifests follow them. Reports and stops unless
    /// --apply is given.
    TagLibrary {
        /// Rename the names that can be tagged.
        #[arg(long)]
        apply: bool,
        /// Only the shows.
        #[arg(long, conflicts_with = "movies")]
        shows: bool,
        /// Only the films.
        #[arg(long)]
        movies: bool,
        /// The TMDB entry a name is, for one the lookup could not settle:
        /// `--id "Bones=1911"`, the name exactly as it is in the library. Repeatable.
        #[arg(long = "id", value_name = "NAME=ID")]
        ids: Vec<String>,
        /// Only this name, exactly as it is in the library. Repeatable.
        #[arg(long, value_name = "NAME")]
        only: Vec<String>,
        /// Only the first this many names that can be tagged, to check a batch at a time.
        #[arg(long, value_name = "N")]
        batch: Option<usize>,
        /// Without --apply, write the renames listed to this file; with it, make the
        /// renames in the file as written there, without looking anything up again.
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Rip every disc put into a drive, one after another, until stopped.
    ///
    /// Waits for a disc, rips it as `rip --yes` would, opens the tray, and waits for
    /// the next. It only rips: identify and file the rips as usual. A disc whose rip
    /// failed is left in the drive and not tried again until it is taken out and put
    /// back. A disc already in the drive when the watch starts is ripped. Ctrl-C stops.
    Watch {
        /// Device to watch. Defaults to the first drive found.
        device: Option<String>,
        /// Ignore titles shorter than this many seconds.
        #[arg(long, default_value_t = 300)]
        min_length: u32,
        /// Rip a "play all" title too, instead of skipping it as redundant.
        #[arg(long)]
        keep_play_all: bool,
        /// Stop when MakeMKV cannot rip a title from the drive, instead of imaging it.
        ///
        /// By default a DVD or Blu-ray that MakeMKV fails partway is imaged with
        /// ddrescue, which reads on past damage and retries it, and the titles not yet
        /// ripped are ripped from the image. On a DVD whose navigation stops MakeMKV (a
        /// cell restarting its clock without the flag that says so), the flag is set on a
        /// copy of the image first. The image is kept in the job until `clean
        /// --discard-unfiled`.
        #[arg(long)]
        no_rescue: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Inspect and validate configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Identify staged content against datfiles (stage 3).
    ///
    /// Reports what it found and stops, unless --apply is given. Nothing is ever
    /// deleted, and an existing file at a destination name is refused rather than
    /// overwritten.
    Identify {
        /// Job id or a fragment of one. Omit to identify every job.
        job: Option<String>,
        /// Move exactly-matched files into ready/ under their canonical names.
        ///
        /// Only exact hash matches are moved, and only when every file of a multi-file
        /// set has been verified. Where the platform's container policy calls for it
        /// (games.chd_platforms) the set is packed into a CHD, which is unpacked again
        /// and checked against the datfile before it is accepted.
        #[arg(long)]
        apply: bool,
        /// Search term for a video disc, overriding the guess from the volume label.
        #[arg(long)]
        show: Option<String>,
        /// Solve all matching video discs together as one box set.
        #[arg(long)]
        set: bool,
        /// Also file video identifications, which are always inference.
        ///
        /// Requires --apply. Video has no hash to check against, so a match is a
        /// judgement about runtimes and dialogue rather than proof. This flag is how you
        /// say you have reviewed the proposal and accept it; nothing else in the tool
        /// will file an inferred match, and `run` never passes it.
        #[arg(long, requires = "apply")]
        accept_inferred: bool,
        /// For an audio CD whose disc ID several MusicBrainz releases share, the
        /// release to file it as (its MusicBrainz ID, as listed by identify).
        ///
        /// Also for a disc whose own ID MusicBrainz does not hold: name a release that
        /// does exist, and its medium is picked by the track count and lengths. That is
        /// a judgement, not a match, so filing it needs --apply --accept-inferred.
        #[arg(long)]
        release: Option<String>,
        /// Read an audio CD's track from another rip of the same disc: `3=20261219-232535`
        /// takes track 3 from the job whose id contains that fragment.
        ///
        /// For a disc that misreads in different places on different reads: where one rip
        /// matched AccurateRip on a track the other did not, that rip supplies it. The
        /// other rip must have the same table of contents. Repeatable.
        #[arg(long = "take-track", value_name = "TRACK=JOB")]
        take_track: Vec<String>,
        /// File an audio CD though some of its tracks match no AccurateRip pressing.
        ///
        /// For a damaged disc that no read gets right: each track that did not match is
        /// filed as read and tagged ACCURATERIP = "unverified: ...", so it can be found
        /// and replaced if a better copy turns up. `run` never passes it.
        #[arg(long)]
        accept_inaccurate: bool,
        /// File a title as a given episode: `B3_t01.mkv=S02E04`, or on a bonus disc a
        /// special, `B3_t01.mkv=S00E14`; or `B3_t07.mkv=extra` to leave out a title that
        /// is not an episode at all. A title that holds several episodes in a row takes
        /// the run, `D1_t00.mkv=S01E01-E03`, and is filed as one file named for them.
        ///
        /// For a pairing confirmed by hand — by watching it, or reading its captions —
        /// that the match could not settle on its own. Repeatable. Still needs
        /// --apply --accept-inferred to file, and is recorded as assigned by hand.
        #[arg(long, value_name = "TITLE=SxxEyy")]
        assign: Vec<String>,
        /// File the episodes as a show of their own, `"Title (Year)"`, numbered from 1 in
        /// the order TMDB lists them.
        ///
        /// For a series TMDB knows only as episodes of another: the Legend of Zelda
        /// cartoon is every fifth episode of The Super Mario Bros. Super Show!. Place the
        /// titles with --assign as TMDB numbers them; the reference check reads them that
        /// way, and only the names and numbers filed change.
        #[arg(long, value_name = "NAME")]
        as_show: Option<String>,
        /// Keep audio and subtitles in this language as well as the configured ones
        /// (ISO 639-2, e.g. `chi`, `jpn`), for this disc only.
        ///
        /// For a film or series whose original language is not among the configured
        /// ones: with `languages = ["eng"]`, a Mandarin film or a Japanese anime would be
        /// filed with only its English dub. Repeatable. A film or a single disc; not
        /// with --set or --by-reference.
        #[arg(long = "keep-language", value_name = "LANG")]
        keep_languages: Vec<String>,
        /// Match every title against the series' specials (season 0), as on a bonus
        /// disc, whatever the volume label says.
        ///
        /// For extras that are listed specials: the pieces `split` cuts from a
        /// compilation of shorts, say. Filing still needs --apply --accept-inferred.
        #[arg(long)]
        specials: bool,
        /// File a film in its own folder, `movies/Title (Year)/Title (Year).mkv`, the
        /// layout Plex needs to find the film's extras. Implied by --extra.
        #[arg(long)]
        folder: bool,
        /// This disc holds the extras of the film named by --show ("Title (Year)"),
        /// not the film itself, or with --series of the series. Its titles are listed
        /// and filed with --extra.
        #[arg(long)]
        extras_disc: bool,
        /// With --extras-disc: the extras are of the series named by --show ("Name" or
        /// "Name (Year)"), and go in the show's folder beside its seasons.
        ///
        /// Also for a series disc whose episodes are already filed: run identify on the
        /// same job again with --extras-disc --series to file the extras left in it.
        #[arg(long, requires = "extras_disc")]
        series: bool,
        /// File a title as an extra of the film or series, in the Plex folder for its
        /// kind: `title_t03.mkv=Featurettes/The Making of Beavers`. The kinds are Behind
        /// The Scenes, Deleted Scenes, Featurettes, Interviews, Scenes, Shorts, Trailers
        /// and Other. Repeatable. Names are given by hand, so filing needs
        /// --apply --accept-inferred.
        #[arg(long = "extra", value_name = "TITLE=Category/Name")]
        extras: Vec<String>,
        /// Leave an audio or subtitle track out of a film as it is filed:
        /// `N1_t00.mkv=2`, by mkvmerge's track number (`mkvmerge -J` lists them), or
        /// `N1_t00.mkv=2,4` for several. For a commentary, which nothing in the file
        /// marks as one. Repeatable. The rip keeps every track until `clean`.
        #[arg(long = "drop-track", value_name = "TITLE=TRACK")]
        drop_tracks: Vec<String>,
        /// Place each title by reference subtitles alone, choosing freely among the
        /// season's episodes (the season comes from the label).
        ///
        /// For a disc the episode matcher cannot follow: more titles than episodes,
        /// copies of episodes, no usable order. Needs OpenSubtitles credentials. A title
        /// is placed only where its dialogue clearly belongs to one episode. Of several
        /// titles at one episode, the sharpest with the fewest audio tracks is kept; two
        /// that each hold one half of the episode's dialogue are filed as `- pt1`/`- pt2`.
        #[arg(long)]
        by_reference: bool,
        /// File episodes placed by hand although the reference subtitles contradict them.
        ///
        /// For a disc whose every title you have named with --assign, from its title
        /// cards or by watching it, where the subtitle site numbers or orders the season
        /// differently from TMDB, so its references disagree with names that are right.
        /// Refused unless every title has an --assign. The job records that the check was
        /// overridden.
        #[arg(long)]
        skip_reference_check: bool,
        /// Count titles this many seconds or longer as episodes or films, not extras.
        /// Default: 900 (15 minutes).
        ///
        /// For a series whose episodes are shorter than that: Robot Chicken's run 11
        /// minutes, and at the default every one is set aside as an extra, unchecked.
        /// `--min-length 600` brings them into the matching and the reference check.
        #[arg(long, value_name = "SECONDS")]
        min_length: Option<u32>,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Adopt existing library files that this tool did not rip (stage 0).
    ///
    /// Hashes loose disc images against the datfiles and, on an exact match, creates a
    /// job describing what each one is and where it already lives — after which the
    /// ordinary commands work on them.
    ///
    /// Nothing is moved, renamed or deleted: adopting only records what a file is. Files
    /// with no exact match are reported and left alone, since a guess here would turn
    /// into a wrong rename later. Adopted jobs are marked as such, because a matching
    /// hash is not the same evidence as a verified dump.
    Adopt {
        /// Directory to scan. Defaults to every configured destination root.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Re-package identified content into the configured container (stage 3b).
    ///
    /// For content filed before a container policy changed — an `.iso` that should now
    /// be a `.chd`. Only ever adds: the replacement is written to staging and the old
    /// path recorded, and `migrate` retires it once the new file verifies at the
    /// destination.
    Repack {
        /// Job id or a fragment of one. Omit to consider every eligible job.
        job: Option<String>,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Migrate identified content to permanent storage (stage 4).
    ///
    /// Copies each file to its destination and verifies it by reading the destination
    /// back and comparing hashes. An existing file at the destination is never
    /// overwritten.
    ///
    /// This is the only command that removes anything, and it does so only after the new
    /// copy is verified in place. It retires files that a `repack` replaced, from both
    /// the destination and staging, and it removes staging copies when
    /// staging.reclaim_after_migrate is set.
    ///
    /// Use --dry-run first to see exactly what would be written and removed.
    Migrate {
        /// Job id or a fragment of one. Omit to migrate every eligible job.
        job: Option<String>,
        /// Destination name, when more than one is configured.
        #[arg(long)]
        destination: Option<String>,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Rename rips already in permanent storage instead of copying: each file to be
        /// migrated is looked for under this directory by the name of the rip it came
        /// from, re-read and hashed there, and renamed into place only if the hash
        /// matches. For a library ripped before, then imported with `import-rips`.
        /// On a share that ignores case, a file already at its name in other case is
        /// renamed to the exact case the same way.
        #[arg(long, value_name = "DIR")]
        rename_from: Option<PathBuf>,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Cut one title of a job at its chapter marks, into a new job.
    ///
    /// For a compilation of things filed separately, such as a run of shorts that are
    /// each a special. The pieces are cut without re-encoding and hashed into a new job
    /// that carries the source disc's probe; the source job and its title are not
    /// changed, and nothing is deleted. Follow with `identify <new job> --specials`.
    ///
    /// With `--at`, the title is cut only where the given chapters begin, for a disc that
    /// holds a run of episodes as one title of several chapters each.
    Split {
        /// Job id or a fragment of one.
        job: String,
        /// The title to cut, by file name, e.g. `FRIEREN S1P2 D1_t07.mkv`.
        title: String,
        /// Cut only where these chapters begin (numbered from 1), e.g. `--at 6,11,16`,
        /// instead of at every chapter.
        #[arg(long, value_delimiter = ',')]
        at: Vec<usize>,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Make jobs of video rips made outside this tool, one per disc.
    ///
    /// For a library ripped with MakeMKV before: files named after their disc,
    /// `Friends Season 6 Disc 1_t04.mkv`, are grouped by that name, and each disc
    /// becomes a job that `identify` can work on. The files are hard-linked into the
    /// job and hashed; the originals are not moved or changed, and no space is used.
    /// They must be on the staging filesystem. Discs already imported are skipped.
    ImportRips {
        /// Directory of rips, searched to any depth.
        path: PathBuf,
        /// Show what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Reclaim staging space for content that has reached permanent storage.
    ///
    /// Removes staged copies only after re-hashing the destination copy and confirming
    /// it matches. A destination file that is missing or altered means the staged copy is
    /// the last good one, and it is kept.
    ///
    /// Dump provenance — sector state, logs, subchannel data — is never removed: it
    /// exists nowhere else and cannot be regenerated from the destination copy.
    Clean {
        /// Job id or a fragment of one. Omit to consider every migrated job.
        job: Option<String>,
        /// Also drop the raw stream, sector state and subchannel data.
        ///
        /// These are irreplaceable — nothing can regenerate them, least of all the packed
        /// image, which discards exactly this information. Off by default.
        #[arg(long)]
        provenance: bool,
        /// Also discard unfiled content — disc extras that were never identified.
        ///
        /// Nothing filed these, so no destination copy exists to verify them against and
        /// nothing can bring them back. This is a decision about not wanting the content,
        /// not a reclamation of something already backed up. Off by default.
        ///
        /// Given one job that was ripped but never identified, it discards every title
        /// in it: a disc kept another way, such as one whose play-all was split into a
        /// job of its own and filed from there.
        #[arg(long)]
        discard_unfiled: bool,
        /// Show what would happen without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Do not prompt for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Re-verify staged artifacts against their manifest hashes.
    ///
    /// Re-hashes every artifact a job recorded, re-runs the rip-time integrity checks,
    /// and re-hashes whatever was filed into ready/. Read-only unless --update is given.
    Verify {
        /// Job id or a fragment of one. Omit to verify every job.
        job: Option<String>,
        /// Update the recorded stage if the verdict changed.
        ///
        /// A job that fails verification is marked failed. A failed job that now passes
        /// every check is promoted back to ripped — which is how a job rejected by a
        /// since-corrected integrity check recovers without being re-dumped. No file is
        /// touched either way.
        #[arg(long)]
        update: bool,
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// List jobs in the staging area and the stage each has reached.
    Jobs {
        /// Config file to use instead of the search path.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Validate the configuration against the filesystem.
    Check {
        /// Config file to use instead of the search path.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Print the effective configuration, with secrets redacted.
    Show {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Print a commented starter config to stdout.
    Example,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Drives { json } => cmd_drives(json),
        Command::Probe { device, json } => cmd_probe(device, json),
        Command::Devices { json } => devices::list(json),
        Command::Catalog { device, json } => devices::catalog(devices::CatalogArgs { device, json }),
        Command::Pull {
            device,
            title,
            format,
            dry_run,
            yes,
            config,
        } => devices::pull(devices::PullArgs {
            device,
            title,
            format,
            dry_run,
            assume_yes: yes,
            config_file: config,
        })
        .map(|_| ()),
        Command::Config { action } => cmd_config(action),
        Command::Run { device, min_length, dry_run, yes, keep_play_all, no_eject, config } => {
            run::run(run::RunArgs {
                device,
                min_length,
                dry_run,
                assume_yes: yes,
                keep_play_all,
                eject: !no_eject,
                config_file: config,
            })
        }
        Command::TagLibrary { apply, shows, movies, ids, only, batch, plan, config } => {
            tag::run(tag::TagArgs { apply, shows, movies, ids, only, batch, plan, config_file: config })
        }
        Command::Watch { device, min_length, keep_play_all, no_rescue, config } => watch::run(watch::WatchArgs {
            device,
            min_length,
            keep_play_all,
            rescue: !no_rescue,
            config_file: config,
        }),
        Command::Rip {
            device,
            image,
            title,
            min_length,
            dry_run,
            yes,
            keep_play_all,
            no_eject,
            no_rescue,
            config,
        } => rip::run(rip::RipArgs {
            device,
            image,
            title,
            min_length,
            dry_run,
            assume_yes: yes,
            keep_play_all,
            eject: !no_eject,
            rescue: !no_rescue,
            config_file: config,
        })
        .map(|_| ()),
        Command::Identify {
            job,
            apply,
            show,
            set,
            accept_inferred,
            release,
            take_track,
            accept_inaccurate,
            assign,
            as_show,
            keep_languages,
            specials,
            folder,
            extras_disc,
            series,
            extras,
            drop_tracks,
            by_reference,
            skip_reference_check,
            min_length,
            config,
        } => {
            identify::run(identify::IdentifyArgs {
                job,
                config_file: config,
                apply,
                show,
                set,
                accept_inferred,
                release,
                take_tracks: take_track,
                accept_inaccurate,
                assign,
                as_show,
                keep_languages,
                specials,
                folder,
                extras_disc,
            series,
                extras,
                drop_tracks,
                by_reference,
                skip_reference_check,
                min_length,
            })
        }
        Command::Adopt { path, dry_run, yes, config } => {
            adopt::run(adopt::AdoptArgs {
                path,
                dry_run,
                assume_yes: yes,
                config_file: config,
            })
        }
        Command::Repack { job, dry_run, yes, config } => {
            repack::run(repack::RepackArgs {
                job,
                dry_run,
                assume_yes: yes,
                config_file: config,
            })
        }
        Command::Migrate { job, destination, dry_run, yes, rename_from, config } => {
            migrate::run(migrate::MigrateArgs {
                job,
                destination,
                rename_from,
                dry_run,
                assume_yes: yes,
                config_file: config,
            })
        }
        Command::Split { job, title, at, dry_run, config } => split::run(split::SplitArgs {
            job,
            title,
            at,
            dry_run,
            config_file: config,
        }),
        Command::ImportRips { path, dry_run, config } => import::run(import::ImportArgs {
            path,
            dry_run,
            config_file: config,
        }),
        Command::Clean { job, provenance, discard_unfiled, dry_run, yes, config } => {
            clean::run(clean::CleanArgs {
                job,
                provenance,
                discard_unfiled,
                dry_run,
                assume_yes: yes,
                config_file: config,
            })
        }
        Command::Verify { job, update, config } => verify::run(verify::VerifyArgs {
            job,
            config_file: config,
            update,
        }),
        Command::Jobs { config, json } => cmd_jobs(config, json),
    }
}

fn cmd_jobs(config_file: Option<PathBuf>, json: bool) -> Result<()> {
    let cfg = Config::load(config_file.as_deref())?;
    let jobs_dir = cfg.staging.jobs_dir();

    let mut jobs = Vec::new();
    if jobs_dir.is_dir() {
        let mut dirs: Vec<_> = std::fs::read_dir(&jobs_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for d in dirs {
            match dumo_core::Job::load(&d) {
                Ok(j) => jobs.push(j),
                Err(e) => eprintln!("warning: skipping {}: {e}", d.display()),
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&jobs)?);
        return Ok(());
    }

    if jobs.is_empty() {
        println!("No jobs in {}", jobs_dir.display());
        return Ok(());
    }

    for j in &jobs {
        println!(
            "{:<40} {:<10} {:>3} file(s)  {}",
            j.id,
            j.stage.to_string(),
            j.artifacts.len(),
            rip::human_size(j.total_artifact_bytes())
        );
        if let Some(e) = &j.error {
            println!("    error: {e}");
        }
    }
    Ok(())
}

const EXAMPLE_CONFIG: &str = include_str!("../../../docs/config.example.toml");

fn cmd_config(action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Example => {
            print!("{EXAMPLE_CONFIG}");
            Ok(())
        }
        ConfigAction::Show { file } => {
            let cfg = Config::load(file.as_deref())?;
            if let Some(p) = &cfg.source_path {
                println!("# loaded from {}", p.display());
            }
            // Always print the redacted form; secrets must never reach stdout or a log.
            println!("{}", toml::to_string_pretty(&cfg.redacted())?);
            Ok(())
        }
        ConfigAction::Check { file } => {
            let cfg = Config::load(file.as_deref())?;
            if let Some(p) = &cfg.source_path {
                println!("Config: {}", p.display());
                println!();
            }

            let results = config::check(&cfg);
            let mut errors = 0;
            let mut warnings = 0;
            for r in &results {
                let tag = match r.level {
                    CheckLevel::Ok => "ok   ",
                    CheckLevel::Warning => {
                        warnings += 1;
                        "warn "
                    }
                    CheckLevel::Error => {
                        errors += 1;
                        "ERROR"
                    }
                };
                println!("[{tag}] {:<24} {}", r.subject, r.detail);
            }

            println!();
            if errors > 0 {
                println!("{errors} error(s), {warnings} warning(s) — not ready to run.");
                std::process::exit(1);
            }
            println!("No errors, {warnings} warning(s).");
            Ok(())
        }
    }
}

fn cmd_drives(json: bool) -> Result<()> {
    let drives = dumo_drives::enumerate_drives().context("enumerating optical drives")?;

    if drives.is_empty() {
        if json {
            println!("[]");
        } else {
            eprintln!("No optical drives found.");
            eprintln!("If running in a container, pass the device through: --device /dev/sr0");
        }
        return Ok(());
    }

    let mut rows = Vec::new();
    for d in &drives {
        let tray = dumo_drives::open_drive_status(d)
            .map(|s| s.tray.to_string())
            .unwrap_or_else(|e| format!("error: {e}"));
        rows.push((d.clone(), tray));
    }

    if json {
        let out: Vec<_> = rows
            .iter()
            .map(|(d, tray)| {
                serde_json::json!({
                    "path": d.path,
                    "name": d.name,
                    "description": d.description(),
                    "revision": d.revision,
                    "capabilities": d.capabilities,
                    "tray": tray,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    for (d, tray) in &rows {
        let c = &d.capabilities;
        let mut reads = Vec::new();
        if c.reads_cd {
            reads.push("CD");
        }
        if c.reads_dvd {
            reads.push("DVD");
        }
        if c.reads_bluray {
            reads.push("BD");
        }
        println!("{}  {}", d.path, d.description());
        println!("    state:  {tray}");
        println!("    reads:  {}", reads.join(", "));
        if let Some(rev) = &d.revision {
            println!("    firmware: {rev}");
        }
    }
    Ok(())
}

fn cmd_probe(device: Option<String>, json: bool) -> Result<()> {
    let device = match device {
        Some(d) => d,
        None => {
            let drives = dumo_drives::enumerate_drives().context("enumerating optical drives")?;
            drives
                .first()
                .map(|d| d.path.clone())
                .context("no optical drives found; pass a device path explicitly")?
        }
    };

    let probe = dumo_drives::probe_disc(&device).with_context(|| format!("probing {device}"))?;

    if json {
        println!("{}", serde_json::to_string_pretty(&probe)?);
    } else {
        print_probe(&probe);
    }
    Ok(())
}

fn human_size(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.1} MB", b / MB)
    }
}

fn fmt_duration(secs: f64) -> String {
    let total = secs.round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn print_probe(p: &DiscProbe) {
    println!("Device:     {}", p.device);
    if let Some(profile) = p.profile {
        println!("Medium:     {} ({})", profile, profile.family());
    }
    if let Some(cap) = p.capacity_bytes {
        println!("Capacity:   {}", human_size(cap));
    }

    println!();
    println!("Detected:   {}", p.content.kind);
    if let Some(t) = &p.content.title_guess {
        println!("Title guess: {t}");
    }
    println!(
        "Confidence: {}{}",
        p.content.confidence,
        if p.content.confidence.is_auto_acceptable() {
            ""
        } else {
            "  (needs confirmation)"
        }
    );
    if !p.content.evidence.is_empty() {
        println!("Evidence:");
        for e in &p.content.evidence {
            println!("  - {e}");
        }
    }

    if let Some(v) = &p.volume {
        println!();
        println!("Volume:");
        if let Some(x) = &v.volume_id {
            println!("  label:       {x}");
        }
        if let Some(x) = &v.publisher_id {
            println!("  publisher:   {x}");
        }
        if let Some(x) = &v.application_id {
            println!("  application: {x}");
        }
        if let Some(x) = &v.created {
            println!("  created:     {x}");
        }
        if let (Some(size), Some(bs)) = (v.volume_space_size, v.logical_block_size) {
            println!(
                "  size:        {} sectors x {} bytes = {}",
                size,
                bs,
                human_size(u64::from(size) * u64::from(bs))
            );
        }
    }

    if let Some(g) = &p.game_serial {
        println!();
        println!("Game serial: {}  (platform: {})", g.serial, g.platform);
        println!("  evidence:  {}", g.evidence);
    }

    if let Some(t) = &p.toc {
        println!();
        println!(
            "Table of contents: tracks {}-{}, total {}",
            t.first_track,
            t.last_track,
            fmt_duration(t.total_duration_secs())
        );
        for tr in &t.tracks {
            let dur = tr
                .duration_secs()
                .map(fmt_duration)
                .unwrap_or_else(|| "?".into());
            println!(
                "  {:>2}. {:>8}  {}",
                tr.number,
                dur,
                if tr.is_data { "data" } else { "audio" }
            );
        }
        if let Some(id) = &t.musicbrainz_discid {
            println!("  MusicBrainz disc ID: {id}");
        }
        if let Some(id) = &t.freedb_discid {
            println!("  FreeDB disc ID:      {id}");
        }
    }

    if !p.root_entries.is_empty() {
        println!();
        println!("Root directory ({} entries):", p.root_entries.len());
        for e in p.root_entries.iter().take(24) {
            println!("  {e}");
        }
        if p.root_entries.len() > 24 {
            println!("  ... {} more", p.root_entries.len() - 24);
        }
    }

    if p.content.kind == MediaKind::Unknown {
        println!();
        println!("Nothing recognised. The disc may be blank, damaged, or use a filesystem");
        println!("this probe does not read yet.");
    }

    println!();
    println!("Probed in {} ms", p.probe_millis);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// clap's own consistency check: duplicate flags, bad defaults, malformed argument
    /// definitions. These are only caught at runtime otherwise, and only on the code path
    /// that happens to use the broken argument.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// The top-level help is the one thing every user reads, and it is a safety
    /// statement: it is where someone learns that this tool can delete files. It said
    /// "read-only commands implemented so far" long after rip, migrate and repack landed.
    #[test]
    fn top_level_help_does_not_claim_to_be_read_only() {
        let about = Cli::command()
            .get_long_about()
            .map(|s| s.to_string())
            .expect("a long_about");
        assert!(
            !about.to_lowercase().contains("read-only"),
            "the tool writes and deletes; the summary must not say otherwise"
        );
        assert!(
            about.contains("verified"),
            "the summary should say removals happen only after verification"
        );
    }

    /// Every subcommand needs at least a one-line summary; an unexplained command in the
    /// list is worse than no command.
    #[test]
    fn every_subcommand_is_described() {
        for sub in Cli::command().get_subcommands() {
            let name = sub.get_name();
            if name == "help" {
                continue;
            }
            assert!(
                sub.get_about().is_some(),
                "subcommand {name} has no description"
            );
            for arg in sub.get_arguments() {
                assert!(
                    arg.get_help().is_some() || arg.get_long_help().is_some(),
                    "{name} --{} has no help text",
                    arg.get_id()
                );
            }
        }
    }
}
