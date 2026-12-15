//! Structural analysis of a ripped video disc.
//!
//! A DVD rip arrives as a set of anonymous titles. Before any online lookup can help, we
//! need to know the disc's *shape*: is this one feature film, a set of episodes, or a
//! feature plus extras? That question is answerable offline, from duration and chapter
//! layout alone, and answering it first is what makes the online lookup tractable —
//! searching for "an episode around 51 minutes" is a far better query than "something".
//!
//! Everything here is a **heuristic**. Nothing it concludes is ever auto-accepted: per
//! the project's identification policy, only cryptographic matches qualify, and disc
//! shape is inference. The output is a proposal with its reasoning attached.

use crate::playall::{self, Span};
use dumo_core::Confidence;

/// What a single title on the disc appears to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleRole {
    /// A feature-length main title.
    Feature,
    /// One of several similar-length main titles.
    Episode,
    /// Short content: trailers, featurettes, menus, stingers.
    Extra,
}

impl std::fmt::Display for TitleRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TitleRole::Feature => "feature",
            TitleRole::Episode => "episode",
            TitleRole::Extra => "extra",
        })
    }
}

/// Overall shape of the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscShape {
    /// One feature-length title: a film.
    Movie,
    /// Several similar-length titles: episodes of a series.
    Series,
    /// Several main titles of clearly different lengths — could be a double feature, a
    /// film plus a long documentary, or a mixed compilation. Genuinely ambiguous.
    Mixed,
    /// Nothing of feature length; extras only.
    ExtrasOnly,
    Unknown,
}

impl std::fmt::Display for DiscShape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DiscShape::Movie => "movie",
            DiscShape::Series => "series (episodes)",
            DiscShape::Mixed => "mixed / ambiguous",
            DiscShape::ExtrasOnly => "extras only",
            DiscShape::Unknown => "unknown",
        })
    }
}

/// The media category a disc's content should be filed under.
///
/// This is the routing key `migrate` uses, so it decides which share the content lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCategory {
    Movies,
    Tv,
}

impl MediaCategory {
    pub fn slug(self) -> &'static str {
        match self {
            MediaCategory::Movies => "movies",
            MediaCategory::Tv => "tv",
        }
    }
}

/// One analysed title.
#[derive(Debug, Clone)]
pub struct AnalysedTitle {
    /// Filename as staged.
    pub name: String,
    pub duration_secs: f64,
    pub chapters: usize,
    pub role: TitleRole,
    pub why: String,
}

impl AnalysedTitle {
    pub fn duration_hms(&self) -> String {
        let s = self.duration_secs.round() as u64;
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    }
}

/// The result of analysing a whole disc.
#[derive(Debug, Clone)]
pub struct DiscAnalysis {
    pub shape: DiscShape,
    /// Suggested category, when the shape implies one.
    pub category: Option<MediaCategory>,
    pub confidence: Confidence,
    pub titles: Vec<AnalysedTitle>,
    pub evidence: Vec<String>,
}

impl DiscAnalysis {
    pub fn main_titles(&self) -> impl Iterator<Item = &AnalysedTitle> {
        self.titles.iter().filter(|t| t.role != TitleRole::Extra)
    }

    pub fn extras(&self) -> impl Iterator<Item = &AnalysedTitle> {
        self.titles.iter().filter(|t| t.role == TitleRole::Extra)
    }
}

/// Tunables for the analysis.
#[derive(Debug, Clone, Copy)]
pub struct AnalysisParams {
    /// Titles shorter than this are extras rather than content.
    pub min_main_secs: f64,
    /// Below this, even a chaptered title is treated as an extra.
    pub max_extra_secs: f64,
    /// Main titles within this fraction of the median count as "the same length",
    /// which is what distinguishes an episode set from a double feature.
    pub episode_tolerance: f64,
    /// A single title at least this long is a feature rather than a long episode.
    pub feature_secs: f64,
}

impl Default for AnalysisParams {
    fn default() -> Self {
        Self {
            // 15 minutes: longer than any trailer or featurette, shorter than a
            // half-hour episode minus adverts.
            min_main_secs: 15.0 * 60.0,
            max_extra_secs: 15.0 * 60.0,
            // Episodes of one series vary by a few minutes; a film and a documentary
            // on the same disc differ by far more.
            episode_tolerance: 0.20,
            // 75 minutes is comfortably past TV episode length.
            feature_secs: 75.0 * 60.0,
        }
    }
}

/// Input for analysis: one staged title.
#[derive(Debug, Clone)]
pub struct TitleInput {
    pub name: String,
    pub duration_secs: f64,
    pub chapters: usize,
    /// Display aspect ratio of its picture, width over height, when known.
    pub display_aspect: Option<f64>,
}

