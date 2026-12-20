# dump-o-matic

A staged, conservative media backup pipeline: probe a disc, rip it to staging, identify
what it actually is with a confidence level, organize it to your naming conventions, and
migrate it to permanent storage — without ever risking data loss.

Supports movies/TV, audio CDs, game discs (PS1/PS2 and friends), and games stored on a
console's own USB drive. See [PLAN.md](PLAN.md) for the full design, the survey of existing
tools, and the roadmap.

> **Status: early, but working.** The full pipeline runs end to end for **game discs**,
> **video discs** and **audio CDs**: probe → rip → identify → (repack) → migrate,
> including verified transfer to a network share. Nothing in this repository ever writes
> to a disc.

## Pipeline

| Stage | Command | Games | Video | Audio CD |
|---|---|---|---|---|
| 0. Adopt existing files | `adopt` | ✅ | — | ✗ |
| 1. Probe | `probe` | ✅ | ✅ | ✅ |
| 2. Rip to staging | `rip` | ✅ redumper | ✅ MakeMKV | ✅ redumper |
| 3. Identify | `identify` | ✅ Redump datfiles | ✅ TMDB, runtimes + dialogue | ✅ MusicBrainz + AccurateRip |
| 3b. Re-package | `repack` | ✅ CHD | — | — (MP3s are encoded at identify) |
| 4. Migrate | `migrate` | ✅ | ✅ | ✅ |
| Re-verify | `verify` | ✅ | ✅ | ✅ |

