//! Checking a proposed episode identification against reference subtitles.
//!
//! Runtimes and synopses say which episode a title most plausibly is; a subtitle made
//! from the broadcast says what was actually said in it. When OpenSubtitles credentials
//! are configured, every proposed title's own captions are compared with a reference
//! subtitle of the episode it was proposed as, and a title whose dialogue turns out to
//! belong to a different episode stops the filing.
//!
//! References are cached under the staging root, one file per episode, so each is
//! downloaded once however often a set is re-identified — the daily download
//! allowance is small.

use anyhow::Result;
use dumo_core::config::Config;
use dumo_identify::matching::TitleMatch;
use dumo_identify::opensubtitles::{self, OpenSubtitlesClient, OpenSubtitlesError};
use dumo_identify::transcript::{self, Phrases, Verdict};
use std::path::{Path, PathBuf};

/// Reference language. Disc captions on the sets this has met are English; making it
/// configurable waits for a disc that is not.
const LANGUAGE: &str = "en";

/// Same window the dialogue scoring reads: the whole caption track.
const CAPTION_WINDOW_SECS: u32 = 4 * 3600;

/// What the check concluded for a whole proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not configured, or nothing could be checked. Filing proceeds as it would have.
    NotChecked,
    /// Every checked title confirmed and none contradicted.
    Confirmed { checked: usize, of: usize },
    /// Some checked, none contradicted, not all confirmed.
    Partial { confirmed: usize, of: usize },
    /// At least one title's dialogue belongs to another episode. Do not file.
    Contradicted,
}

/// Check each `(job id, proposed match)` against reference subtitles of series `tv_id`.
pub fn check(cfg: &Config, tv_id: u64, proposals: &[(&str, &TitleMatch)]) -> Result<Outcome> {
    let client = match OpenSubtitlesClient::from_config(&cfg.api) {
        Ok(c) => c,
        Err(OpenSubtitlesError::NoCredential) => {
            println!("Reference subtitles: not configured, so not checked.");
            return Ok(Outcome::NotChecked);
        }
        Err(e) => return Err(e.into()),
    };
    println!("Checking against reference subtitles ...");

    // One reference per distinct episode, in first-seen order.
    let mut episodes: Vec<(u32, u32)> = Vec::new();
    for (_, m) in proposals {
        let key = (m.episode.season, m.episode.number);
        if !episodes.contains(&key) {
            episodes.push(key);
        }
    }
    let mut references = load_references(cfg, &client, tv_id, &episodes);

    let titles: Vec<Phrases> = proposals
        .iter()
        .map(|(job_id, m)| title_phrases(cfg, job_id, &m.title_name))
        .collect();
    let verdicts_against = |episodes: &[(u32, u32)], references: &[Option<Phrases>]| {
        proposals
            .iter()
            .zip(&titles)
            .map(|((_, m), title)| {
                let key = (m.episode.season, m.episode.number);
                let idx = episodes.iter().position(|e| *e == key).unwrap_or(0);
                transcript::check(title, references, idx)
            })
            .collect::<Vec<Verdict>>()
    };
    let mut verdicts = verdicts_against(&episodes, &references);
    // A title that hardly matches the episode proposed for it, and matches none of the
    // others proposed, may be an episode outside them: disc 2 of a set taken to start at
    // episode 5 when disc 1 held five, so that its first title, episode 9, was proposed as
    // episode 5. Against the proposed episodes alone that read as inconclusive, which does
    // not stop filing. So such a title is checked against the rest of its season as well.
    let unmatched: Vec<u32> = proposals
        .iter()
        .zip(&verdicts)
        .filter(|(_, v)| transcript::barely_matches(v))
        .map(|((_, m), _)| m.episode.season)
        .collect();
    if !unmatched.is_empty() {
        let rest = rest_of_seasons(cfg, tv_id, &unmatched, &episodes);
        if !rest.is_empty() {
            println!(
                "  {} title(s) hardly match the episode proposed; checking them against the \
                 other {} episode(s) of the season too",
                proposals.iter().zip(&verdicts).filter(|(_, v)| transcript::barely_matches(v)).count(),
                rest.len()
            );
            references.extend(load_references(cfg, &client, tv_id, &rest));
            episodes.extend(rest);
            verdicts = verdicts_against(&episodes, &references);
        }
    }
    let names: Vec<String> = episodes
        .iter()
        .map(|(s, e)| format!("S{s:02}E{e:02}"))
        .collect();
    let (verdicts, note) = if verdicts.iter().any(|v| matches!(v, Verdict::Contradicted { .. })) {
        match by_the_sites_numbering(cfg, tv_id, proposals, &titles) {
            Some((v, note)) => (v, Some(note)),
            None => (verdicts, None),
        }
    } else {
        (verdicts, None)
    };
    if let Some(note) = note {
        println!("  {note}");
    }

    let mut confirmed = 0;
    let mut checked = 0;
    let mut contradicted = false;
    for (((_, m), verdict), _) in proposals.iter().zip(&verdicts).zip(&titles) {
        let key = (m.episode.season, m.episode.number);
        let idx = episodes.iter().position(|e| *e == key).unwrap_or(0);
        match verdict {
            Verdict::Confirmed { .. } => {
                confirmed += 1;
                checked += 1;
            }
            Verdict::Contradicted { .. } => {
                contradicted = true;
                checked += 1;
            }
            Verdict::Inconclusive { .. } => checked += 1,
            Verdict::Unchecked => {}
        }
        println!(
            "  {:<16} as {}: {}",
            m.title_name,
            names[idx],
            verdict.describe(&names)
        );
    }

    Ok(if contradicted {
        Outcome::Contradicted
    } else if checked == 0 {
        Outcome::NotChecked
    } else if confirmed == proposals.len() {
        Outcome::Confirmed {
            checked,
            of: proposals.len(),
        }
    } else {
        Outcome::Partial {
            confirmed,
            of: proposals.len(),
        }
    })
}

