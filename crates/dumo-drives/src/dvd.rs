//! DVD-Video navigation: finding cells whose clock restarts without the disc saying so.
//!
//! A title on a DVD is a chain of cells. Where one cell's video does not carry on from
//! the last one's clock (each episode authored as its own VOB, say), the cell's entry in
//! the title set's IFO must set the STC discontinuity flag, telling the player to expect
//! the timestamps to jump. Some discs leave it off. A player resyncs and carries on;
//! MakeMKV fails the whole title at the first such cell ("Error while reading input"),
//! the same way on every drive and on a perfect image, because nothing is wrong with
//! the sectors. Only the flag is missing.
//!
//! This module reads an image and lists those cells, with proof: each one's first VOBU
//! starts at a different presentation time from where the previous cell's last VOBU
//! ended, which is read from the navigation packs themselves (kept in the clear on a
//! CSS-protected disc). It changes nothing. Setting the flag is the caller's business,
//! on a copy of the image.

use crate::iso9660::{self, DirEntry, SECTOR_SIZE};
use std::io::{self, Read, Seek, SeekFrom};

/// The STC discontinuity flag, in the first (category) byte of a cell playback entry.
pub const STC_DISCONTINUITY: u8 = 0x02;

/// A VTS IFO is a few hundred kilobytes; refuse anything that cannot be one.
const MAX_IFO_BYTES: u32 = 16 * 1024 * 1024;
/// The bytes a cell playback entry takes in a PGC.
const CELL_ENTRY: usize = 24;

/// A cell whose video restarts its clock with no STC discontinuity flag set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StcGap {
    /// The title set's IFO, such as `VTS_01_0.IFO`.
    pub ifo: String,
    /// The program chain, numbered from 1 as players and MakeMKV's logs do.
    pub pgc: u16,
    /// The cell within it, numbered from 1.
    pub cell: u16,
    /// Where the previous cell's last VOBU ends, in 90 kHz ticks.
    pub prev_end_ptm: u32,
    /// Where this cell's first VOBU starts, in 90 kHz ticks.
    pub start_ptm: u32,
    /// The cell's category byte as the disc has it.
    pub category: u8,
    /// Byte offsets into the image of that category byte: in the IFO, then in its
    /// backup (`.BUP`) when that holds the same entry.
    pub offsets: Vec<u64>,
}

impl StcGap {
    /// The category byte with the flag set.
    pub fn fixed(&self) -> u8 {
        self.category | STC_DISCONTINUITY
    }
}

/// The parts of a navigation pack's PCI that tell where its VOBU sits in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nav {
    /// The pack's own sector, relative to the start of the title VOBs.
    lbn: u32,
    start_ptm: u32,
    end_ptm: u32,
}

/// List the cells of every title set on a DVD-Video image that need the STC
/// discontinuity flag and lack it. Empty for an image that is not DVD-Video.
pub fn find_stc_gaps<R: Read + Seek>(r: &mut R) -> io::Result<Vec<StcGap>> {
    let Some(vol) = iso9660::read_volume(r)? else {
        return Ok(Vec::new());
    };
    let root = iso9660::read_dir(r, vol.root_extent, vol.root_size)?;
    let Some(video_ts) = root
        .iter()
        .find(|e| e.is_dir && e.name.eq_ignore_ascii_case("VIDEO_TS"))
    else {
        return Ok(Vec::new());
    };
    let files = iso9660::read_dir(r, video_ts.extent_lba, video_ts.size)?;
    let find = |name: &str| files.iter().find(|e| e.name.eq_ignore_ascii_case(name));

    let mut ifos: Vec<&DirEntry> = files
        .iter()
        .filter(|e| {
            let n = e.name.to_ascii_uppercase();
            n.starts_with("VTS_") && n.ends_with("_0.IFO")
        })
        .collect();
    ifos.sort_by(|a, b| a.name.cmp(&b.name));

    let mut gaps = Vec::new();
    for entry in ifos {
        let ifo = iso9660::read_small_file(r, entry, MAX_IFO_BYTES)?;
        let ifo_lba = u64::from(entry.extent_lba);
        let backup = match find(&entry.name.replace(".IFO", ".BUP").replace(".ifo", ".bup")) {
            Some(b) => Some((u64::from(b.extent_lba), iso9660::read_small_file(r, b, MAX_IFO_BYTES)?)),
            None => None,
        };
        let found = ifo_gaps(&ifo, |sector| {
            let mut buf = vec![0u8; SECTOR_SIZE as usize];
            r.seek(SeekFrom::Start((ifo_lba + sector) * SECTOR_SIZE)).ok()?;
            r.read_exact(&mut buf).ok()?;
            parse_nav(&buf)
        });
        for g in found {
            let mut offsets = vec![ifo_lba * SECTOR_SIZE + g.at as u64];
            // The backup is only patched where it says what the IFO says; one that
            // differs is not a copy of this table and is left as it is.
            if let Some((bup_lba, bup)) = &backup {
                if bup.get(g.at..g.at + CELL_ENTRY) == ifo.get(g.at..g.at + CELL_ENTRY) {
                    offsets.push(bup_lba * SECTOR_SIZE + g.at as u64);
                }
            }
            gaps.push(StcGap {
                ifo: entry.name.clone(),
                pgc: g.pgc,
                cell: g.cell,
                prev_end_ptm: g.prev_end_ptm,
                start_ptm: g.start_ptm,
                category: ifo[g.at],
                offsets,
            });
        }
    }
    Ok(gaps)
}