/// Feature-length titles this close in running time, with the same chapters, are one
/// film more than once. A DVD's widescreen and full-screen versions differ by a second
/// or two; no two episodes of a series match that closely.
const VERSION_TOLERANCE_SECS: f64 = 10.0;

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = v.len() / 2;
    if v.len() % 2 == 0 {
        (v[mid - 1] + v[mid]) / 2.0
    } else {
        v[mid]
    }
}

/// How far apart the longest and shortest of some durations are, as a fraction of the
/// longest.
fn spread_of(durations: &[f64]) -> f64 {
    let lo = durations.iter().cloned().fold(f64::MAX, f64::min);
    let hi = durations.iter().cloned().fold(0.0_f64, f64::max);
    if hi > 0.0 {
        (hi - lo) / hi
    } else {
        0.0
    }
}

/// Work out what a disc contains from its titles' durations and chapter layout.
pub fn analyse(titles: &[TitleInput], params: AnalysisParams) -> DiscAnalysis {
    let mut analysed: Vec<AnalysedTitle> = Vec::new();
    let mut evidence: Vec<String> = Vec::new();

    if titles.is_empty() {
        return DiscAnalysis {
            shape: DiscShape::Unknown,
            category: None,
            confidence: Confidence::Unknown,
            titles: analysed,
            evidence: vec!["no titles to analyse".into()],
        };
    }

    // Length is the first filter, but not the only one.
    //
    // Authored content carries chapter markers; bonus features usually do not. That is
    // only worth acting on when the disc itself demonstrates the distinction — if *some*
    // titles here have chapters and others have none, the authoring made a deliberate
    // split and the chapterless ones are extras whatever their length. Where no title has
    // chapters, the signal says nothing and length decides alone.
    //
    // The case this exists for: a 17-minute chapterless featurette sitting beside a
    // 104-minute 8-chapter film and a 52-minute 4-chapter episode. On length alone it
    // cleared the 15-minute threshold and was counted as an episode, which pushed a
    // box set to 31 titles against a 30-episode season and made the whole set unsolvable.
    // A title that plays others back to back is no content of its own, and counted as
    // a main title it makes an episode disc look like a feature plus episodes.
    let spans: Vec<Span> = titles
        .iter()
        .map(|t| Span {
            secs: t.duration_secs.round() as u64,
            chapters: t.chapters as u32,
        })
        .collect();
    let play_all = playall::find(&spans);
    let is_play_all = |t: &TitleInput| {
        play_all
            .as_ref()
            .map(|p| std::ptr::eq(t, &titles[p.position]))
            .unwrap_or(false)
    };

    let long_enough: Vec<&TitleInput> = titles
        .iter()
        .filter(|t| t.duration_secs >= params.min_main_secs && !is_play_all(t))
        .collect();
    let chaptering_is_meaningful = long_enough.iter().any(|t| t.chapters > 0)
        && long_enough.iter().any(|t| t.chapters == 0);

    // The split usually runs the other way round on a disc authored without chapters in
    // its episodes. Robot Chicken S1 disc 1 has ten 11 min episodes with none, beside
    // 14–19 min extras with 7 to 19. The chapterless side is the episodes when it
    // looks like a set of them and the chaptered side looks like nothing in particular:
    // at least three titles of one length, more of them than chaptered ones, against
    // chaptered titles of mixed lengths with no film among them.
    let chapterless_are_episodes = chaptering_is_meaningful && {
        let (bare, marked): (Vec<f64>, Vec<f64>) = {
            let bare = long_enough.iter().filter(|t| t.chapters == 0);
            let marked = long_enough.iter().filter(|t| t.chapters > 0);
            (
                bare.map(|t| t.duration_secs).collect(),
                marked.map(|t| t.duration_secs).collect(),
            )
        };
        let one_length = |v: &[f64]| v.len() > 1 && spread_of(v) <= params.episode_tolerance;
        bare.len() >= 3
            && bare.len() > marked.len()
            && one_length(&bare)
            && !one_length(&marked)
            && marked.iter().all(|&d| d < params.feature_secs)
    };

    let is_content = |t: &TitleInput| -> bool {
        let authored_as_extra = if chapterless_are_episodes {
            t.chapters > 0
        } else {
            chaptering_is_meaningful && t.chapters == 0
        };
        t.duration_secs >= params.min_main_secs && !authored_as_extra && !is_play_all(t)
    };

    let mains: Vec<&TitleInput> = titles.iter().filter(|t| is_content(t)).collect();

    let main_durations: Vec<f64> = mains.iter().map(|t| t.duration_secs).collect();
    let med = median(main_durations.clone());

    // Are the main titles all about the same length?
    //
    // Measured as spread across the whole set — (max - min) / max — rather than each
    // item's distance from the median. With only two titles the median sits exactly
    // between them, so a 102 min film and a 69 min documentary each land 19% from it and
    // would pass a 20% median test despite differing by a third. Spread does not have
    // that blind spot.
    let lo = main_durations.iter().cloned().fold(f64::MAX, f64::min);
    let hi = main_durations.iter().cloned().fold(0.0_f64, f64::max);
    let spread = spread_of(&main_durations);
    let uniform = mains.len() > 1 && spread <= params.episode_tolerance;

    // The same film more than once: a DVD with widescreen and full-screen versions, or
    // a Blu-ray with the feature on two playlists. Read as two episodes, it was matched
    // against a series and filed as nonsense. Of the versions the widest picture is
    // kept, since full screen crops the sides off; the first on the disc among equals.
    let versions = mains.len() > 1
        && lo >= params.feature_secs
        && hi - lo <= VERSION_TOLERANCE_SECS
        && mains.iter().all(|t| t.chapters == mains[0].chapters);
    let aspect = |t: &TitleInput| t.display_aspect.unwrap_or(0.0);
    let kept_version: Option<&TitleInput> = if versions {
        mains
            .iter()
            .copied()
            .reduce(|best, t| if aspect(t) > aspect(best) + 0.01 { t } else { best })
    } else {
        None
    };
    let is_other_version =
        |t: &TitleInput| kept_version.map(|k| !std::ptr::eq(k, t)).unwrap_or(false) && is_content(t);

    let (shape, category, confidence) = match mains.len() {
        0 => (DiscShape::ExtrasOnly, None, Confidence::Weak),
        1 => {
            let d = main_durations[0];
            if d >= params.feature_secs {
                (DiscShape::Movie, Some(MediaCategory::Movies), Confidence::Strong)
            } else {
                // A single ~45 minute title is more likely one episode than a film.
                (DiscShape::Mixed, None, Confidence::Weak)
            }
        }
        _ if versions => (DiscShape::Movie, Some(MediaCategory::Movies), Confidence::Strong),
        _ if uniform => (DiscShape::Series, Some(MediaCategory::Tv), Confidence::Strong),
        _ => (DiscShape::Mixed, None, Confidence::Weak),
    };

    // Named as a person would, without the staging directory.
    let short_name = |t: &TitleInput| -> String {
        std::path::Path::new(&t.name)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| t.name.clone())
    };
    let ratio = |t: &TitleInput| {
        t.display_aspect
            .map(|a| format!("{a:.2}:1"))
            .unwrap_or_else(|| "unknown".into())
    };
    for t in titles {
        let is_extra = !is_content(t) || is_other_version(t);
        let short = t.duration_secs < params.min_main_secs;
        let role = if is_extra {
            TitleRole::Extra
        } else {
            match shape {
                DiscShape::Series => TitleRole::Episode,
                _ => TitleRole::Feature,
            }
        };
        let why = if is_play_all(t) {
            let p = play_all.as_ref().expect("is_play_all implies a play-all");
            format!(
                "plays {} to {} back to back ({:.0} min against {:.0} min, chapters \
                 {}) — a play-all, no unique content",
                titles[p.members[0]].name,
                titles[*p.members.last().expect("a play-all has members")].name,
                t.duration_secs / 60.0,
                p.members_secs as f64 / 60.0,
                if p.members.iter().map(|&i| titles[i].chapters).sum::<usize>() == t.chapters {
                    "the same"
                } else {
                    "differing"
                }
            )
        } else if is_other_version(t) {
            let k = kept_version.expect("another version implies a kept one");
            format!(
                "the same {:.0} min and {} chapter(s) as {}: another version of the film, \
                 its picture {} against {}",
                t.duration_secs / 60.0,
                t.chapters,
                short_name(k),
                ratio(t),
                ratio(k)
            )
        } else if is_extra && !short && chapterless_are_episodes {
            format!(
                "{:.0} min with {} chapter(s), where the run of same-length titles here \
                 has none — authored as an extra",
                t.duration_secs / 60.0,
                t.chapters
            )
        } else if is_extra && !short {
            format!(
                "{:.0} min but no chapters, where other titles here have them — \
                 authored as an extra",
                t.duration_secs / 60.0
            )
        } else if is_extra {
            format!(
                "{:.0} min is under the {:.0} min content threshold{}",
                t.duration_secs / 60.0,
                params.min_main_secs / 60.0,
                if t.chapters == 0 {
                    ", and it has no chapters"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "{:.0} min with {} chapter(s)",
                t.duration_secs / 60.0,
                t.chapters
            )
        };
        analysed.push(AnalysedTitle {
            name: t.name.clone(),
            duration_secs: t.duration_secs,
            chapters: t.chapters,
            role,
            why,
        });
    }

    // Explain the conclusion in the same terms a person would use.
    let set_aside = usize::from(play_all.is_some());
    evidence.push(format!(
        "{} title(s): {} of content length, {} shorter",
        titles.len(),
        mains.len(),
        titles.len() - mains.len() - set_aside
    ));
    if let Some(p) = &play_all {
        evidence.push(format!(
            "{} plays {} other titles back to back, so it is set aside as a play-all",
            titles[p.position].name,
            p.members.len()
        ));
    }
    if chapterless_are_episodes {
        evidence.push(
            "the titles without chapters are a run of one length and those with them are \
             not, so the chaptered ones are taken for extras"
                .to_string(),
        );
    }

    match shape {
        DiscShape::Series => {
            evidence.push(format!(
                "main titles run {:.0}–{:.0} min, a spread of {:.0}% (within {:.0}%) — \
                 consistent with episodes of one series",
                lo / 60.0,
                hi / 60.0,
                spread * 100.0,
                params.episode_tolerance * 100.0
            ));
        }
        DiscShape::Movie if versions => {
            let k = kept_version.expect("versions have a kept one");
            evidence.push(format!(
                "{} main titles of the same length ({:.0} min, within {:.0} s) and the same \
                 chapters — versions of one film, not episodes",
                mains.len(),
                med / 60.0,
                VERSION_TOLERANCE_SECS
            ));
            evidence.push(format!(
                "keeping the widest picture: {} at {}",
                short_name(k),
                ratio(k)
            ));
        }
        DiscShape::Movie => evidence.push(format!(
            "a single {:.0} min title, past the {:.0} min feature threshold",
            med / 60.0,
            params.feature_secs / 60.0
        )),
        DiscShape::Mixed if mains.len() > 1 => {
            evidence.push(format!(
                "main titles run {:.0}–{:.0} min, a spread of {:.0}% — too varied to be one \
                 episode set; could be a double feature, or a feature plus a long extra",
                lo / 60.0,
                hi / 60.0,
                spread * 100.0
            ));
        }
        DiscShape::Mixed => evidence.push(format!(
            "a single {:.0} min title: too short to assume a feature, too long to be an extra",
            med / 60.0
        )),
        DiscShape::ExtrasOnly => evidence.push(format!(
            "nothing reaches the {:.0} min content threshold",
            params.min_main_secs / 60.0
        )),
        DiscShape::Unknown => {}
    }

    let chaptered = analysed
        .iter()
        .filter(|t| t.role != TitleRole::Extra && t.chapters > 0)
        .count();
    if chaptered > 0 {
        evidence.push(format!(
            "{chaptered} main title(s) carry chapter markers, as authored content does"
        ));
    }

    evidence.push(
        "structural inference only — never auto-accepted; confirm before filing".to_string(),
    );

    DiscAnalysis {
        shape,
        category,
        confidence,
        titles: analysed,
        evidence,
    }
}

