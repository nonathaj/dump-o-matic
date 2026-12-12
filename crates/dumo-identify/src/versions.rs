//! Choosing among several titles that are the same episode.
//!
//! A Blu-ray often carries an episode more than once: the same playlist twice, a version
//! with commentary tracks, an extended cut in standard definition. Placing titles by
//! their dialogue finds every one of them at the same episode; this decides which to
//! keep, and whether two of them are not versions at all but the two halves of a
//! two-part episode that the listing counts as one.

use crate::transcript::{Phrases, MIN_SAME_SHARE};

/// What is known of one title that is a candidate for an episode.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub name: String,
    /// Height of the tallest video stream, in lines.
    pub height: u32,
    pub audio_tracks: usize,
    pub duration_secs: f64,
}

/// A title shorter than this share of the episode's running time is a piece of it, not a
/// version of it.
const MIN_VERSION_SHARE: f64 = 0.5;

/// The one to keep, by position: the sharpest picture, then the fewest audio tracks — a
/// version carrying commentaries has more — then the running time closest to
/// `target_secs`, then the first on the disc.
///
/// Titles under half the episode's length — `target_secs`, or the longest candidate's
/// when that is unknown — are not versions but clips of it, such as a scene with its
/// original cast, and are passed over while any title of the full length is there. A
/// clip carries one audio track where the episode carries a dozen languages, so it
/// would otherwise win on audio tracks.
pub fn keep(candidates: &[Candidate], target_secs: Option<f64>) -> Option<usize> {
    let off = |c: &Candidate| target_secs.map(|t| (c.duration_secs - t).abs()).unwrap_or(0.0);
    let full = target_secs
        .or_else(|| candidates.iter().map(|c| c.duration_secs).reduce(f64::max))
        .unwrap_or(0.0);
    let whole = |c: &Candidate| c.duration_secs >= full * MIN_VERSION_SHARE;
    let any_whole = candidates.iter().any(whole);
    (0..candidates.len()).filter(|&i| !any_whole || whole(&candidates[i])).min_by(|&a, &b| {
        let (ca, cb) = (&candidates[a], &candidates[b]);
        cb.height
            .cmp(&ca.height)
            .then(ca.audio_tracks.cmp(&cb.audio_tracks))
            .then(off(ca).total_cmp(&off(cb)))
            .then(a.cmp(&b))
    })
}

/// A title shorter than this share of the episode's running time is a clip of it — a
/// scene, deleted scenes — and is not placed at it even when its dialogue is the
/// episode's. A third leaves room for a title that is one half of an episode the
/// listing counts as one of double length.
const MIN_PLACED_SHARE: f64 = 1.0 / 3.0;

/// Whether a title is too short to be the episode its dialogue matches, given the
/// episode's running time. An unknown running time decides nothing.
pub fn is_clip(duration_secs: f64, runtime_secs: Option<f64>) -> bool {
    runtime_secs.map_or(false, |r| duration_secs < r * MIN_PLACED_SHARE)
}

/// Which part of an episode a title holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    Whole,
    /// One half of a two-part episode, 1 or 2.
    Part(u8),
}

/// How far ahead of the other half a title's overlap with one half has to be for
/// `piece_of_separate` to call it that half.
const SEPARATE_MARGIN: f64 = 0.15;

/// Whether a title is the whole episode or one half of it, where the two halves come from
/// two references that are separate episodes at the subtitle site.
///
/// `piece` can say a title is one half only when the other half's overlap is a third of
/// it or less, which holds for the two halves of a single subtitle, cut in the middle.
/// Two subtitles of a two-parter's parts can overlap one another, because one of them may
/// hold more than its own part; a title that is the second half then overlaps both. So
/// the half it overlaps clearly more is the one it is, and one that overlaps both about
/// equally is the whole episode.
pub fn piece_of_separate(title: &Phrases, first: &Phrases, second: &Phrases) -> Piece {
    let (a, b) = (title.shared(first), title.shared(second));
    if a >= MIN_SAME_SHARE && a >= b + SEPARATE_MARGIN {
        Piece::Part(1)
    } else if b >= MIN_SAME_SHARE && b >= a + SEPARATE_MARGIN {
        Piece::Part(2)
    } else {
        Piece::Whole
    }
}

/// Whether a title is the whole episode or one half of it, from its dialogue against the
/// two halves of the episode's reference subtitle.
///
/// A title holding the whole episode shares a great deal with both halves. One holding
/// half shares with that half and hardly anything with the other: what the two halves
/// have in common is stock phrases, the same floor any two episodes share.
pub fn piece(title: &Phrases, first_half: &Phrases, second_half: &Phrases) -> Piece {
    let (a, b) = (title.shared(first_half), title.shared(second_half));
    let one_sided = |hit: f64, miss: f64| hit >= MIN_SAME_SHARE && miss * 3.0 < hit;
    if one_sided(a, b) {
        Piece::Part(1)
    } else if one_sided(b, a) {
        Piece::Part(2)
    } else {
        Piece::Whole
    }
}