/// The episodes of `seasons` (by TMDB's listing) not already in `have`, in order. Empty
/// when TMDB cannot be asked.
fn rest_of_seasons(cfg: &Config, tv_id: u64, seasons: &[u32], have: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let Ok(tmdb) = dumo_identify::tmdb::TmdbClient::from_config(&cfg.api) else {
        return Vec::new();
    };
    let mut wanted: Vec<u32> = seasons.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let mut rest = Vec::new();
    for season in wanted {
        let Ok(listing) = tmdb.season(tv_id, season) else {
            continue;
        };
        rest.extend(
            listing
                .episodes
                .iter()
                .map(|e| (season, e.number))
                .filter(|k| !have.contains(k)),
        );
    }
    rest
}

/// Verdicts for every proposal under the subtitle site's own numbering, when that
/// numbering explains what TMDB's could not: `None` unless some numbering leaves no
/// title contradicted and confirms at least one.
///
/// TMDB lists a two-part episode as one entry, and the site may number its halves as two,
/// which puts every later episode one number higher there. Which of a season's doubles
/// the site splits is not in TMDB's listing (Danny Phantom season 2 lists "Reign Storm"
/// and "The Ultimate Enemy" alike, and the site splits only the first), so each count of
/// splits is tried in turn, fewest first, and the first that leaves nothing contradicted
/// is taken. Only tried when TMDB's own numbering contradicted a title, so a season that
/// checks out costs no more downloads than before.
fn by_the_sites_numbering(
    cfg: &Config,
    tv_id: u64,
    proposals: &[(&str, &TitleMatch)],
    titles: &[Phrases],
) -> Option<(Vec<Verdict>, String)> {
    let season = proposals.first()?.1.episode.season;
    if proposals.iter().any(|(_, m)| m.episode.season != season) {
        return None;
    }
    let tmdb = dumo_identify::tmdb::TmdbClient::from_config(&cfg.api).ok()?;
    let listing = tmdb.season(tv_id, season).ok()?;
    let entries: Vec<(u32, Option<u32>)> =
        listing.episodes.iter().map(|e| (e.number, e.runtime_mins)).collect();
    for taken in 1..=dumo_identify::numbering::double_count(&entries) {
        let numbers = dumo_identify::numbering::subtitle_numbers_through(&entries, taken)?;
        let mapped = references_mapped(cfg, tv_id, season, &numbers).ok()??;
        let verdicts: Vec<Verdict> = proposals
            .iter()
            .zip(titles)
            .map(|((_, m), title)| {
                let idx = listing.episodes.iter().position(|e| e.number == m.episode.number);
                idx.map(|i| transcript::check(title, &mapped.references, i))
                    .unwrap_or(Verdict::Unchecked)
            })
            .collect();
        let contradicted = verdicts.iter().any(|v| matches!(v, Verdict::Contradicted { .. }));
        let confirmed = verdicts.iter().any(|v| matches!(v, Verdict::Confirmed { .. }));
        if !contradicted && confirmed {
            let split: Vec<String> = numbers
                .iter()
                .zip(&listing.episodes)
                .filter(|(n, _)| n.len() == 2)
                .map(|(_, e)| format!("E{:02}", e.number))
                .collect();
            return Some((
                verdicts,
                format!(
                    "TMDB's numbering contradicts a title, but the subtitle site's does not: it \
                     numbers {} as two episodes, which puts the episodes after it one higher there.",
                    split.join(" and ")
                ),
            ));
        }
    }
    None
}