Games and audio CDs are identified exactly — a Redump hash, or a MusicBrainz disc ID
(a hash of the disc's table of contents) carried by exactly one release — so `--apply`
files them, and `run` does so unattended. Video identification is always inference from
runtimes and dialogue: `identify --apply --accept-inferred` files it once you have read
the proposal, and `run` never will.

### Audio CDs

Ripped by redumper, which corrects the drive's read offset and checks C2 errors, to a
lossless per-track `.bin`/`.cue` that stays in the job directory as the archival record.
Set `drives.read_offset` to your drive's value from
[AccurateRip's list](http://www.accuraterip.com/driveoffsets.htm) if redumper does not
know the drive — a pure audio CD has no data track to measure it from.

`identify` looks the disc ID up in MusicBrainz and checks every track against
AccurateRip; a track that matches no other submitter's rip stops filing. A pressing can
hold the same audio a few samples from where other plants put it, and then no track
matches at all; the offset between them is found from AccurateRip's per-track frame-450
checksums, and the rip passes if every track matches at it, which the preview reports as
`accurate (180) at +6`. The files are made from the rip as read. A damaged disc can
misread different tracks on different reads: rip it again, and `--take-track 3=<job>`
reads track 3 from the other rip, which must have the same table of contents, so each
track comes from a read that matched. Where no read of a track matches,
`--accept-inaccurate` files it as read, tagged `ACCURATERIP` = `unverified: ...` so it
can be found and replaced later; `run` never passes it. If several
releases share the disc ID, it lists them and files nothing until you pick one with
`--release <id>`. A disc MusicBrainz has no ID for, whose release it does have, can be
named the same way: the release's medium is chosen by its tracks (the same number, each
within five seconds of the disc's), and since track lengths suggest a pressing rather than
prove it, that is filed only with `--apply --accept-inferred`. With `--apply`, each track is encoded with LAME `-V 2` and tagged as
MusicBrainz Picard would (ID3v2.4, MusicBrainz IDs, artist names translated to English,
titles in their own script). An artist credited in Latin script keeps the credit unless
MusicBrainz marks an English alias primary, and a legal name is never used, so Beck stays
Beck rather than Beck David Hansen:

```
music/Hiroyuki Sawano - 2014 - アルドノア・ゼロ オリジナル・サウンドトラック/
  1-01 - Hiroyuki Sawano - No differences.mp3
```

### Storage devices

A console's USB drive is a filesystem rather than a disc, so it has its own front half of
the pipeline. The back half is shared: `pull` produces an ordinary job, and `identify`,
`migrate`, `verify` and `clean` then treat it like any other.

| Stage | Command | Counterpart |
|---|---|---|
| List attached devices | `devices` | `drives` |
| See what is on one | `catalog` | `probe` |
| Extract one title to staging | `pull` | `rip` |

```console
$ dump-o-matic catalog /dev/sdd
/dev/sdd — Xbox 360 content storage
  medium: FAT32, OEM name "XBOX360"

  title id  name                       kind              on device     as iso  discs
  534507D4  Chromehounds               Games on Demand     3.79 GB    3.77 GB  -
  545407E0  Prey                       Games on Demand     4.58 GB    4.56 GB  -
  ...
  8 of 9 item(s) can be pulled off as game images.

$ dump-o-matic pull /dev/sdd --title 545407E0
```

`pull --format iso` (the default) writes a single image that ordinary tools and emulators
read; `--format package` copies the package exactly as the console wrote it, so its hash
tree travels with it and it stays verifiable indefinitely; `--format both` writes each.

The device is opened read-only and its FAT32 volume is parsed in-process rather than
mounted, so the kernel never gets the chance to update a dirty bit on media being
preserved. Reading a block device needs `disk` group membership — or mount it read-only and
pass the mount directory, which works anywhere a device node does.

The format, how it was decoded, and exactly what the resulting files are and are not is in
[docs/xbox360-storage.md](docs/xbox360-storage.md).

### How identification decides

Game discs are matched by hash against Redump datfiles, and **only an exact match is ever
filed unattended**. A multi-file CD set is not filed until every file in its datfile entry
is accounted for, which includes rebuilding the `.cue` into Redump's canonical form and
checking it byte-for-byte.

Video has no hash to match, so it is inference and is reported as such — it always needs
confirming, however strong the evidence. Episodes are scored on runtime *and* on subtitle
dialogue compared against episode synopses, weighted by how informative each word is
across that season rather than against any hardcoded stopword list. Discs of a box set are
solved jointly, since the discs of a season hold consecutive non-overlapping runs of
episodes, which frequently decides cases that runtimes alone cannot.

A disc's titles are rarely in episode order — Scott Pilgrim Takes Off's disc holds its
eight episodes as 5, 4, 8, 7, 2, 3, 6, 1 — so disc order decides nothing it does not have
to. A disc is matched to a run of episodes by pairing titles with episodes by best fit,
and then each title is assigned its episode within that run on what it says: its title
card first, then the words that set it apart from the disc's *other* titles (a monster
named in one episode, not a character named in all of them), then runtime. Disc order
only breaks a tie nothing else can, and parts of a multi-part story keep it. Every title
not in disc order is listed with the reason it was placed where it is, and a title whose
placement is doubtful — its dialogue barely singles out its episode, or another title
would fit about as well — is named and keeps the match `weak`. Dialogue is not proof: on
that Scott Pilgrim disc it placed six titles of eight, against none in disc order.

Which audio and subtitle languages a filed video keeps is `[video] languages`, with
`[video.keep_languages]` naming shows or films that keep more:

```toml
[video]
languages = ["eng"]

[video.keep_languages]
"Frieren: Beyond Journey's End" = ["eng", "jpn"]
```

MakeMKV itself has to keep every track for this to work — add
`app_DefaultSelectionString = "+sel:all,-sel:mvcvideo"` to its `settings.conf` — since its
default drops audio in other languages before anything here sees it. Filing then remuxes
each title with mkvmerge, without re-encoding, keeping the wanted tracks; a title with no
track of a kind in a wanted language keeps all of that kind, so nothing is filed silent,
and a track that does not say its language is kept. The rip stays in the job until
`clean` has re-hashed the trimmed copy at the destination, since it alone holds what was
dropped. With no `[video]` section, every track is kept, as before.

A disc with a weak spot can lose a title at the scan: MakeMKV leaves out a title whose
navigation it cannot read, and whether a marginal read succeeds varies from one try to
the next. So when the scan meets a read error or skips a title for navigation, `rip`
scans again, up to three times in all, and keeps whichever scan found the most titles.
If every scan was troubled, it says so, since a title may still be missing.

When a rip completes cleanly, `rip` (and `run`) open the tray so the next disc can go in.
A rip that failed, and a `--dry-run`, leave the disc where it is; `--no-eject` leaves it
in after a clean rip too.

For working through a box set, `dump-o-matic watch` waits for a disc, rips it as
`rip --yes` would, opens the tray, and waits for the next, until stopped with Ctrl-C. A
disc already in the drive when it starts is ripped. It only rips; identify and file the
rips as usual. A disc whose rip failed stays in the drive and is not tried again until it
is taken out and put back, so a bad disc cannot loop. Only one rip at a time may use a
drive: a second `rip` of a drive already being ripped, by hand or by a watch, refuses to
start.

MakeMKV gives up on a whole title at the first thing it cannot get through, so one
scratch can cost every episode in a play-all. When it fails a title from the drive,
`rip` (and so `watch` and `run`) images the disc with GNU ddrescue
(`sudo apt install gddrescue`) and rips from the image what the drive did not give:

1. ddrescue reads every sector that reads, skipping past the ones that do not, then goes
   back over those with two retries. Its map of what was read is kept with the image.
2. On a DVD, the image's navigation is checked. Some discs leave the STC discontinuity
   flag off a cell whose video restarts its clock, as when each episode of a play-all
   was authored on its own. Players cope; MakeMKV fails the title at that cell, on every
   drive and on a perfect image, because nothing is wrong with the sectors. A cell is
   only counted when its own navigation packs show the clock jump (where the cell
   before it ends and where it picks up are both read from the image). The flag is set
   on those cells in the IFO and its backup, **on a copy of the image**; the image stays
   as ddrescue read it. The copy is read back to confirm that no such cell remains.
3. MakeMKV scans the image and rips the titles still to come. Titles the drive already
   gave are kept and not ripped again.

Room is needed for the image and its copy (twice the disc) on top of the titles, and the
rip refuses to start imaging without it. Both images stay in the job, under `image/`,
until `clean <job> --discard-unfiled`, which treats them like any other unfiled content.
The job records what was unread and each change made to the copy, and `identify`
repeats a warning when part of the disc never read: those parts are zeros in the image,
so a title across them glitches there instead of failing. Watch it before filing it.
`--no-rescue` stops at the drive's failure instead.

An image made by hand is ripped with `rip --image`, and a DVD image there gets the same
check and corrected copy (in the job; the image given is never changed or cleaned up).
With ddrescue's map beside it under the same name, what was unread is reported too:

```sh
ddrescue -b 2048 -n /dev/sr0 disc.iso disc.map      # everything that reads easily
ddrescue -b 2048 -r 3 /dev/sr0 disc.iso disc.map    # then retry the bad patches
dump-o-matic rip --image disc.iso
```

Dialogue comes from a title's text subtitle track where it has one — on a DVD,
MakeMKV turns the closed captions into one. A Blu-ray's subtitles are pictures instead,
so when there is no text track, the first non-forced PGS track is decoded and read with
Tesseract (`sudo apt install tesseract-ocr`). That costs time, so it only happens when
no text exists; without Tesseract such a title simply has no dialogue to score, and
`identify` says why. On a measured Blu-ray of eight 25-minute episodes, reading them all
took 29 seconds, with near-perfect text. A DVD without closed captions is read the same
way from its VobSub pictures, which `mkvextract` pulls out and the disc's palette in the
track colours: Marvel's The Punisher on DVD has no text track at all, and one 55-minute
episode read in 7 seconds, clean enough for reference subtitles to confirm all four
episodes of a disc at 93–94% of their phrases.

Many series caption their episode's title card — `"Episode 5: Phantoms of the Dead"` —
which names the episode outright. A title's earliest such card, where the words after
the number are an episode's name in that season, is taken as its own; a later one is
usually the next episode's preview. When runtimes tie, the cards decide which episodes a
disc holds before the synopsis comparison or the disc number does, and a card holds its
title to its episode when titles are placed — so a card alone can move a holiday episode
authored out of order. A card naming a different episode than the one proposed keeps the match `weak` and
says which title; a card on every title, each agreeing, makes it `strong`. That is still
inference, so it is still confirmed by hand.

Some series caption no card of their own but close with a preview that says what comes
next — Attack on Titan's narrator ends each episode with `Next episode: "Children."`. A
title without a card of its own is placed just before the episode its preview names.

A disc with no subtitles at all can still show its cards on screen: each Danny Phantom
episode opens on a poster reading "Danny Phantom starring in … Parental Bonding", and
its DVDs hold the episodes out of broadcast order with nothing else to tell them apart.
When two or more titles have no subtitles, their first eight minutes are read by OCR,
a frame a second (Tesseract, as for Blu-ray subtitles), and the words are looked for
among the season's episode names. A name counts as read only when every word of it is,
each in at least two frames (a letter misread or lost at an edge is allowed), and no
other name is read as fully; words read on every title are the series' own logo and
credits and are left out first. Part of a name is not enough: a card carries a tagline
too, and "Teacher of the Year" says "A lesson in fear!", half of "Life Lessons". A card
read this way is used like a captioned one. Poster lettering defeats OCR more often than
not — on Danny Phantom it reads about one card in five — and the rest are missed rather
than guessed. For those, a contact sheet of each title's opening minutes is written to
`cards/` in the job directory, a frame every ten seconds with its time, so a card can be
read by eye and the title placed with `--assign`.

A disc is matched against the episodes not yet filed: ones already on a TV destination
(found by the `SxxEyy` in their names) are left out of the season first, and the disc
number is then not used, since "disc 2" is simply the next one. A title whose subtitles
open with `Commentary by …` is an audio commentary and is set aside, not counted as an
episode, though it names the episode it talks over.

The consecutive runs are an assumption too, and a set authored in broadcast order breaks
it: one season put a Christmas episode, which TMDB numbers 31st, in the middle of disc 2.
So solving a set, a title may be placed in another disc's run of episodes, but only on
real evidence — a title card, or dialogue that clearly fits — and that caps the result at
`weak` so a person reviews it.

A disc whose volume label says it is a bonus disc (`BONUS`, `EXTRAS`, `SPECIALS`, …) is
matched against the series' specials (TMDB season 0) instead, one title at a time and in
any order, since bonus discs follow no episode order. Only specials with a synopsis are
candidates, and a title is proposed only when its dialogue fits one special clearly
better than any other whose runtime is plausible; the rest are listed with their closest
candidate and stay in the job directory. A pairing you have confirmed yourself can be
filed with `--assign B3_t01.mkv=S00E14`, and is recorded as assigned by hand.
`identify --specials` does the same for any job, whatever its label. `--assign` works for episodes
too (`B3_t01.mkv=S02E04`); a title holding several in a row, such as a miniseries whose
acts the disc does not separate, takes the run (`D1_t00.mkv=S01E01-E03`) and is filed as one
file, `S01E01-E03`, the form Plex reads as several episodes. Episodes assigned by hand
make the disc a series whatever its shape: a burned DVD of five episodes as one long
title looks like a film, and is matched as one only without `--assign`. To file such a
title as separate episodes instead, cut it at its chapters first with `split` and assign
the pieces in the new job. A two-part episode TMDB lists as one,
which a disc holds as two titles, takes `B1_t04.mkv=S02E04pt1` and `B1_t00.mkv=S02E04pt2` and is
filed as `… S02E04 - Reign Storm - pt1.mkv` and `- pt2`, as the halves are named when the dialogue
tells them apart. `--assign B3_t07.mkv=extra` takes out of the proposal a
title the match counted as an episode, such as an interview that runs nearly as long;
it stays in the job, unfiled.

A series TMDB lists only as episodes of another — the Legend of Zelda cartoon is every fifth
episode of The Super Mario Bros. Super Show! — can be filed as a show of its own with
`--as-show "The Legend of Zelda (1989)"`: place the titles with `--assign` as TMDB numbers them
(`S01E05`, `S01E10`, …), and they are filed under the new name, numbered from 1 in that order.

`migrate` never overwrites, so a file already at its destination is skipped. A job whose every
file is already there — put there by hand, say — is taken as migrated, but only after each copy
is re-read and hashed against what was filed, and found under exactly its filed name; one that
differs leaves the job as it is.

A film or series whose original language is not among the configured `video.languages` takes
`--keep-language chi` (repeatable): that language's audio and subtitles are kept for this disc
as well, instead of leaving only the dub.

A disc can be filed in more than one `identify` run — its episodes, then its specials —
and each run adds to the job's record rather than replacing it, so `migrate` carries all
of it. Filing more of a job already migrated returns it to `identified`, with only the new
files left to place.

Some extras are compilations of specials in one title, a chapter each — Frieren's
eleven "OO Magic" mini-anime shorts are one 14-minute title. `split <job> <title>` cuts
such a title at its chapter marks with mkvmerge, without re-encoding, into a new job
whose pieces are hashed like any rip; the source job and title are left exactly as they
were. `identify <new job> --specials` then files each piece as its special. On that disc
the dialogue placed ten of the eleven, and the eleventh was assigned by hand from the
spell its subtitles name.

Some series discs hold their episodes as one seamless title, several chapters to an
episode — each Neon Genesis Evangelion Blu-ray is one 169-minute title of opening, two
halves, ending and preview, seven times over. `split <job> <title> --at 6,11,16` cuts only
where those chapters begin, so each piece is an episode, and `identify <new job>` matches
them like any series disc. `--dry-run` lists the pieces and their lengths first.

With OpenSubtitles credentials configured (`api.opensubtitles_api_key`,
`api.opensubtitles_username`, `api.opensubtitles_password`, or the matching
`DUMO_OPENSUBTITLES_*` variables), every proposed episode is then checked against a
reference subtitle of that episode. A synopsis says what an episode is about; a subtitle
says what is spoken in it, so the comparison is of three-word phrases. On one season's
captions, different episodes shared at most 5% of their phrases, and a title is confirmed
only at 25% or more and three times any other episode checked. A title whose dialogue
belongs to another episode stops the filing. A title that shares under 25% with the
episode proposed for it, and with every other one proposed, is also checked against the
rest of its season: TNG season 6 disc 2 was taken to start at episode 5, four episodes to a
disc, where disc 1 held five, and its first title, 3% like episode 5, is 86% episode 9.
Downloads are metered per day, so each reference is cached under
`<staging>/cache/subtitles` and fetched only once.

Some discs defeat the episode matcher: a Blu-ray of a sitcom can carry each episode two or
three times — the broadcast cut, an extended cut, a version with commentary tracks — in
no useful order. `identify --by-reference` places each title on its own against every
episode of the season by its dialogue alone. Of several titles at one episode it keeps
the sharpest picture, then the one with the fewest audio tracks (commentaries add
tracks), then the running time closest to the listing's. Two titles that each match only
one half of the episode's reference are the halves of a two-parter the listing counts as
one, and are filed as `S05E23 - Name - pt1.mkv` and `- pt2.mkv`, as Plex expects.

OpenSubtitles numbers a two-parter's halves as two episodes where TMDB lists one entry of
double length, which puts every later episode a number higher there (Friends season 6 has
one at E15, and every episode after it was placed one early). When the season has such an
entry before its last, the references are also read by that shifted numbering, and the one
that confirms more of the disc's titles is used; the preview says which. A season whose
two-parter comes last is unaffected. The site does not always split every double-length
entry: Danny Phantom season 2 lists "Reign Storm" and "The Ultimate Enemy" at 44 minutes
each, and the site splits only the first. So when a proposal's titles are contradicted by
TMDB's numbering, the check tries the site's numbering with one double split, then two, and
accepts the first that leaves no title contradicted, saying so. Where the references
disagree with TMDB in some other way, the names will be off, so read the proposal.

A label that says a volume (`DP_S2V2_D1`, season 2 volume 2) is read as a part of the
season, as `S2P2` is.

Sometimes the site orders a season differently from TMDB, not just shifted (Danny Phantom
season 2's episodes 12 to 15), and the check then contradicts names that are right.
`--skip-reference-check` files such a disc anyway. It is refused unless every title has an
`--assign`, so it can only confirm what you placed by hand, from a title card or by
watching; it says so in the output, and the job records that the check was overridden.
`run` never sets it.

A title shorter than 15 minutes is taken for an extra, which sets aside every episode of a
series whose episodes are shorter: Robot Chicken's run 11 minutes. `identify --min-length
600` counts titles of 10 minutes or more as content, so they are matched and checked like
any others. Such episodes are often authored without chapters while the disc's extras have
them, so where the chapterless titles are a run of one length and the chaptered ones are
not, the chaptered ones are the extras. A play-all of chapterless episodes has one chapter
for each, and is set aside as any other play-all is.

A library ripped with MakeMKV before this tool existed can be brought in without copying
it. `import-rips <dir>` groups files named `Disc Label_tNN.mkv` by disc and makes each
disc a job, hard-linking the files in (they must be on the staging filesystem) and hashing
them. Where an earlier copy of the same rips is already in permanent storage under its
raw names, `migrate --rename-from <dir>` renames those files in place rather than copying
over them: each is found by the name and size of the rip it came from, re-read with its
cached pages dropped, and renamed only if its hash matches. A rename never overwrites an
existing name, and needs no free space. On a share that ignores case (SMB, typically), a
file already at its destination name in other case ("The One where…" for "The One
Where…") is renamed to the exact case the same way. A direct rename silently does
nothing there, so it goes through a temporary name, and each step is confirmed in the
directory listing.

A disc with one feature-length title is matched against TMDB's films instead: the name
finds the candidates and the runtime checks them. It is `strong` only when the top search
result is the one candidate whose runtime fits; two same-named films that both fit stay
`weak` until `--show "Title (1986)"` names the year. It is filed as
`movies/Title (Year) {tmdb-ID}.mkv`.

A disc can carry the film more than once — a DVD's widescreen and full-screen versions,
say. Feature-length titles within ten seconds of one another, with the same chapters,
are taken as versions of one film rather than as episodes, and the widest picture is
kept; the others stay in the job. Some DVDs also carry decoy playlists to confuse
copying: the film's scenes in a scrambled order, minutes shorter or longer, which by
length alone look like two feature-length episodes. When every main title is feature
length and their dialogue is at least half the same, they are taken as one film and the
longest is kept; different episodes share a few percent at most. A track nothing marks as a commentary can be left out
by hand as the film is filed: `--drop-track N1_t00.mkv=2`, by mkvmerge's track number.
The preview checks the number and names the track before anything is filed.

A film with extras is filed the way Plex wants to find them: in a folder of its own, with
a subfolder per kind of extra (Behind The Scenes, Deleted Scenes, Featurettes,
Interviews, Scenes, Shorts, Trailers, Other):

```text
movies/Hundreds of Beavers (2022) {tmdb-1011985}/Hundreds of Beavers (2022) {tmdb-1011985}.mkv
movies/Hundreds of Beavers (2022) {tmdb-1011985}/Featurettes/The Making of Hundreds of Beavers.mkv
```

`--folder` files the film that way even before its extras are ripped, so that a second disc
can join it. `--extra "title_t03.mkv=Featurettes/The Making of Hundreds of Beavers"` files
a title of the disc as an extra, and a disc that holds only extras is named with
`--extras-disc --show "Hundreds of Beavers (2022)"`. Nothing in a disc's titles says what
an extra is, so the names are given by hand; a title left unnamed stays in the job, and
filing needs `--apply --accept-inferred` as for any inferred match. A film filed without
extras stays a bare file, as before.

A series keeps its extras the same way, in the show's folder beside its seasons:

```text
tv/Robot Chicken (2005) {tmdb-709}/Season 03/…
tv/Robot Chicken (2005) {tmdb-709}/Shorts/Law & Order KFC.mkv
```

Its episodes are filed first, as usual; then the extras left in the job (or a disc of
nothing but extras) are named with `--extras-disc --series --show "Robot Chicken"` and an
`--extra` for each. Add the year to `--show` where several series share a name. `--extra`
on a series disc without `--extras-disc --series` is refused rather than ignored.

Shows and films are filed with the TMDB tag Plex asks for, which tells it exactly which
entry a folder or film is: `tv/Robot Chicken (2005) {tmdb-709}/Season 01/…`. Where the
library already has a folder or film with that tag, under whatever spelling, it is filed
under that name, so one show is never split across two folders. `migrate` holds a tagged
file back while the library has the same show or film untagged (`Robot Chicken (2005)`
beside `Robot Chicken (2005) {tmdb-709}`), since Plex would see them as two.

`tag-library` brings a library kept before this up to that: it looks each untagged show
folder and film up on TMDB and proposes `Bones` → `Bones (2005) {tmdb-1911}`, keeping the
title as written. A name is tagged only where TMDB leaves no doubt: one entry of that title
and year. Without a year, the running time must agree as well, since a title alone is
often another entry's: a `Cosmos` folder of hour-long episodes is Carl Sagan's, not the
44-minute 2014 series that is TMDB's only `Cosmos`. Two names for one show, or a name the
library already has, are left to be merged by hand. Everything else is listed with its
candidates, for `--id "Bones=1911"` to settle. It reports and stops unless `--apply` is
given; renaming moves a film's own file and subtitles with it, never overwrites, and
updates the job manifests that record the renamed files so `verify` and `clean` still find
them.

A large library is better checked a batch at a time. `--batch 25` lists only the first 25
names that can be tagged, each with its TMDB page, and `--plan FILE` writes them to a file;
`--apply --plan FILE` then makes exactly the renames in it, without looking anything up
again, so what was reviewed is what changes. `--only NAME` limits it to one name.

```sh
dump-o-matic tag-library --shows --batch 25 --plan shows-01.tsv   # review the list
dump-o-matic tag-library --apply --plan shows-01.tsv               # rename those 25
```

Each batch tagged drops out of the next run, so the next `--batch 25` lists the next 25.

Content pulled off a storage device sits between the two. There is no hash to match — a
Games-on-Demand package holds only the game partition, while Redump's Xbox 360 hashes cover
a whole disc, so the two can never be compared — but every block copied is checked against
a SHA-1 hash tree the console itself wrote, and the game's executable independently repeats
the title and media IDs the package claims. That is reported as `strong`: enough to name
the file, not enough to file unattended, so it needs `--accept-inferred` like video does. A
package extraction is a verified *copy*, which is not a verified *dump*.

Confidence comes from corroboration, not from one score being small. Measured on a real
four-disc set: dialogue, choosing freely across all 30 episodes, independently reached the
same placement as the constrained solve for 9 of 10 titles; runtime managed 2. A set with
no subtitle track anywhere cannot reach a confidence worth acting on, and says so.

## What works today

```console
$ dump-o-matic drives
/dev/sr0  PIONEER BD-RW  BDR-XD07U
    state:  disc present
    reads:  CD, DVD, BD
    firmware: 1.03

$ dump-o-matic probe
Device:     /dev/sr0
Medium:     DVD-ROM (DVD)
Capacity:   7.49 GB

Detected:   DVD-Video
Title guess: ESPN_30_FOR_30_DISC_1
Confidence: strong  (needs confirmation)
Evidence:
  - VIDEO_TS directory present in root
  - volume label "ESPN_30_FOR_30_DISC_1" used as title guess

Volume:
  label:       ESPN_30_FOR_30_DISC_1
  application: DVD Studio Pro:4.2.2, ...
  size:        3656640 sectors x 2048 bytes = 7.49 GB

Root directory (2 entries):
  AUDIO_TS/
  VIDEO_TS/

Probed in 249 ms
```

Both commands accept `--json` for scripting.

### Probe capabilities

| Signal | Source |
|---|---|
| Medium type (CD/DVD/BD, -R/-RW/-ROM) | SCSI MMC `GET CONFIGURATION` — from the drive, not guessed |
| True capacity | SCSI MMC `READ CAPACITY` |
| Drive identity | SCSI `INQUIRY`, falling back to sysfs |
| Tray/media state | `CDROM_DRIVE_STATUS` ioctl |
| Audio CD track list | `CDROMREADTOCHDR` / `CDROMREADTOCENTRY` ioctls |
| MusicBrainz + FreeDB disc IDs | Computed from the TOC (validated against the published MusicBrainz reference vector) |
| Volume label, publisher, dates, size | ISO 9660 primary volume descriptor |
| UDF presence | Volume recognition sequence |
| DVD-Video / Blu-ray detection | `VIDEO_TS` / `BDMV` in the root directory |
| PS1 / PS2 game serial | `SYSTEM.CNF` boot entry, normalised to Redump form (`SLUS_203.12` → `SLUS-20312`) |
| Original Xbox disc | ISO 9660 application identifier (`VTC Sector Offset`), which marks the video partition of a disc whose game is not addressable |
| Xbox 360 content on a USB drive | FAT32 `Content/<profile>/<title id>/<type>/` tree, package headers read for title and media IDs, cross-checked against the game's own `default.xex` |
| Disc present but unreadable | `CDS_DISC_OK` from the tray state contradicted by `ENOMEDIUM` on open, reported with the medium profile so a damaged disc is distinguishable from an unsupported format |

Which media this actually works on is recorded per disc type, with the evidence and
the limits of each result, in [docs/media-compatibility.md](docs/media-compatibility.md).

Every conclusion carries its **evidence** and a **confidence level**. Only `exact`
(cryptographic or structural certainty) is ever eligible for unattended handling;
everything else is explicitly marked as needing confirmation.

## Design guarantees

- **Read-only, for now.** The implemented commands open devices read-only and issue only
  informational SCSI commands.
- **Never delete or overwrite without proof.** No source is removed until its replacement
  is verified by checksum on a genuine re-read at the destination. See PLAN.md §2.1.
- **No bundled credentials.** All API keys come from config or environment. See PLAN.md §2.6.

## Building

Requires Rust 1.75 or newer.

```sh
cargo build --release
cargo test
```

The binary is `target/release/dump-o-matic`.

### Permissions

Reading optical drives requires access to the device node. On most distributions that
means membership in the `cdrom` group:

```sh
sudo usermod -aG cdrom "$USER"   # log out and back in
```

Reading a storage device (`devices`, `catalog`, `pull`) needs the `disk` group instead:

```sh
sudo usermod -aG disk "$USER"    # log out and back in
```

Or avoid it entirely: mount the device read-only and pass the mount directory, which every
device command accepts in place of a device node.

## License

MIT — see [LICENSE](LICENSE).