/// Split SRT text into the cues starting in the first half of its running time and the
/// rest, each still SRT.
///
/// The midpoint is half the start of the last cue, which is as close to half the episode
/// as the subtitle says.
pub fn split_srt(srt: &str) -> (String, String) {
    let blocks: Vec<&str> = srt
        .split("\n\n")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    let start = |b: &str| -> Option<f64> {
        let line = b.lines().find(|l| l.contains("-->"))?;
        let t = line.split("-->").next()?.trim().replace(',', ".");
        let mut parts = t.split(':');
        let h: f64 = parts.next()?.parse().ok()?;
        let m: f64 = parts.next()?.parse().ok()?;
        let s: f64 = parts.next()?.parse().ok()?;
        Some(h * 3600.0 + m * 60.0 + s)
    };
    let last = blocks.iter().filter_map(|b| start(b)).fold(0.0, f64::max);
    let mid = last / 2.0;
    let (mut first, mut second) = (String::new(), String::new());
    for b in blocks {
        let half = if start(b).map(|s| s < mid).unwrap_or(false) {
            &mut first
        } else {
            &mut second
        };
        half.push_str(b);
        half.push_str("\n\n");
    }
    (first, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, height: u32, audio: usize, secs: f64) -> Candidate {
        Candidate {
            name: name.into(),
            height,
            audio_tracks: audio,
            duration_secs: secs,
        }
    }

    #[test]
    fn keeps_the_hd_broadcast_cut_over_extended_and_commentary_versions() {
        // Friends S07E13 on Blu-ray: broadcast HD twice, an SD extended cut with and
        // without commentaries.
        let titles = [
            c("t12", 1080, 1, 1319.0),
            c("t16", 480, 2, 1677.0),
            c("t20", 480, 4, 1677.0),
            c("t27", 1080, 1, 1319.0),
        ];
        assert_eq!(keep(&titles, Some(1320.0)), Some(0));
        // Commentary versions in HD lose to the one without.
        let titles = [c("t14", 1080, 2, 1387.0), c("t07", 1080, 1, 1387.0)];
        assert_eq!(keep(&titles, None), Some(1));
        assert_eq!(keep(&[], None), None);
    }

    #[test]
    fn a_clip_is_not_the_episode_but_a_half_of_a_double_episode_is() {
        // TNG S04E12's deleted scenes: 6.5 minutes of a 46-minute episode.
        assert!(is_clip(394.0, Some(2760.0)));
        // One half of a two-parter TMDB lists as a single 92-minute episode.
        assert!(!is_clip(2765.0, Some(5520.0)));
        assert!(!is_clip(2765.0, Some(2760.0)));
        assert!(!is_clip(394.0, None));
    }

    #[test]
    fn passes_over_a_clip_of_the_episode_for_the_episode() {
        // TNG S03E22 on Blu-ray: a five-minute scene with the original guest cast, one
        // audio track, and the episode in a dozen languages.
        let titles = [c("t00", 1080, 1, 307.0), c("t04", 1080, 6, 2765.0)];
        assert_eq!(keep(&titles, Some(2760.0)), Some(1));
        // With no running time listed, the longest title stands for the episode.
        assert_eq!(keep(&titles, None), Some(1));
        // A title that is all there is, however short, is still kept.
        assert_eq!(keep(&titles[..1], Some(2760.0)), Some(0));
    }

    fn words(seed: u64, n: usize) -> String {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                format!("w{}", (x >> 40) % 400)
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Friends S06E15 on OpenSubtitles: the reference for the first part holds more than
    /// its own part, so the second part overlaps it too (71%), and its own reference more
    /// (92%). `piece` would call that second part a whole episode.
    #[test]
    fn a_second_half_that_overlaps_a_roomy_first_reference_is_still_the_second_half() {
        let (one, two) = (words(1, 2000), words(2, 2000));
        // The "first part" reference runs on into most of the second part.
        let roomy_first = Phrases::from_text(&format!(
            "{one} {}",
            two.split(' ').take(1500).collect::<Vec<_>>().join(" ")
        ));
        let second = Phrases::from_text(&two);
        let part_one = Phrases::from_text(&one);
        let part_two = Phrases::from_text(&two);
        assert_eq!(piece(&part_two, &roomy_first, &second), Piece::Whole, "the case that failed");
        assert_eq!(piece_of_separate(&part_one, &roomy_first, &second), Piece::Part(1));
        assert_eq!(piece_of_separate(&part_two, &roomy_first, &second), Piece::Part(2));
        let whole = Phrases::from_text(&format!("{one} {two}"));
        assert_eq!(piece_of_separate(&whole, &roomy_first, &second), Piece::Whole);
    }

    #[test]
    fn tells_the_halves_of_a_two_parter_from_the_whole() {
        let (one, two) = (words(1, 2000), words(2, 2000));
        let (h1, h2) = (Phrases::from_text(&one), Phrases::from_text(&two));
        assert_eq!(piece(&Phrases::from_text(&one), &h1, &h2), Piece::Part(1));
        assert_eq!(piece(&Phrases::from_text(&two), &h1, &h2), Piece::Part(2));
        let whole = Phrases::from_text(&format!("{one} {two}"));
        assert_eq!(piece(&whole, &h1, &h2), Piece::Whole);
    }

    #[test]
    fn splits_a_subtitle_at_half_its_running_time() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nfirst\n\n\
                   2\n00:10:00,000 --> 00:10:02,000\nmiddle\n\n\
                   3\n00:20:00,000 --> 00:20:02,000\nlast\n";
        let (a, b) = split_srt(srt);
        assert!(a.contains("first") && !a.contains("middle"));
        assert!(b.contains("middle") && b.contains("last"));
    }
}