/// A gap found in one IFO, `at` being the category byte's offset within it.
#[derive(Debug, PartialEq, Eq)]
struct IfoGap {
    pgc: u16,
    cell: u16,
    prev_end_ptm: u32,
    start_ptm: u32,
    at: usize,
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The gaps in one title set's IFO. `nav` reads the navigation pack at a sector counted
/// from the start of the IFO, which is how the IFO places its title VOBs.
fn ifo_gaps(ifo: &[u8], mut nav: impl FnMut(u64) -> Option<Nav>) -> Vec<IfoGap> {
    let mut gaps = Vec::new();
    if ifo.get(..12) != Some(b"DVDVIDEO-VTS") {
        return gaps;
    }
    let (Some(vobs), Some(pgcit_sector)) = (be32(ifo, 0xC4), be32(ifo, 0xCC)) else {
        return gaps;
    };
    let pgcit = pgcit_sector as usize * SECTOR_SIZE as usize;
    let Some(pgcs) = be16(ifo, pgcit) else {
        return gaps;
    };
    for p in 0..pgcs {
        let Some(rel) = be32(ifo, pgcit + 8 + p * 8 + 4) else { break };
        let pgc = pgcit + rel as usize;
        let (Some(&cells), Some(table)) = (ifo.get(pgc + 3), be16(ifo, pgc + 0xE8)) else {
            continue;
        };
        if table == 0 {
            continue;
        }
        let table = pgc + table;
        for c in 1..cells as usize {
            let (prev, this) = (table + (c - 1) * CELL_ENTRY, table + c * CELL_ENTRY);
            let Some(entry) = ifo.get(this..this + CELL_ENTRY) else { break };
            let category = entry[0];
            // Angle blocks interleave several cells' video; their clocks are the
            // authoring tool's business and are left alone.
            if category & STC_DISCONTINUITY != 0 || category >> 6 != 0 {
                continue;
            }
            let (Some(prev_last), Some(first)) = (be32(ifo, prev + 16), be32(ifo, this + 8)) else {
                continue;
            };
            let read = |nav: &mut dyn FnMut(u64) -> Option<Nav>, s: u32| {
                nav(u64::from(vobs) + u64::from(s)).filter(|n| n.lbn == s)
            };
            // A cell whose packs cannot be read is not claimed either way: the flag is
            // only ever set on proof that the clock jumps.
            let (Some(end), Some(start)) = (read(&mut nav, prev_last), read(&mut nav, first)) else {
                continue;
            };
            if end.end_ptm != start.start_ptm {
                gaps.push(IfoGap {
                    pgc: p as u16 + 1,
                    cell: c as u16 + 1,
                    prev_end_ptm: end.end_ptm,
                    start_ptm: start.start_ptm,
                    at: this,
                });
            }
        }
    }
    gaps
}

/// Read the PCI of a navigation pack: an MPEG-2 pack header, a system header, then the
/// PCI in private stream 2 (substream 0).
fn parse_nav(sector: &[u8]) -> Option<Nav> {
    if sector.get(..4)? != [0, 0, 1, 0xBA] {
        return None;
    }
    let sys = 14 + (*sector.get(13)? & 7) as usize;
    if sector.get(sys..sys + 4)? != [0, 0, 1, 0xBB] {
        return None;
    }
    let pci = sys + 6 + be16(sector, sys + 4)?;
    if sector.get(pci..pci + 4)? != [0, 0, 1, 0xBF] || *sector.get(pci + 6)? != 0 {
        return None;
    }
    let gi = pci + 7;
    Some(Nav {
        lbn: be32(sector, gi)?,
        start_ptm: be32(sector, gi + 0x0C)?,
        end_ptm: be32(sector, gi + 0x10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A navigation pack for the VOBU at `lbn`, spanning `start`..`end`.
    fn nav_sector(lbn: u32, start: u32, end: u32) -> Vec<u8> {
        let mut s = vec![0u8; SECTOR_SIZE as usize];
        s[..4].copy_from_slice(&[0, 0, 1, 0xBA]);
        s[13] = 0xF8; // no stuffing
        s[14..18].copy_from_slice(&[0, 0, 1, 0xBB]);
        s[18..20].copy_from_slice(&18u16.to_be_bytes());
        s[38..42].copy_from_slice(&[0, 0, 1, 0xBF]);
        s[42..44].copy_from_slice(&980u16.to_be_bytes());
        s[44] = 0;
        s[45..49].copy_from_slice(&lbn.to_be_bytes());
        s[57..61].copy_from_slice(&start.to_be_bytes());
        s[61..65].copy_from_slice(&end.to_be_bytes());
        s
    }

    /// A VTS IFO with one PGC of the given cells: (category, first sector, last VOBU).
    fn ifo(cells: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut b = vec![0u8; 3 * SECTOR_SIZE as usize];
        b[..12].copy_from_slice(b"DVDVIDEO-VTS");
        b[0xC4..0xC8].copy_from_slice(&100u32.to_be_bytes()); // title VOBs at sector 100
        b[0xCC..0xD0].copy_from_slice(&1u32.to_be_bytes()); // PGC table at sector 1
        let pgcit = SECTOR_SIZE as usize;
        b[pgcit..pgcit + 2].copy_from_slice(&1u16.to_be_bytes());
        b[pgcit + 12..pgcit + 16].copy_from_slice(&16u32.to_be_bytes());
        let pgc = pgcit + 16;
        b[pgc + 3] = cells.len() as u8;
        b[pgc + 0xE8..pgc + 0xEA].copy_from_slice(&0x100u16.to_be_bytes());
        for (i, (cat, first, last)) in cells.iter().enumerate() {
            let e = pgc + 0x100 + i * CELL_ENTRY;
            b[e] = *cat;
            b[e + 8..e + 12].copy_from_slice(&first.to_be_bytes());
            b[e + 16..e + 20].copy_from_slice(&last.to_be_bytes());
        }
        b
    }

    /// Navigation packs by sector from the IFO: each VOBU as (lbn, start, end).
    fn navs(vobus: &[(u32, u32, u32)]) -> impl FnMut(u64) -> Option<Nav> + '_ {
        move |sector| {
            vobus
                .iter()
                .find(|v| u64::from(v.0) + 100 == sector)
                .and_then(|v| parse_nav(&nav_sector(v.0, v.1, v.2)))
        }
    }

    #[test]
    fn a_navigation_pack_gives_its_vobu_times() {
        let n = parse_nav(&nav_sector(4242, 90_000, 135_000)).unwrap();
        assert_eq!(n, Nav { lbn: 4242, start_ptm: 90_000, end_ptm: 135_000 });
        assert_eq!(parse_nav(&[0u8; 2048]), None);
    }

    #[test]
    fn a_cell_whose_clock_restarts_unflagged_is_a_gap() {
        // Cell 2 carries on from cell 1; cell 3 starts its own clock again.
        let ifo = ifo(&[(0, 0, 10), (0, 20, 30), (0, 40, 50)]);
        let vobus = [(10, 1_000, 2_000), (20, 2_000, 3_000), (30, 3_000, 4_000), (40, 180, 900)];
        let gaps = ifo_gaps(&ifo, navs(&vobus));
        assert_eq!(gaps.len(), 1);
        assert_eq!((gaps[0].pgc, gaps[0].cell), (1, 3));
        assert_eq!((gaps[0].prev_end_ptm, gaps[0].start_ptm), (4_000, 180));
        assert_eq!(gaps[0].at, SECTOR_SIZE as usize + 16 + 0x100 + 2 * CELL_ENTRY);
    }

    #[test]
    fn a_flagged_restart_is_no_gap() {
        let ifo = ifo(&[(0, 0, 10), (STC_DISCONTINUITY, 40, 50)]);
        let vobus = [(10, 1_000, 2_000), (40, 180, 900)];
        assert!(ifo_gaps(&ifo, navs(&vobus)).is_empty());
    }

    #[test]
    fn a_cell_whose_packs_cannot_be_read_is_not_claimed() {
        let ifo = ifo(&[(0, 0, 10), (0, 40, 50)]);
        // No pack at sector 40, and one at 10 that names the wrong sector.
        assert!(ifo_gaps(&ifo, navs(&[(10, 1_000, 2_000)])).is_empty());
        assert!(ifo_gaps(&ifo, navs(&[(11, 1_000, 2_000), (40, 180, 900)])).is_empty());
    }

    #[test]
    fn an_angle_block_is_left_alone() {
        let ifo = ifo(&[(0, 0, 10), (0x50, 40, 50)]);
        let vobus = [(10, 1_000, 2_000), (40, 180, 900)];
        assert!(ifo_gaps(&ifo, navs(&vobus)).is_empty());
    }

    #[test]
    fn what_is_not_a_title_set_ifo_has_no_gaps() {
        let mut b = ifo(&[(0, 0, 10), (0, 40, 50)]);
        b[..12].copy_from_slice(b"DVDVIDEO-VMG");
        assert!(ifo_gaps(&b, navs(&[(10, 1, 2), (40, 9, 10)])).is_empty());
    }
}