/// References for `episodes`, `(season, number)` each, in the same order: cached, or
/// downloaded and cached. `None` for an episode with no reference to be had.
fn load_references(
    cfg: &Config,
    client: &OpenSubtitlesClient,
    tv_id: u64,
    episodes: &[(u32, u32)],
) -> Vec<Option<Phrases>> {
    let mut quota_hit = false;
    let mut references: Vec<Option<Phrases>> = Vec::new();
    for &(season, number) in episodes {
        let text = if quota_hit {
            cached(cfg, tv_id, season, number)
        } else {
            match reference(cfg, client, tv_id, season, number) {
                Ok(t) => t,
                Err(OpenSubtitlesError::QuotaExhausted) => {
                    println!(
                        "  the download allowance ran out; episodes without a cached \
                         reference are not checked this time"
                    );
                    quota_hit = true;
                    cached(cfg, tv_id, season, number)
                }
                Err(e) => {
                    println!("  S{season:02}E{number:02}: no reference ({e})");
                    None
                }
            }
        };
        references.push(text.map(|t| {
            Phrases::from_text(&dumo_backends::subtitles::dialogue_text(&t))
        }));
    }
    references
}

/// References for every given episode, or `None` when no credentials are configured.
pub fn references_for(
    cfg: &Config,
    tv_id: u64,
    episodes: &[(u32, u32)],
) -> Result<Option<Vec<Option<Phrases>>>> {
    let client = match OpenSubtitlesClient::from_config(&cfg.api) {
        Ok(c) => c,
        Err(OpenSubtitlesError::NoCredential) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(load_references(cfg, &client, tv_id, episodes)))
}

/// A season's references read by the subtitle site's numbering rather than TMDB's, one
/// entry per TMDB episode in the listing's order.
pub struct MappedReferences {
    /// What each episode's reference says: for an entry the site numbers as two episodes,
    /// both of them.
    pub references: Vec<Option<Phrases>>,
    /// Each episode's reference as two halves, for telling a two-part episode's halves
    /// apart: the site's two episodes where it numbers them so (`true`), else its one
    /// subtitle cut in the middle (`false`).
    pub halves: Vec<Option<(Phrases, Phrases, bool)>>,
}