/// Share of the shorter's dialogue that feature-length titles must have in common to be
/// one film rather than episodes.
///
/// Different episodes of one series share 2.6% to 5.3% of their phrases (see
/// [`crate::transcript::MIN_SAME_SHARE`]). The decoy playlist on the Super 8 DVD, the
/// film's scenes in a scrambled order, shares 99.4% with the film. Half sits far from
/// both; another cut of the film, missing or adding a few scenes, clears it as well.
pub const SAME_FILM_SHARE: f64 = 0.5;

/// Whether the structure alone calls a disc's main titles episodes while every one of
/// them is feature length: the case where [`one_film`] could say otherwise, and the
/// only one worth reading the titles' dialogue for.
pub fn may_be_one_film(analysis: &DiscAnalysis, params: AnalysisParams) -> bool {
    let mains: Vec<_> = analysis.main_titles().collect();
    analysis.shape == DiscShape::Series
        && mains.len() > 1
        && mains.iter().all(|t| t.duration_secs >= params.feature_secs)
}

/// Read a disc structure calls episodes as one film when its main titles speak the same
/// dialogue.
///
/// Some DVDs carry decoy playlists to confuse copying: the film again, its scenes in a
/// scrambled order. Super 8 has one at 103 min beside the 112 min film, both with 18
/// chapters, which two feature-length titles within 20% of each other read as two
/// episodes, and the disc was matched against a series. Their dialogue is the film's
/// either way, where two episodes share almost none. The longest is kept as the
/// feature, the title a film is matched by, and the others are set aside as extras.
///
/// `dialogue` holds the main titles' phrases by name. `None` unless every main title has
/// enough dialogue to compare and each shares [`SAME_FILM_SHARE`] with the longest.
pub fn one_film(
    analysis: &DiscAnalysis,
    params: AnalysisParams,
    dialogue: &[(String, crate::transcript::Phrases)],
) -> Option<DiscAnalysis> {
    if !may_be_one_film(analysis, params) {
        return None;
    }
    let phrases = |name: &str| {
        dialogue
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, p)| p)
            .filter(|p| p.is_usable())
    };
    let mut keep: Option<&AnalysedTitle> = None;
    for t in analysis.main_titles() {
        if keep.map(|k| t.duration_secs > k.duration_secs + 1.0).unwrap_or(true) {
            keep = Some(t);
        }
    }
    let keep = keep?;
    let kept = phrases(&keep.name)?;
    let mut shares = Vec::new();
    for t in analysis.main_titles().filter(|t| !std::ptr::eq(*t, keep)) {
        let share = phrases(&t.name)?.shared(kept);
        if share < SAME_FILM_SHARE {
            return None;
        }
        shares.push((t.name.clone(), share));
    }

    let short = |name: &str| {
        std::path::Path::new(name)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| name.to_string())
    };
    let mut out = analysis.clone();
    out.shape = DiscShape::Movie;
    out.category = Some(MediaCategory::Movies);
    out.confidence = Confidence::Strong;
    for t in &mut out.titles {
        if let Some((_, share)) = shares.iter().find(|(n, _)| *n == t.name) {
            t.role = TitleRole::Extra;
            t.why = format!(
                "{:.0} min, but {:.0}% of its dialogue is {}'s: the film again, as another \
                 cut or a decoy playlist of its scenes out of order",
                t.duration_secs / 60.0,
                share * 100.0,
                short(&keep.name)
            );
        } else if t.name == keep.name {
            t.role = TitleRole::Feature;
        }
    }
    // Right after the line it answers, that the titles look like episodes.
    let at = out
        .evidence
        .iter()
        .position(|e| e.contains("consistent with episodes"))
        .map(|i| i + 1)
        .unwrap_or_else(|| out.evidence.len().saturating_sub(1));
    out.evidence.insert(
        at,
        format!(
            "but the {} main titles speak the same dialogue, at least {:.0}% shared where \
             episodes share almost none — one film, not episodes; keeping the longest, {}",
            shares.len() + 1,
            shares.iter().map(|(_, s)| s).fold(1.0_f64, |a, &b| a.min(b)) * 100.0,
            short(&keep.name)
        ),
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, mins: f64, chapters: usize) -> TitleInput {
        TitleInput {
            name: name.into(),
            duration_secs: mins * 60.0,
            chapters,
            display_aspect: None,
        }
    }

    /// Real data from ESPN 30 for 30 disc 1: three ~51 min titles plus two short extras.
    /// Frieren S1 Part 1 disc 1: without setting the 201 min play-all aside, the disc
    /// read as "mixed" and the play-all was proposed as episode 9.
    #[test]
    fn a_play_all_is_set_aside_not_counted_as_content() {
        let mut titles: Vec<TitleInput> = [
            (1561, 5), (1561, 5), (1471, 5), (1562, 5), (1471, 6), (1471, 6), (1472, 6),
            (1471, 6), (12045, 44), (859, 8), (305, 8),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(secs, chapters))| TitleInput {
            name: format!("FRIEREN_t{i:02}.mkv"),
            duration_secs: secs as f64,
            chapters,
            display_aspect: None,
        })
        .collect();
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.shape, DiscShape::Series);
        assert_eq!(a.main_titles().count(), 8);
        let pa = a.titles.iter().find(|t| t.name == "FRIEREN_t08.mkv").unwrap();
        assert_eq!(pa.role, TitleRole::Extra);
        assert!(pa.why.contains("play-all"), "{}", pa.why);
        assert!(a.evidence.iter().any(|e| e == "11 title(s): 8 of content length, 2 shorter"));

        // Chapters that do not add up leave it as content: too weak to drop on.
        titles[8].chapters = 30;
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.main_titles().count(), 9);
    }

    #[test]
    fn recognises_an_episode_disc() {
        let a = analyse(
            &[
                t("B1_t01.mkv", 51.2, 4),
                t("C5_t00.mkv", 7.1, 0),
                t("D1_t02.mkv", 54.0, 4),
                t("E1_t04.mkv", 51.9, 4),
                t("F5_t03.mkv", 6.0, 0),
            ],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
        assert_eq!(a.category, Some(MediaCategory::Tv));
        assert_eq!(a.main_titles().count(), 3);
        assert_eq!(a.extras().count(), 2);
        assert!(a.main_titles().all(|t| t.role == TitleRole::Episode));
    }

    /// Real data from disc 3: 102 min and 69 min. Too different to be one episode set,
    /// so the honest answer is "ambiguous", not a guess.
    #[test]
    fn flags_a_mixed_disc_rather_than_guessing() {
        let a = analyse(
            &[
                t("B1_t00.mkv", 102.5, 6),
                t("D1_t01.mkv", 69.3, 5),
                t("I3_t02.mkv", 6.3, 0),
            ],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Mixed);
        assert_eq!(a.category, None, "must not pick a category when ambiguous");
        assert_eq!(a.confidence, Confidence::Weak);
    }

    /// Regression test for the median pitfall: with two titles the median sits midway
    /// between them, so each is equidistant and a median-based tolerance wrongly passes.
    /// Spread across the set is the correct measure.
    #[test]
    fn two_very_different_titles_are_not_an_episode_set() {
        let a = analyse(
            &[t("long.mkv", 102.0, 6), t("short.mkv", 69.0, 5)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Mixed);
    }

    #[test]
    fn recognises_a_single_feature_as_a_movie() {
        let a = analyse(
            &[t("main.mkv", 118.0, 24), t("trailer.mkv", 2.0, 0)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Movie);
        assert_eq!(a.category, Some(MediaCategory::Movies));
        assert_eq!(a.main_titles().count(), 1);
    }

    /// Sleeping Beauty's 2003 DVD: the film in full screen and in widescreen, each
    /// 1:15:27 with 30 chapters, plus previews. Read as two episodes, it was matched to a
    /// TV series.
    #[test]
    fn two_versions_of_a_film_are_one_film_keeping_the_widest_picture() {
        let mut titles = vec![
            t("N1_t00.mkv", 75.45, 30),
            t("A1_t01.mkv", 8.47, 8),
            t("N2_t02.mkv", 75.46, 30),
        ];
        titles[0].display_aspect = Some(4.0 / 3.0);
        titles[2].display_aspect = Some(853.0 / 480.0);
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.shape, DiscShape::Movie);
        assert_eq!(a.category, Some(MediaCategory::Movies));
        let mains: Vec<_> = a.main_titles().map(|t| t.name.as_str()).collect();
        assert_eq!(mains, vec!["N2_t02.mkv"], "the widescreen one");
        let other = a.titles.iter().find(|t| t.name == "N1_t00.mkv").unwrap();
        assert_eq!(other.role, TitleRole::Extra);
        assert!(other.why.contains("another version"), "{}", other.why);

        // Equal pictures: the first on the disc.
        titles[0].display_aspect = titles[2].display_aspect;
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.main_titles().next().unwrap().name, "N1_t00.mkv");
    }

    /// Episodes that happen to run long are still episodes: they differ by more than
    /// seconds, or are not of feature length, or are chaptered differently.
    #[test]
    fn long_episodes_are_not_mistaken_for_versions_of_a_film() {
        let a = analyse(
            &[t("e1.mkv", 88.5, 6), t("e2.mkv", 89.7, 6)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
        let a = analyse(
            &[t("e1.mkv", 52.0, 4), t("e2.mkv", 52.05, 4)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
        let a = analyse(
            &[t("e1.mkv", 80.0, 6), t("e2.mkv", 80.05, 7)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
    }

    /// A lone 45 minute title is more likely one episode than a film, so it must not be
    /// filed as a movie on length alone.
    #[test]
    fn a_single_short_title_is_ambiguous_not_a_movie() {
        let a = analyse(&[t("only.mkv", 45.0, 4)], AnalysisParams::default());
        assert_eq!(a.shape, DiscShape::Mixed);
        assert_eq!(a.category, None);
    }

    #[test]
    fn a_disc_of_only_shorts_is_extras_only() {
        let a = analyse(
            &[t("a.mkv", 5.0, 0), t("b.mkv", 8.0, 0)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::ExtrasOnly);
        assert_eq!(a.main_titles().count(), 0);
    }

    #[test]
    fn no_titles_is_unknown() {
        let a = analyse(&[], AnalysisParams::default());
        assert_eq!(a.shape, DiscShape::Unknown);
        assert_eq!(a.confidence, Confidence::Unknown);
    }

    /// Half-hour comedies: shorter, but still a uniform set.
    #[test]
    fn recognises_short_form_episodes() {
        let a = analyse(
            &[
                t("e1.mkv", 22.0, 3),
                t("e2.mkv", 23.0, 3),
                t("e3.mkv", 22.5, 3),
                t("e4.mkv", 21.8, 3),
            ],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
        assert_eq!(a.main_titles().count(), 4);
    }

    /// Nothing here may ever be auto-accepted, however confident it looks.
    #[test]
    fn analysis_is_never_auto_acceptable() {
        let a = analyse(
            &[t("a.mkv", 51.0, 4), t("b.mkv", 52.0, 4)],
            AnalysisParams::default(),
        );
        assert_eq!(a.shape, DiscShape::Series);
        assert!(
            !a.confidence.is_auto_acceptable(),
            "structural inference must always require confirmation"
        );
    }

    #[test]
    fn evidence_is_always_populated() {
        let a = analyse(&[t("a.mkv", 51.0, 4)], AnalysisParams::default());
        assert!(!a.evidence.is_empty());
    }

    #[test]
    fn median_handles_even_and_odd_counts() {
        assert_eq!(median(vec![1.0, 3.0]), 2.0);
        assert_eq!(median(vec![1.0, 2.0, 9.0]), 2.0);
        assert_eq!(median(vec![]), 0.0);
    }

    /// Chapter markers separate authored content from bonus features.
    ///
    /// Regression test for a real misclassification: a 17-minute chapterless featurette
    /// sat beside a 104-minute 8-chapter film and a 52-minute 4-chapter episode. It
    /// cleared the 15-minute length threshold and was counted as content, which pushed a
    /// twelve-disc box set to 31 titles against a 30-episode season and made the whole
    /// set unsolvable.
    #[test]
    fn a_long_chapterless_title_is_an_extra_when_the_disc_uses_chapters() {
        let titles = vec![
            t("C7_t00.mkv", 17.2, 0),
            t("B1_t01.mkv", 103.7, 8),
            t("D1_t02.mkv", 51.5, 4),
        ];
        let a = analyse(&titles, AnalysisParams::default());
        let by = |n: &str| a.titles.iter().find(|x| x.name == n).unwrap();

        assert_eq!(by("C7_t00.mkv").role, TitleRole::Extra, "17 min, no chapters");
        assert_ne!(by("B1_t01.mkv").role, TitleRole::Extra);
        assert_ne!(by("D1_t02.mkv").role, TitleRole::Extra);
        assert_eq!(a.main_titles().count(), 2);
        assert!(
            by("C7_t00.mkv").why.contains("no chapters"),
            "the reason should name the evidence: {}",
            by("C7_t00.mkv").why
        );
    }

    /// Where nothing has chapters the signal says nothing, so length must decide alone —
    /// otherwise a disc authored without any chapter markers would lose every title.
    #[test]
    fn chapterless_discs_still_classify_on_length() {
        let titles = vec![t("a.mkv", 52.0, 0), t("b.mkv", 51.0, 0), t("c.mkv", 6.0, 0)];
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.main_titles().count(), 2, "the two long titles are content");
    }

    /// And a disc where everything has chapters is unaffected.
    #[test]
    fn discs_where_everything_has_chapters_are_unaffected() {
        let titles = vec![t("a.mkv", 52.0, 4), t("b.mkv", 51.0, 4)];
        let a = analyse(&titles, AnalysisParams::default());
        assert_eq!(a.main_titles().count(), 2);
    }

    /// Robot Chicken Season 1 disc 1, as ripped, read with a 10 minute content threshold.
    fn robot_chicken() -> Vec<TitleInput> {
        [
            ("C1_t01", 698.7, 0), ("C2_t02", 700.9, 0), ("C3_t03", 679.1, 0),
            ("C4_t04", 664.0, 0), ("C5_t05", 696.5, 0), ("D1_t06", 698.4, 0),
            ("D2_t07", 665.2, 0), ("D3_t08", 655.4, 0), ("D4_t09", 640.1, 0),
            ("D5_t10", 671.1, 0), ("E1_t00", 6769.3, 10), ("G1_t11", 1084.7, 11),
            ("G2_t12", 312.2, 0), ("I1_t13", 1144.2, 19), ("M1_t14", 837.8, 7),
            ("M4_t15", 303.0, 0),
        ]
        .iter()
        .map(|&(name, secs, chapters)| TitleInput {
            name: format!("{name}.mkv"),
            duration_secs: secs,
            chapters,
            display_aspect: None,
        })
        .collect()
    }

    fn ten_minutes() -> AnalysisParams {
        AnalysisParams {
            min_main_secs: 600.0,
            max_extra_secs: 600.0,
            ..AnalysisParams::default()
        }
    }

    /// Short episodes authored without chapters, beside extras that have them: the
    /// chapter rule runs the other way, or every episode is taken for an extra.
    #[test]
    fn chapterless_episodes_beside_chaptered_extras_are_the_episodes() {
        let a = analyse(&robot_chicken(), ten_minutes());
        assert_eq!(a.shape, DiscShape::Series);
        let mains: Vec<_> = a.main_titles().map(|t| t.name.as_str()).collect();
        assert_eq!(mains.len(), 10, "{mains:?}");
        assert!(mains.iter().all(|n| n.starts_with('C') || n.starts_with('D')), "{mains:?}");
        let by = |n: &str| a.titles.iter().find(|x| x.name == n).unwrap();
        assert!(by("E1_t00.mkv").why.contains("play-all"), "{}", by("E1_t00.mkv").why);
        assert_eq!(by("I1_t13.mkv").role, TitleRole::Extra);
        assert!(by("I1_t13.mkv").why.contains("authored as an extra"), "{}", by("I1_t13.mkv").why);
    }

    /// Unchanged at the default threshold: the episodes are under it, and the play-all
    /// is still found.
    #[test]
    fn short_episodes_are_extras_at_the_default_threshold() {
        let a = analyse(&robot_chicken(), AnalysisParams::default());
        let mains: Vec<_> = a.main_titles().map(|t| t.name.as_str()).collect();
        assert_eq!(mains, vec!["G1_t11.mkv", "I1_t13.mkv"]);
    }

    /// The chapter rule keeps its usual direction where the chapterless titles are not
    /// an episode set, or the chaptered ones are: chapterless featurettes beside a film,
    /// or beside chaptered episodes of one length.
    #[test]
    fn chapterless_featurettes_stay_extras() {
        let beside_a_film = vec![
            t("f1.mkv", 16.0, 0),
            t("f2.mkv", 17.0, 0),
            t("f3.mkv", 16.5, 0),
            t("film.mkv", 104.0, 24),
        ];
        let a = analyse(&beside_a_film, AnalysisParams::default());
        let mains: Vec<_> = a.main_titles().map(|t| t.name.as_str()).collect();
        assert_eq!(mains, vec!["film.mkv"]);

        let beside_episodes = vec![
            t("e1.mkv", 22.0, 4),
            t("e2.mkv", 22.5, 4),
            t("f1.mkv", 16.0, 0),
            t("f2.mkv", 17.0, 0),
            t("f3.mkv", 16.5, 0),
        ];
        let a = analyse(&beside_episodes, AnalysisParams::default());
        let mains: Vec<_> = a.main_titles().map(|t| t.name.as_str()).collect();
        assert_eq!(mains, vec!["e1.mkv", "e2.mkv"]);
    }

    /// Dialogue of `scenes` scenes of 60 words each, every word its own, so that each
    /// scene's phrases are found nowhere else.
    fn scenes(tag: &str, order: &[usize]) -> crate::transcript::Phrases {
        let text: Vec<String> = order
            .iter()
            .flat_map(|s| (0..60).map(move |w| format!("{tag}{s}x{w}")))
            .collect();
        crate::transcript::Phrases::from_text(&text.join(" "))
    }

    /// Super 8 DVD: a decoy playlist of 103 min beside the 112 min film, both with 18
    /// chapters, read as two episodes by structure. Its dialogue is the film's, in
    /// another order, so the disc is a film and the longest title is the feature.
    #[test]
    fn a_decoy_playlist_of_the_film_is_one_film_not_two_episodes() {
        let titles = vec![t("A17_t00.mkv", 103.4, 18), t("A1_t01.mkv", 111.8, 18), t("B2_t02.mkv", 16.4, 0)];
        let params = AnalysisParams::default();
        let a = analyse(&titles, params);
        assert_eq!(a.shape, DiscShape::Series);
        assert!(may_be_one_film(&a, params));

        let film: Vec<usize> = (0..10).collect();
        let decoy = [9, 3, 0, 7, 1, 8, 2, 6, 4];
        let dialogue = vec![
            ("A17_t00.mkv".to_string(), scenes("s", &decoy)),
            ("A1_t01.mkv".to_string(), scenes("s", &film)),
        ];
        let one = one_film(&a, params, &dialogue).expect("one film");
        assert_eq!(one.shape, DiscShape::Movie);
        assert_eq!(one.category, Some(MediaCategory::Movies));
        let mains: Vec<_> = one.main_titles().map(|t| (t.name.as_str(), t.role)).collect();
        assert_eq!(mains, vec![("A1_t01.mkv", TitleRole::Feature)]);
        let decoy = one.titles.iter().find(|t| t.name == "A17_t00.mkv").unwrap();
        assert_eq!(decoy.role, TitleRole::Extra);
        assert!(decoy.why.contains("A1_t01.mkv"), "{}", decoy.why);
    }

    /// Feature-length episodes of a series, ninety minutes each, speak different
    /// dialogue and stay episodes; so do they when one has nothing to read.
    #[test]
    fn feature_length_episodes_with_their_own_dialogue_stay_episodes() {
        let titles = vec![t("e1.mkv", 88.0, 8), t("e2.mkv", 89.0, 8), t("e3.mkv", 86.0, 8)];
        let params = AnalysisParams::default();
        let a = analyse(&titles, params);
        assert!(may_be_one_film(&a, params));
        let all: Vec<usize> = (0..6).collect();
        let dialogue = vec![
            ("e1.mkv".to_string(), scenes("a", &all)),
            ("e2.mkv".to_string(), scenes("b", &all)),
            ("e3.mkv".to_string(), scenes("c", &all)),
        ];
        assert!(one_film(&a, params, &dialogue).is_none());
        assert!(one_film(&a, params, &dialogue[..2]).is_none());

        // Episodes too short to be features are never read for it.
        let half_hours = vec![t("e1.mkv", 22.0, 4), t("e2.mkv", 22.5, 4)];
        assert!(!may_be_one_film(&analyse(&half_hours, params), params));
    }
}