/// References for a season's episodes at the site's `numbers` (see
/// `dumo_identify::numbering`), one list of episode numbers per TMDB entry. `None` when
/// no credentials are configured.
pub fn references_mapped(
    cfg: &Config,
    tv_id: u64,
    season: u32,
    numbers: &[Vec<u32>],
) -> Result<Option<MappedReferences>> {
    let client = match OpenSubtitlesClient::from_config(&cfg.api) {
        Ok(c) => c,
        Err(OpenSubtitlesError::NoCredential) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut wanted: Vec<u32> = numbers.iter().flatten().copied().collect();
    wanted.sort_unstable();
    wanted.dedup();
    let keys: Vec<(u32, u32)> = wanted.iter().map(|&n| (season, n)).collect();
    let loaded = load_references(cfg, &client, tv_id, &keys);
    let at = |n: u32| {
        wanted
            .iter()
            .position(|&w| w == n)
            .and_then(|i| loaded[i].clone())
    };
    let mut out = MappedReferences { references: Vec::new(), halves: Vec::new() };
    for ns in numbers {
        match ns.as_slice() {
            [a, b] => {
                let (first, second) = (at(*a), at(*b));
                out.references.push(match (&first, &second) {
                    (Some(x), Some(y)) => Some(x.union(y)),
                    // One half missing: the other alone still says which episode it is.
                    (x, y) => x.clone().or_else(|| y.clone()),
                });
                out.halves.push(first.zip(second).map(|(x, y)| (x, y, true)));
            }
            [n] => {
                out.references.push(at(*n));
                out.halves.push(reference_halves(cfg, tv_id, season, *n).map(|(x, y)| (x, y, false)));
            }
            _ => {
                out.references.push(None);
                out.halves.push(None);
            }
        }
    }
    Ok(Some(out))
}

/// The two halves of an episode's cached reference, as phrases, for telling the halves
/// of a two-part episode apart. `None` when no reference is cached.
pub fn reference_halves(cfg: &Config, tv_id: u64, season: u32, number: u32) -> Option<(Phrases, Phrases)> {
    let srt = cached(cfg, tv_id, season, number)?;
    let (a, b) = dumo_identify::versions::split_srt(&srt);
    let phrases = |t: &str| Phrases::from_text(&dumo_backends::subtitles::dialogue_text(t));
    Some((phrases(&a), phrases(&b)))
}

/// A title's own dialogue as phrases; empty when it has none that can be read.
pub fn title_phrases(cfg: &Config, job_id: &str, title_name: &str) -> Phrases {
    let path = title_path(cfg, job_id, title_name);
    dumo_backends::subtitles::extract_text(&path, CAPTION_WINDOW_SECS)
        .map(|srt| Phrases::from_text(&dumo_backends::subtitles::dialogue_text(&srt)))
        .unwrap_or_else(|_| Phrases::from_text(""))
}

/// Print what an outcome means for filing, and say whether filing may go ahead.
pub fn permits_filing(outcome: Outcome) -> bool {
    match outcome {
        Outcome::Contradicted => {
            println!();
            println!(
                "Not filing: reference subtitles say at least one title above is a different \
                 episode from the one proposed. Nothing was moved."
            );
            false
        }
        Outcome::Confirmed { checked, of } => {
            println!("Reference subtitles confirm all {checked} of {of} title(s).");
            true
        }
        Outcome::Partial { confirmed, of } => {
            println!(
                "Reference subtitles confirm {confirmed} of {of} title(s) and contradict none."
            );
            true
        }
        Outcome::NotChecked => true,
    }
}

/// Where a ripped title lives in its job: under `raw/`, or at the top level for jobs
/// laid out before `raw/` existed. The same rule filing uses.
fn title_path(cfg: &Config, job_id: &str, title_name: &str) -> PathBuf {
    let job_dir = cfg.staging.job_dir(job_id);
    let raw = job_dir.join("raw").join(title_name);
    if raw.is_file() {
        raw
    } else {
        job_dir.join(title_name)
    }
}

fn cache_path(cfg: &Config, tv_id: u64, season: u32, number: u32) -> PathBuf {
    cfg.staging
        .root
        .join("cache")
        .join("subtitles")
        .join(format!("tmdb-tv-{tv_id}"))
        .join(format!("S{season:02}E{number:02}.{LANGUAGE}.srt"))
}

fn cached(cfg: &Config, tv_id: u64, season: u32, number: u32) -> Option<String> {
    std::fs::read_to_string(cache_path(cfg, tv_id, season, number)).ok()
}

/// The reference subtitle for one episode: from the cache, or searched for, downloaded
/// and cached. `Ok(None)` when no usable subtitle exists for it.
fn reference(
    cfg: &Config,
    client: &OpenSubtitlesClient,
    tv_id: u64,
    season: u32,
    number: u32,
) -> std::result::Result<Option<String>, OpenSubtitlesError> {
    if let Some(t) = cached(cfg, tv_id, season, number) {
        return Ok(Some(t));
    }
    let files = client.search_episode(tv_id, season, number, LANGUAGE)?;
    let Some(best) = opensubtitles::pick_best(&files) else {
        return Ok(None);
    };
    let text = client.download(best.file_id)?;
    // A cache write failing loses nothing but a future download, so it is reported and
    // the reference is still used.
    if let Err(e) = write_cache(&cache_path(cfg, tv_id, season, number), &text) {
        println!("  (could not cache the S{season:02}E{number:02} reference: {e})");
    }
    Ok(Some(text))
}

/// Write through a temporary name, so an interrupted write never leaves a truncated
/// reference that would later be read as a whole one.
fn write_cache(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("srt.partial");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_write_is_whole_or_absent() {
        let dir = std::env::temp_dir().join(format!("dumo-refsubs-{}", std::process::id()));
        let path = dir.join("tmdb-tv-1").join("S01E02.en.srt");
        write_cache(&path, "1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("Hello"));
        assert!(!path.with_extension("srt.partial").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_contradiction_stops_filing() {
        assert!(!permits_filing(Outcome::Contradicted));
        assert!(permits_filing(Outcome::NotChecked));
        assert!(permits_filing(Outcome::Partial { confirmed: 1, of: 3 }));
        assert!(permits_filing(Outcome::Confirmed { checked: 3, of: 3 }));
    }
}
