//! A song is a folder of stems plus `rig-song.json` with tempo, section markers,
//! mixer settings and the arrangement. Sections and the arrangement are stored by
//! bar number and name, so they survive a change of sample rate.

use crate::decode::is_audio;
use rig_engine::{ArrItem, Arrangement, GuideCall, Piece, Route, Section, Song, StemInfo, Trim};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "rig-song.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    pub name: String,
    /// 1-based bar number where the section starts.
    pub bar: u32,
    /// Where it starts exactly, in grid beats from bar 1, when that isn't on the regular
    /// bar grid (after bars of another meter, from the Ableton set). Wins over `bar`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StemFile {
    pub file: String,
    pub name: String,
    pub route: Route,
    pub gain: f32,
    pub muted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Block {
    pub section: String,
    #[serde(default)]
    pub muted: Vec<String>,
    /// Tracks that play only part of this block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trims: Vec<TrimSpec>,
    /// A note for whoever runs it ("WL repeats 2x", "drums out"), shown on the Live page.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Modulation: semitones from the song's key (0 = its key). Set with "modulate from
    /// here", which changes this block and every block after it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub semis: i32,
    /// The lift: how many beats before this block the key already changes (the end of the
    /// block before plays in the new key, so a V chord there becomes the new key's V).
    #[serde(default, skip_serializing_if = "is_zero_f")]
    pub lift: f64,
    /// Beats cut off the section's start and end for this block (drag a section's edge on
    /// the Edit page): it plays only what's left and the next block follows with no gap.
    #[serde(default, skip_serializing_if = "no_cut")]
    pub cut: [f64; 2],
    /// What the guide calls before this block: None = its own section's call; a section
    /// name = that section's call (a chorus played as the intro, counted in like the
    /// intro); "" = no call, just the click.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
    /// Pieces of single tracks edited in this block (select part of a clip on the Edit page).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<PieceSpec>,
}

/// A piece of one track inside a block, in beats from the block's start: muted, deleted,
/// or pasted (playing that track's own audio from `src`, in beats from the top of the
/// song's audio).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PieceSpec {
    pub track: String,
    pub from: f64,
    pub to: f64,
    /// "mute", "delete" or "paste".
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<f64>,
}

fn no_cut(c: &[f64; 2]) -> bool {
    c[0] <= 0.0 && c[1] <= 0.0
}

fn is_zero(x: &i32) -> bool {
    *x == 0
}
fn is_zero_f(x: &f64) -> bool {
    *x == 0.0
}

/// A bus's level in one song's own mix.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct BusLevel {
    pub gain: f32,
    pub muted: bool,
}

/// A track trimmed inside a block, in beats from the block's start.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TrimSpec {
    pub track: String,
    pub from: f64,
    pub to: f64,
    #[serde(default)]
    pub fade_in: f64,
    #[serde(default)]
    pub fade_out: f64,
}

/// What happens when the song ends.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum TransitionMode {
    /// Stop and wait for the next song.
    #[default]
    Stop,
    /// The next song starts the moment this one ends.
    Segue,
    /// The next song starts `bars` before the end while this one fades out.
    Crossfade,
    /// The next song lands on the downbeat as this one ends: it holds this song's tempo
    /// for two bars and eases into its own, vocals and rhythm switch cleanly, sustained
    /// parts ring on into a reverb wash, and this song settles in level first.
    Smooth,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Transition {
    #[serde(default)]
    pub mode: TransitionMode,
    /// Crossfade length in bars of this song.
    #[serde(default = "two")]
    pub bars: f64,
    /// Bring the pad in (this song's key) when the last block starts, so it carries
    /// across to the next song.
    #[serde(default)]
    pub pad: bool,
    /// How the pad starts this song: no pad, a pad that fades out after the intro,
    /// or a pad under the whole song.
    #[serde(default)]
    pub pad_start: PadStart,
    /// Medley: leave this song after this block (its place in the arrangement) instead
    /// of playing to the end. Only with a segue or crossfade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leave_after: Option<usize>,
    /// Medley: start the next song at this block of its arrangement instead of the top.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter_at: Option<usize>,
    /// When the song ends and stops (no segue): stay in it, load the next song ready to
    /// play, or go back to the top of the set.
    #[serde(default)]
    pub after: AfterSong,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum AfterSong {
    #[default]
    Stay,
    CueNext,
    Top,
}

fn one_u8() -> u8 {
    1
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum PadStart {
    #[default]
    Off,
    /// The pad comes in with the song and fades out when the intro ends.
    Intro,
    /// The pad comes in with the song and stays.
    Song,
}

fn two() -> f64 {
    2.0
}

fn four() -> u32 {
    4
}

impl Default for Transition {
    fn default() -> Self {
        Transition { mode: TransitionMode::Stop, bars: 2.0, pad: false, pad_start: PadStart::Off, leave_after: None, enter_at: None, after: AfterSong::Stay }
    }
}

/// Cut a long ending short: the last block fades out from `at` bars in, over `bars`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Ending {
    pub at: f64,
    pub bars: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SongFile {
    pub name: String,
    pub bpm: f64,
    pub beats_per_bar: u32,
    /// The time signature's note value: 4 for x/4, 8 for 6/8. `bpm` and the grid count
    /// in this note (6/8: six eighth notes a bar, `bpm` in eighth notes).
    #[serde(default = "four")]
    pub meter_den: u32,
    #[serde(default)]
    pub offset_ms: f64,
    #[serde(default)]
    pub key: String,
    /// Built-in click. Off by default when the song has its own Click stem.
    pub click: bool,
    /// The built-in click's subdivision: clicks per beat (1 quarters, 2 eighths, 3
    /// triplets, 4 sixteenths). Slow songs can click eighths instead of doubling the tempo.
    #[serde(default = "one_u8")]
    pub click_div: u8,
    /// The click's levels by where each click falls (Playback's click mixer), this song.
    #[serde(default, skip_serializing_if = "rig_engine::ClickMix::is_plain")]
    pub click_mix: rig_engine::ClickMix,
    pub markers: Vec<Marker>,
    pub stems: Vec<StemFile>,
    /// Empty means "as recorded".
    #[serde(default)]
    pub arrangement: Vec<Block>,
    /// Where the markers came from: None (not set up yet), "guide" or "manual".
    #[serde(default)]
    pub markers_from: Option<String>,
    /// Key change in semitones (+2 = up a whole step). Click and guide keep their pitch,
    /// and so do effects tracks (see `keeps_pitch`).
    #[serde(default)]
    pub transpose: i32,
    /// Tracks set by hand to keep their pitch on a key change, or to follow the key
    /// (overriding the guess from the track's name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_pitch: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_key: Vec<String>,
    /// Playback tempo, when different from the recorded tempo (`bpm`).
    #[serde(default)]
    pub target_bpm: Option<f64>,
    /// Version of the automatic setup that last ran (see SETUP_VERSION).
    #[serde(default)]
    pub setup: u32,
    /// Version of the click-grid rule last applied (see GRID_VERSION). Older values
    /// get the grid lined up again on load; markers keep their bars.
    #[serde(default)]
    pub grid_version: u32,
    /// The beat grid came from the Ableton set's tempo automation. Songs set up before
    /// the app could read a set's tempo changes get them read on the next load.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tempo_from_set: bool,
    /// The sections came from reading the guide (Song → Read guide) at a time when the
    /// Ableton set could be read too: the guide's sections are kept, not replaced by the set's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guide_read: bool,
    /// Into the next song: stop, segue or crossfade, and the pad.
    #[serde(default)]
    pub transition: Transition,
    /// The last block fades out early (None = plays to the end).
    #[serde(default)]
    pub ending: Option<Ending>,
    /// Songs whose tempo changes: the time (seconds into the recording) of every beat
    /// from bar 1 beat 1, read from the click or the Ableton set's tempo automation.
    /// Empty = one steady tempo (`bpm` from `offset_ms`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beat_times: Vec<f64>,
    /// This song's own bus levels (bus id -> level and mute). Buses not listed use the
    /// default mix in Settings.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bus_mix: std::collections::BTreeMap<String, BusLevel>,
}

/// Raise to make songs set up automatically by an older version set up again.
pub const SETUP_VERSION: u32 = 3;

/// Raise to line up the grid of automatically set up songs with the click again.
pub const GRID_VERSION: u32 = 6;

/// Where a stem sits in the track list: click and guide first, then Drums,
/// Percussion, Bass, Guitars, Keys, Other instruments, Vocals, FX.
pub fn stem_category(name: &str) -> u8 {
    let n = name.to_ascii_lowercase();
    let words: Vec<&str> = n.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |keys: &[&str]| keys.iter().any(|k| n.contains(k));
    let word = |keys: &[&str]| words.iter().any(|w| keys.contains(w));
    if has(&["click", "guide", "cue"]) {
        0
    } else if word(&["fx", "sfx", "riser", "risers", "swell", "swells", "impact", "impacts", "noise"]) || has(&["effect"]) {
        8
    } else if has(&["vox", "vocal", "voc ", "bgv", "alto", "tenor", "soprano", "choir", "harmon", "lead vox", "sing"]) || word(&["voc", "bv", "bvs", "vocals"]) {
        7
    } else if has(&["perc", "shaker", "tamb", "conga", "bongo", "clap", "loop", "cajon"]) {
        2
    } else if has(&["drum", "kick", "snare", "hat", "tom", "overhead", "cymbal", "kit"]) {
        1
    } else if has(&["bass", "sub"]) {
        3
    } else if has(&["guitar", "gtr", "electric", "acoustic"]) || word(&["eg", "ag", "eg1", "eg2", "eg3", "ag1", "ag2"]) {
        4
    } else if has(&["key", "piano", "rhodes", "wurli", "organ", "synth", "pad", "b3", "ep"]) {
        5
    } else {
        6
    }
}

/// Parts a band can play live ("Band tonight"): the tracks they replace go quiet.
pub const BAND_PARTS: [&str; 6] = ["drums", "bass", "piano", "organ", "electric", "acoustic"];

/// Which live part a track is, if any. Only the parts a player covers: the drum kit (not
/// percussion or loops), bass guitar (not synth bass), piano (not synths or pads), organ,
/// electric and acoustic guitar.
pub fn band_part(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    let words: Vec<&str> = n.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |keys: &[&str]| keys.iter().any(|k| n.contains(k));
    let word = |keys: &[&str]| words.iter().any(|w| keys.contains(w));
    match stem_category(name) {
        1 => Some("drums"),
        3 if !has(&["synth", "sub", "808"]) => Some("bass"),
        4 if has(&["acoustic"]) || word(&["ag", "ag1", "ag2", "ag3"]) => Some("acoustic"),
        4 => Some("electric"),
        5 if has(&["piano", "rhodes", "wurli"]) || word(&["ep"]) => Some("piano"),
        5 if has(&["organ"]) || word(&["b3", "hammond"]) => Some("organ"),
        _ => None,
    }
}

/// The open set's folder of song settings (see `SongFile::path`); None = the song folders'.
static SONG_STORE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

pub fn set_song_store(dir: Option<PathBuf>) {
    *SONG_STORE.write().unwrap_or_else(|e| e.into_inner()) = dir;
}

/// A stable name for a song folder (its path), for the set's copy of its settings.
pub fn folder_key(folder: &Path) -> String {
    let mut h = 0xcbf29ce484222325u64;
    for b in folder.to_string_lossy().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let name: String = folder.file_name().and_then(|n| n.to_str()).unwrap_or("song").chars().filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-').take(40).collect();
    format!("{} {h:016x}", name.trim())
}

/// One writer at a time for the app's own files (settings, songs, the session).
static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Writes a file so that a crash, power cut or full disk mid-write can never leave it empty
/// or half-written: the text goes to a temporary file first, the last good version is kept
/// as `<name>.bak`, then the new file takes its place in one step.
pub fn safe_write(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let _one = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if path.exists() {
            let _ = std::fs::copy(path, backup_path(path));
        }
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn backup_path(path: &Path) -> std::path::PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!("{name}.bak"))
}

/// Reads a file written by `safe_write`, falling back to its backup if the file is missing
/// its text or damaged (`ok` says whether the text is usable).
pub fn read_with_backup(path: &Path, ok: impl Fn(&str) -> bool) -> Option<String> {
    let main = std::fs::read_to_string(path).ok().filter(|t| ok(t));
    main.or_else(|| std::fs::read_to_string(backup_path(path)).ok().filter(|t| ok(t)))
}

/// Track-list order: category, then name with numbers in number order (EG 2 before EG 10).
pub fn stem_sort_key(name: &str) -> (u8, Vec<(String, u64)>) {
    let mut parts = vec![];
    let mut text = String::new();
    let mut num = String::new();
    for c in name.to_ascii_lowercase().chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            if !num.is_empty() {
                parts.push((std::mem::take(&mut text), num.parse().unwrap_or(0)));
                num.clear();
            }
            text.push(c);
        }
    }
    parts.push((text, num.parse().unwrap_or(0)));
    (stem_category(name), parts)
}

/// Effects that aren't in a key (risers, sweeps, impacts, vocal FX): by name.
pub fn is_fx(name: &str) -> bool {
    const WORDS: [&str; 14] = ["fx", "sfx", "efx", "effect", "effects", "riser", "risers", "sweep", "sweeps", "impact", "impacts", "whoosh", "noise", "uplifter"];
    name.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|w| WORDS.contains(&w))
}

impl SongFile {
    /// Whether a track keeps its pitch when the key changes: click, guide and effects do
    /// (unless set to follow the key), and any track set by hand.
    pub fn keeps_pitch(&self, name: &str) -> bool {
        if is_click(name) || is_guide(name) {
            return true;
        }
        if self.follow_key.iter().any(|n| n == name) {
            return false;
        }
        self.keep_pitch.iter().any(|n| n == name) || is_fx(name)
    }
}

pub fn is_click(name: &str) -> bool {
    name.to_ascii_lowercase().contains("click")
}

pub fn is_guide(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("guide") || n.contains("cue")
}

fn is_cue(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("click") || n.contains("guide") || n.contains("cue")
}

pub fn default_route(name: &str, channels: usize) -> Route {
    if is_cue(name) && channels >= 4 {
        Route::Pair(2)
    } else {
        Route::Pair(0)
    }
}

/// Finds "72 BPM", "72bpm" or "bpm 72" in a name.
pub fn bpm_in(name: &str) -> Option<f64> {
    let n = name.to_ascii_lowercase();
    let i = n.find("bpm")?;
    let before: String = n[..i].trim_end().chars().rev().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let before: String = before.chars().rev().collect();
    if let Ok(v) = before.parse::<f64>() {
        return Some(v).filter(|v| (30.0..=300.0).contains(v));
    }
    let after: String = n[i + 3..].trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    after.parse::<f64>().ok().filter(|v| (30.0..=300.0).contains(v))
}

pub fn stem_name(file: &str) -> String {
    Path::new(file).file_stem().and_then(|s| s.to_str()).unwrap_or(file).trim().to_string()
}

fn audio_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_file() && is_audio(p))
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
                .filter(|n| !n.starts_with("._"))
                .collect()
        })
        .unwrap_or_default()
}

/// Stem files relative to the song folder. Looks in the folder itself, then in its
/// subfolders (a "MultiTracks" folder first), as MultiTracks downloads are laid out.
pub fn find_stems(folder: &Path) -> Result<Vec<String>, String> {
    let mut files = audio_in(folder);
    if files.is_empty() {
        let mut subs: Vec<PathBuf> = std::fs::read_dir(folder)
            .map_err(|e| format!("Can't open {}: {e}", folder.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter(|p| !p.file_name().and_then(|n| n.to_str()).map_or(true, |n| n.starts_with('.') || n.eq_ignore_ascii_case("Ableton Project Info")))
            .collect();
        subs.sort_by_key(|p| (!p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.to_ascii_lowercase().contains("multitrack")), p.clone()));
        for d in subs {
            let found = audio_in(&d);
            if !found.is_empty() {
                let rel = d.file_name().unwrap().to_string_lossy().to_string();
                files = found.into_iter().map(|f| format!("{rel}/{f}")).collect();
                break;
            }
        }
    }
    if files.is_empty() {
        return Err(format!("No audio files in {} or its subfolders. Pick the song's folder (the one with the stems or a MultiTracks folder inside).", folder.display()));
    }
    files.sort_by_key(|f| (!is_cue(&stem_name(f)), stem_name(f).to_ascii_lowercase()));
    Ok(files)
}

/// The song's name as shown in folders: the folder's own name, or its parent's
/// when the chosen folder is the "MultiTracks" stems folder itself.
pub fn song_title(folder: &Path) -> String {
    let own = folder.file_name().and_then(|n| n.to_str()).unwrap_or("Untitled");
    if own.eq_ignore_ascii_case("multitracks") || own.eq_ignore_ascii_case("stems") {
        if let Some(p) = folder.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
            return p.to_string();
        }
    }
    own.to_string()
}

/// "See a Victory-At Midnight-A-77.50bpm" -> ("See a Victory", Some("A"), Some(77.5)).
pub fn parse_folder_name(title: &str) -> (String, Option<String>, Option<f64>) {
    let parts: Vec<&str> = title.split('-').map(str::trim).filter(|p| !p.is_empty()).collect();
    let bpm = bpm_in(title);
    let is_key = |p: &str| {
        let p = p.trim();
        let mut c = p.chars();
        matches!(c.next(), Some('A'..='G')) && c.as_str().chars().all(|ch| matches!(ch, '#' | 'b' | 'm')) && p.len() <= 4
    };
    let key = parts.iter().rev().find(|p| is_key(p)).map(|p| p.to_string());
    let name = parts.first().map(|p| p.to_string()).filter(|p| bpm_in(p).is_none() && !is_key(p)).unwrap_or_else(|| title.to_string());
    (name, key, bpm)
}

impl SongFile {
    /// Where a song's settings live. With a saved set open, each set keeps its own copy of
    /// every song's settings (key, arrangement, mix, transitions…), started from the song
    /// folder's own `rig-song.json` the first time the set uses the song.
    pub fn path(folder: &Path) -> PathBuf {
        let store = SONG_STORE.read().unwrap_or_else(|e| e.into_inner()).clone();
        Self::path_in(store.as_deref(), folder)
    }

    fn path_in(store: Option<&Path>, folder: &Path) -> PathBuf {
        let own = folder.join(FILE_NAME);
        let Some(dir) = store else { return own };
        let p = dir.join(format!("{}.json", folder_key(folder)));
        if !p.exists() {
            let _ = std::fs::create_dir_all(&dir);
            if own.exists() {
                let _ = std::fs::copy(&own, &p);
            }
        }
        p
    }

    /// Reads `rig-song.json` if present, then reconciles it with the audio files actually
    /// in the folder (new files are added, missing ones dropped).
    pub fn scan(folder: &Path, channels: usize) -> Result<SongFile, String> {
        let files = find_stems(folder)?;
        let title = song_title(folder);
        let (name, key, folder_bpm) = parse_folder_name(&title);
        let existing = match read_with_backup(&Self::path(folder), |t| serde_json::from_str::<SongFile>(t).is_ok()) {
            Some(t) => Some(t),
            // Damaged with no good backup: report it rather than silently starting over.
            None => std::fs::read_to_string(Self::path(folder)).ok(),
        };
        let mut sf = match existing {
            Some(text) => serde_json::from_str::<SongFile>(&text).map_err(|e| format!("{FILE_NAME} is damaged: {e}"))?,
            None => SongFile {
                name,
                bpm: folder_bpm.or_else(|| files.iter().find_map(|f| bpm_in(f))).unwrap_or(120.0),
                beats_per_bar: 4,
                meter_den: 4,
                offset_ms: 0.0,
                key: key.unwrap_or_default(),
                click: !files.iter().any(|f| is_click(&stem_name(f))),
                click_div: 1,
                click_mix: Default::default(),
                markers: vec![Marker { name: "Top".into(), bar: 1, at: None }],
                stems: vec![],
                arrangement: vec![],
                markers_from: None,
                transpose: 0,
                keep_pitch: vec![],
                follow_key: vec![],
                target_bpm: None,
                setup: SETUP_VERSION,
                grid_version: 0,
                tempo_from_set: false,
                guide_read: false,
                transition: Transition::default(),
                ending: None,
                beat_times: vec![],
                bus_mix: Default::default(),
            },
        };
        // Songs set up automatically by an older version are set up again: the tempo
        // could come out at double time and markers could miss the bar grid.
        if sf.setup < SETUP_VERSION {
            if matches!(sf.markers_from.as_deref(), None | Some("ableton") | Some("guide")) {
                sf.markers_from = None;
                sf.grid_version = 0;
                if let Some(b) = folder_bpm {
                    sf.bpm = b;
                }
            }
            sf.setup = SETUP_VERSION;
        }
        // Songs set up from the Ableton set before its time signature was read right
        // (a 6/8 song set up as 4/4) are set up again.
        // (A set left on Live's default 4/4 doesn't count: the click's accents decide then,
        // on load, and setting it up again would undo that on every load.)
        if sf.markers_from.as_deref() == Some("ableton") {
            if let Some((n, d)) = crate::als::find(folder).and_then(|p| crate::als::read(&p).ok()).and_then(|i| i.meter) {
                if (n, d) != (sf.beats_per_bar, sf.meter_den) && (n, d) != (4, 4) {
                    sf.markers_from = None;
                    sf.grid_version = 0;
                    sf.beat_times.clear();
                }
            }
        }
        // Songs set up from the guide because their Ableton set couldn't be read (Live 8
        // sets, before 0.21) are set up again from the set.
        // (Not songs whose guide was read by hand since: that's the choice made.)
        if sf.markers_from.as_deref() == Some("guide") && !sf.guide_read {
            if crate::als::find(folder).and_then(|p| crate::als::read(&p).ok()).is_some_and(|i| !i.locators.is_empty()) {
                sf.markers_from = None;
                sf.grid_version = 0;
                sf.beat_times.clear();
            }
        }
        // Songs set up from the Ableton set before its tempo changes could be read (Live 8
        // sets before 0.21, Live 12 sets before 0.21.3) play at one steady tempo: their
        // grid is read again from the set's tempo automation. Sections keep their bars.
        if sf.markers_from.as_deref() == Some("ableton") && !sf.tempo_from_set {
            if crate::als::find(folder).and_then(|p| crate::als::read(&p).ok()).is_some_and(|i| i.tempo_varies()) {
                sf.grid_version = 0;
                sf.beat_times.clear();
            }
        }
        // A MultiTracks download includes an Ableton set with the exact section markers.
        if sf.markers_from.is_none() {
            if let Some(info) = crate::als::find(folder).and_then(|p| crate::als::read(&p).ok()) {
                sf.apply_ableton(&info, folder_bpm);
            }
        }
        sf.stems.retain(|s| files.contains(&s.file));
        for f in &files {
            if !sf.stems.iter().any(|s| &s.file == f) {
                let name = stem_name(f);
                sf.stems.push(StemFile { route: default_route(&name, channels), file: f.clone(), name, gain: 1.0, muted: false });
            }
        }
        sf.stems.sort_by_key(|st| stem_sort_key(&st.name));
        Ok(sf)
    }

    /// Takes the meter and section locators from an Ableton set. Locators are turned
    /// into seconds through the clip's own timing (start and warp markers), then
    /// snapped to the song's bar grid. `known_bpm` (from the folder name) wins over
    /// the set's tempo, which MultiTracks often runs at double time (eighth-note click).
    pub fn apply_ableton(&mut self, info: &crate::als::AlsInfo, known_bpm: Option<f64>) -> bool {
        let live_bpm = info.bpm.or(known_bpm).unwrap_or(self.bpm);
        let bpm = known_bpm.unwrap_or(live_bpm);
        self.bpm = bpm;
        if let Some((n, d)) = info.meter {
            self.beats_per_bar = n;
            self.meter_den = d;
            // The grid counts in the meter's note (eighths in 6/8). Live's tempo is in
            // quarter notes; the folder's tempo may be given per dotted quarter (6/8 "60"),
            // per quarter or per eighth: take the multiple of it that matches the set.
            if d != 4 {
                let e = live_bpm * d as f64 / 4.0;
                // (Like 4/4 sets, the set itself may run at double time: try e/2 as well.)
                let off = |c: f64, t: f64| (c / t).ln().abs();
                self.bpm = match known_bpm {
                    Some(f) => {
                        let best = [3.0 * f, 2.0 * f, f]
                            .into_iter()
                            .flat_map(|c| [(c, off(c, e)), (c, off(c, e / 2.0))])
                            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                            .unwrap();
                        if best.1 < 0.04 { best.0 } else { e }
                    }
                    None => e,
                };
            }
        } else if let Some(n) = info.beats_per_bar {
            self.beats_per_bar = n;
        }
        let bpm = self.bpm;
        if info.locators.is_empty() {
            return false;
        }
        let bpb = self.beats_per_bar.max(1) as f64;
        let beat = 60.0 / bpm;
        let bar = beat * bpb;
        let secs: Vec<(f64, &String)> = info.locators.iter().map(|(b, n)| (info.beat_to_sec(*b), n)).collect();
        // The arrangement starts on a downbeat; choose the beat phase that puts the
        // locators closest to bar lines (matters when the set runs at double time).
        let start = info.beat_to_sec(0.0);
        let off_err = |o: f64| -> f64 {
            secs.iter().map(|(t, _)| { let r = (t - o).rem_euclid(bar); r.min(bar - r) }).sum()
        };
        let mut offset = start;
        let mut best = off_err(start);
        // A set whose meter changes starts on its bar 1: later locators are off the regular
        // grid on purpose, so they can't be used to guess the phase.
        let changes = info.meter_points.len() > 1;
        for k in if changes { 1..1 } else { 1..bpb as i64 } {
            let o = start + k as f64 * beat;
            let e = off_err(o);
            if e < best - 1e-6 {
                best = e;
                offset = o;
            }
        }
        let offset = offset.rem_euclid(bar);
        let mut markers: Vec<Marker> = vec![];
        for (i, (t, name)) in secs.iter().enumerate() {
            // Band/MD cues ("Build", "Drums in") aren't parts of the song's form.
            if crate::guide::is_band_cue(name) {
                continue;
            }
            let exact = ((t - offset) / beat).max(0.0);
            let b = (exact / bpb).round().max(0.0) as u32 + 1;
            let at = (changes && (exact - (b - 1) as f64 * bpb).abs() > 0.25).then(|| exact.round());
            let pos = at.unwrap_or((b - 1) as f64 * bpb);
            if markers.last().map_or(false, |m| m.at.unwrap_or((m.bar - 1) as f64 * bpb) >= pos - 0.5) {
                continue;
            }
            let name = if name.is_empty() { format!("Section {}", i + 1) } else { (*name).clone() };
            markers.push(Marker { name, bar: b, at });
        }
        crate::guide::unique_names(&mut markers);
        self.markers = markers;
        self.offset_ms = offset * 1000.0;
        self.arrangement = vec![];
        self.markers_from = Some("ableton".into());
        true
    }

    /// Seconds into the recording of a beat position (0 = bar 1 beat 1).
    pub fn beat_time(&self, beat: f64) -> f64 {
        rig_engine::beat_time(&self.beat_times, self.offset_ms / 1000.0, 60.0 / self.bpm, beat)
    }
    /// Beat position at a time in the recording.
    pub fn beat_at(&self, t: f64) -> f64 {
        rig_engine::beat_pos(&self.beat_times, self.offset_ms / 1000.0, 60.0 / self.bpm, t)
    }
    /// Seconds into the recording where a bar (1-based) starts.
    pub fn bar_time(&self, bar: u32) -> f64 {
        self.beat_time(((bar.max(1) - 1) * self.beats_per_bar.max(1)) as f64)
    }
    /// The song's tempo changes as (bar, BPM), where the tempo moves by more than
    /// 1% for a bar or more. Empty for a steady tempo.
    pub fn tempo_changes(&self) -> Vec<(u32, f64)> {
        let bpb = self.beats_per_bar.max(1) as usize;
        if self.beat_times.len() < bpb * 2 {
            return vec![];
        }
        let mut out: Vec<(u32, f64)> = vec![];
        for (i, w) in self.beat_times.windows(bpb + 1).step_by(bpb).enumerate() {
            let bpm = 60.0 * bpb as f64 / (w[bpb] - w[0]);
            let bpm = (bpm * 10.0).round() / 10.0;
            if out.last().map_or(true, |&(_, b)| (bpm - b).abs() / b > 0.01) {
                out.push((i as u32 + 1, bpm));
            }
        }
        if out.len() < 2 {
            return vec![];
        }
        out
    }

    /// Puts the song on a beat grid that follows tempo changes (times in the recording,
    /// beat 0 = bar 1). Sections keep their place in the audio, moved to the nearest bar.
    pub fn set_beat_grid(&mut self, beats: Vec<f64>) {
        if beats.len() < 2 {
            return;
        }
        let times: Vec<f64> = self.markers.iter().map(|m| self.bar_time(m.bar)).collect();
        self.offset_ms = beats[0] * 1000.0;
        self.beat_times = beats;
        let bpb = self.beats_per_bar.max(1) as f64;
        let bars: Vec<u32> = times.iter().map(|&t| (self.beat_at(t) / bpb).round().max(0.0) as u32 + 1).collect();
        for (m, b) in self.markers.iter_mut().zip(bars) {
            m.bar = b;
        }
        let mut seen = 0;
        self.markers.retain(|m| {
            let keep = m.bar > seen;
            seen = seen.max(m.bar);
            keep
        });
    }

    /// Places the Ableton set's locators on the song's grid by where they fall in the
    /// audio (used once the grid follows tempo changes, so every marker lands on its
    /// own bar however the tempo moved before it). Band cues are skipped as usual.
    pub fn place_locators(&mut self, info: &crate::als::AlsInfo) {
        let bpb = self.beats_per_bar.max(1) as f64;
        let mut markers: Vec<Marker> = vec![];
        // Sets whose meter changes put later sections off the regular bar grid: those keep
        // their exact beat.
        let changes = info.meter_points.len() > 1;
        for (i, (beat, name)) in info.locators.iter().enumerate() {
            if crate::guide::is_band_cue(name) {
                continue;
            }
            let t = info.audio_sec(*beat);
            let exact = self.beat_at(t).max(0.0);
            let b = (exact / bpb).round().max(0.0) as u32 + 1;
            let at = (changes && (exact - (b - 1) as f64 * bpb).abs() > 0.25).then(|| exact.round());
            let pos = at.unwrap_or((b - 1) as f64 * bpb);
            if markers.last().map_or(false, |m| m.at.unwrap_or((m.bar - 1) as f64 * bpb) >= pos - 0.5) {
                continue;
            }
            let name = if name.is_empty() { format!("Section {}", i + 1) } else { name.clone() };
            markers.push(Marker { name, bar: b, at });
        }
        if markers.is_empty() {
            return;
        }
        crate::guide::unique_names(&mut markers);
        // Keep the arrangement: names that still exist stay put.
        self.markers = markers;
    }

    /// Compound meters (6/8, 9/8, 12/8) are felt in dotted quarters: three of the grid's
    /// eighth notes to a beat. Used to show the tempo the way musicians count it.
    pub fn felt_per_beat(&self) -> f64 {
        if self.meter_den == 8 && self.beats_per_bar % 3 == 0 && self.beats_per_bar >= 6 {
            3.0
        } else {
            1.0
        }
    }

    /// Changes the time signature (and the grid's tempo, in the new note value), keeping
    /// every section at its place in the audio, moved to the nearest bar.
    pub fn set_meter(&mut self, beats: u32, den: u32, bpm: f64) {
        let times: Vec<f64> = self.markers.iter().map(|m| self.bar_time(m.bar)).collect();
        self.beats_per_bar = beats.max(1);
        self.meter_den = den;
        self.bpm = bpm;
        self.target_bpm = None;
        self.beat_times.clear();
        let bpb = self.beats_per_bar as f64;
        let bars: Vec<u32> = times.iter().map(|&t| (self.beat_at(t) / bpb).round().max(0.0) as u32 + 1).collect();
        for (m, b) in self.markers.iter_mut().zip(bars) {
            m.bar = b;
        }
        let mut seen = 0;
        self.markers.retain(|m| {
            let keep = m.bar > seen;
            seen = seen.max(m.bar);
            keep
        });
    }

    /// Tempo the song plays at.
    pub fn play_bpm(&self) -> f64 {
        self.target_bpm.filter(|b| *b > 0.0).unwrap_or(self.bpm)
    }

    /// Output length / recorded length (1.0 = no tempo change).
    pub fn stretch(&self) -> f64 {
        self.bpm / self.play_bpm()
    }

    /// Moves the whole beat grid later by `d` seconds of the recording (earlier if
    /// negative). Sections keep their bars, so they move with it.
    pub fn shift_grid(&mut self, d: f64) {
        self.offset_ms += d * 1000.0;
        for t in self.beat_times.iter_mut() {
            *t += d;
        }
    }

    pub fn save(&self, folder: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        safe_write(&Self::path(folder), &text).map_err(|e| format!("Couldn't save {FILE_NAME}: {e}"))
    }

    /// Each arrangement block's note, in the same order as the blocks `build` makes.
    pub fn block_notes(&self, song: &Song) -> Vec<String> {
        let lead = song.sections.first().map(|s| s.name.as_str()).filter(|n| *n == "Count-in" || *n == "Top");
        let notes: Vec<String> = self
            .arrangement
            .iter()
            .filter(|b| song.section_index(&b.section).is_some() || (lead.is_some() && (b.section == "Top" || b.section == "Count-in")))
            .map(|b| b.note.clone())
            .collect();
        if notes.is_empty() {
            vec![String::new(); song.sections.len()]
        } else {
            notes
        }
    }

    /// Turns bar-based markers and named blocks into engine data.
    pub fn build(&self, sample_rate: u32, length: u64) -> Result<(Song, Arrangement), String> {
        if !(self.bpm > 0.0) {
            return Err("Tempo must be above 0 BPM".into());
        }
        let bpm = self.play_bpm();
        let bpb = self.beats_per_bar.max(1);
        let to_frames = |t: f64| t * self.stretch() * sample_rate as f64;
        let beat_frames: Vec<f64> = self.beat_times.iter().map(|&t| to_frames(t)).collect();
        let offset = match beat_frames.first() {
            Some(&f) => f.max(0.0).round() as u64,
            None => (self.offset_ms.max(0.0) * self.stretch() / 1000.0 * sample_rate as f64).round() as u64,
        };
        let beat = sample_rate as f64 * 60.0 / bpm;
        let bar = beat * bpb as f64;
        let mut marks: Vec<(String, u64, f64)> = self
            .markers
            .iter()
            .map(|m| {
                let t = match m.at {
                    Some(b) => self.beat_time(b),
                    None => self.bar_time(m.bar),
                };
                // (the bar-grid shift: how far into a regular bar this section starts)
                let shift = m.at.map_or(0.0, |b| b.rem_euclid(bpb as f64));
                (m.name.clone(), to_frames(t).max(0.0).round() as u64, shift)
            })
            .filter(|(_, s, _)| *s < length)
            .collect();
        marks.sort_by_key(|m| m.1);
        marks.dedup_by_key(|m| m.1);
        // A few ms of lead-in before bar 1 (an .m4a decoder's silence) isn't a section:
        // the first section starts with the file.
        if let Some(m) = marks.first_mut() {
            if (m.1 as f64) < 0.1 * sample_rate as f64 {
                m.1 = 0;
            }
        }
        // Audio before the first section: the count-in (a bar or more) or a pickup.
        let lead = if marks.first().map_or(true, |m| m.1 > 0) {
            let first = marks.first().map_or(length, |m| m.1);
            let name = if first as f64 >= bar * 0.9 { "Count-in" } else { "Top" };
            marks.insert(0, (name.into(), 0, 0.0));
            Some(name)
        } else {
            None
        };
        let sections: Vec<Section> = marks
            .iter()
            .enumerate()
            .map(|(i, (name, start, _))| Section { name: name.clone(), start: *start, end: marks.get(i + 1).map_or(length, |m| m.1) })
            .collect();
        let bar_shifts: Vec<f64> = if marks.iter().any(|m| m.2 != 0.0) { marks.iter().map(|m| m.2).collect() } else { vec![] };
        let song = Song {
            name: self.name.clone(),
            sample_rate,
            bpm,
            beats_per_bar: bpb,
            offset,
            length,
            sections,
            stems: self
                .stems
                .iter()
                .map(|s| StemInfo { name: s.name.clone(), route: s.route, gain: s.gain, muted: s.muted })
                .collect(),
            guide_stem: None,
            calls: vec![],
            beat_frames,
            bar_shifts,
        };
        let items: Vec<ArrItem> = self
            .arrangement
            .iter()
            .filter_map(|b| {
                // Saved arrangements may call the lead-in "Top" or "Count-in".
                let lead_alias = lead.is_some() && (b.section == "Top" || b.section == "Count-in");
                let section = song.section_index(&b.section).or(lead_alias.then_some(0))?;
                let muted_stems = b.muted.iter().filter_map(|m| self.stems.iter().position(|s| &s.name == m)).collect();
                // The cut, by the song's own beats (so it follows tempo changes); at least a
                // beat is always left.
                let sec = &song.sections[section];
                let (b0, b1) = (song.beat_pos(sec.start as f64), song.beat_pos(sec.end as f64));
                let ca = if b.cut[0].is_finite() { b.cut[0].max(0.0) } else { 0.0 };
                let cb = if b.cut[1].is_finite() { b.cut[1].max(0.0) } else { 0.0 };
                let (ca, cb) = if b1 - b0 - ca - cb < 1.0 { (0.0, 0.0) } else { (ca, cb) };
                let fa = if ca > 0.0 { (song.beat_frame(b0 + ca).round() as u64).saturating_sub(sec.start).min(sec.len()) } else { 0 };
                let fb = if cb > 0.0 { sec.end.saturating_sub(song.beat_frame(b1 - cb).round() as u64).min(sec.len()) } else { 0 };
                let cut = (fa, fb);
                let len = sec.len().saturating_sub(fa + fb).max(1);
                let trims = b
                    .trims
                    .iter()
                    .filter_map(|t| {
                        let stem = self.stems.iter().position(|s| s.name == t.track)?;
                        let f = |beats: f64| ((beats.max(0.0) * beat).round() as u64).min(len);
                        let (start, end) = (f(t.from), f(t.to));
                        (end > start).then(|| Trim { stem, start, end, fade_in: f(t.fade_in).min(end - start), fade_out: f(t.fade_out).min(end - start) })
                    })
                    .collect();
                let semis = b.semis.clamp(-11, 11);
                let lift = ((b.lift.max(0.0) * beat).round() as u64).min(len);
                let at_beat = |beats: f64| if beats.is_finite() { (beats.max(0.0) * beat).round() as u64 } else { 0 };
                let pieces = b
                    .pieces
                    .iter()
                    .filter_map(|p| {
                        let stem = self.stems.iter().position(|s| s.name == p.track)?;
                        let (start, end) = (at_beat(p.from).min(len), at_beat(p.to).min(len));
                        let src = match p.kind.as_str() {
                            "paste" => Some(Some(at_beat(p.src?))),
                            "mute" | "delete" => Some(None),
                            _ => None,
                        }?;
                        (end > start).then_some(Piece { stem, start, end, src, muted: p.kind == "mute" })
                    })
                    .collect();
                let call = match b.guide.as_deref() {
                    None => GuideCall::Own,
                    Some("") => GuideCall::Off,
                    Some(n) => song.section_index(n).map_or(GuideCall::Own, GuideCall::From),
                };
                Some(ArrItem { section, muted_stems, trims, fade_out: None, semis, lift, cut, call, pieces })
            })
            .collect();
        let mut arr = if items.is_empty() { Arrangement::linear(&song) } else { Arrangement { items } };
        // The ending: the last block fades out early.
        if let (Some(e), Some(last)) = (self.ending, arr.items.last_mut()) {
            let len = last.span(&song).1;
            let at = ((e.at.max(0.0) * bar).round() as u64).min(len.saturating_sub(1));
            let l = ((e.bars.max(0.0) * bar).round() as u64).clamp(1, len - at);
            last.fade_out = Some((at, l));
        }
        song.validate()?;
        arr.validate(&song)?;
        Ok((song, arr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_set_keeps_its_own_copy_of_a_songs_settings() {
        let root = std::env::temp_dir().join(format!("rig-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let song = root.join("O Come");
        std::fs::create_dir_all(&song).unwrap();
        std::fs::write(song.join(FILE_NAME), r#"{"name":"O Come","bpm":318,"transpose":0}"#).unwrap();
        let (a, b) = (root.join("sets/christmas/songs"), root.join("sets/sunday/songs"));
        let pa = SongFile::path_in(Some(&a), &song);
        let pb = SongFile::path_in(Some(&b), &song);
        assert!(pa.exists() && pb.exists(), "each set starts from the song folder's settings");
        std::fs::write(&pa, r#"{"name":"O Come","bpm":318,"transpose":2}"#).unwrap();
        assert!(std::fs::read_to_string(&pb).unwrap().contains("\"transpose\":0"), "Sunday's copy isn't touched");
        assert!(std::fs::read_to_string(song.join(FILE_NAME)).unwrap().contains("\"transpose\":0"), "nor is the song folder's");
        assert_eq!(SongFile::path_in(None, &song), song.join(FILE_NAME));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_half_written_file_falls_back_to_the_last_good_one() {
        let dir = std::env::temp_dir().join(format!("rig-safe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        safe_write(&p, "{\"a\": 1}").unwrap();
        safe_write(&p, "{\"a\": 2}").unwrap();
        let ok = |t: &str| serde_json::from_str::<serde_json::Value>(t).is_ok();
        assert_eq!(read_with_backup(&p, ok).unwrap(), "{\"a\": 2}");
        std::fs::write(&p, "{\"a\": ").unwrap(); // a crash mid-write (old-style write)
        assert_eq!(read_with_backup(&p, ok).unwrap(), "{\"a\": 1}", "the backup is the version before");
        std::fs::write(&p, "").unwrap();
        assert!(read_with_backup(&p, ok).is_some(), "an emptied file falls back too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn band_parts_cover_only_what_a_player_plays() {
        let part = |n| band_part(n);
        assert_eq!(part("Drums (Live)"), Some("drums"));
        assert_eq!(part("Perc (Live)"), None);
        assert_eq!(part("Loop"), None);
        assert_eq!(part("Bass"), Some("bass"));
        assert_eq!(part("Synth Bass"), None);
        assert_eq!(part("Piano"), Some("piano"));
        assert_eq!(part("Keys 1"), None);
        assert_eq!(part("Organ"), Some("organ"));
        assert_eq!(part("EG 2"), Some("electric"));
        assert_eq!(part("AG"), Some("acoustic"));
        assert_eq!(part("Click Track"), None);
        assert_eq!(part("BGVS"), None);
    }

    #[test]
    fn sections_after_bars_of_another_meter_keep_their_exact_place() {
        // 12/8 at Live 120 (quarters) = 240 eighths a minute: a 12/8 bar is 3 s. A 6/8 bar at
        // beat 24 (quarters) puts the next section, at beat 27, 3 eighths off the regular grid.
        let info = crate::als::AlsInfo {
            bpm: Some(120.0),
            beats_per_bar: Some(12),
            meter: Some((12, 8)),
            locators: vec![(0.0, "Intro".into()), (12.0, "Verse".into()), (27.0, "Chorus".into())],
            clip: None,
            tempo_points: vec![],
            meter_points: vec![(0.0, (12, 8)), (24.0, (6, 8)), (27.0, (12, 8))],
        };
        let mut sf = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, meter_den: 4, ..Default::default() };
        assert!(sf.apply_ableton(&info, Some(120.0)));
        assert_eq!((sf.beats_per_bar, sf.meter_den, sf.bpm), (12, 8, 240.0));
        let at: Vec<Option<f64>> = sf.markers.iter().map(|m| m.at).collect();
        assert_eq!(at, vec![None, None, Some(54.0)], "{:?}", sf.markers);
        let (song, _) = sf.build(48_000, 48_000 * 30).unwrap();
        let chorus = song.sections.iter().position(|s| s.name == "Chorus").unwrap();
        assert_eq!(song.sections[chorus].start, 48_000 * 27 / 2, "beat 27 at 120 = 13.5 s");
        assert_eq!(song.bar_shift(chorus), 6.0, "54 eighths = 4 bars + 6");
        assert_eq!(song.bar_shift(0), 0.0);
    }

    #[test]
    fn a_six_eight_set_counts_eighths_and_shows_the_dotted_quarter() {
        // Live at 90 (quarters) in 6/8 = 180 eighths a minute = 60 dotted quarters: bars of 2 s.
        // Locators at beats 6 and 30 (quarters) = 4 s and 20 s = bars 3 and 11.
        let info = crate::als::AlsInfo {
            bpm: Some(90.0),
            beats_per_bar: Some(6),
            meter: Some((6, 8)),
            locators: vec![(6.0, "Verse".into()), (30.0, "Chorus".into())],
            clip: None,
            tempo_points: vec![],
            meter_points: vec![],
        };
        for folder in [Some(60.0), Some(90.0), Some(180.0), None] {
            let mut sf = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, meter_den: 4, ..Default::default() };
            sf.apply_ableton(&info, folder);
            assert_eq!((sf.beats_per_bar, sf.meter_den), (6, 8));
            assert!((sf.bpm - 180.0).abs() < 1e-9, "folder {folder:?}: grid tempo {}", sf.bpm);
            assert!((sf.bpm / sf.felt_per_beat() - 60.0).abs() < 1e-9, "shown as 60 (dotted quarter)");
            let m: Vec<(&str, u32)> = sf.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
            assert_eq!(m, [("Verse", 3), ("Chorus", 11)], "folder {folder:?}");
            assert!((sf.bar_time(3) - 4.0).abs() < 1e-6);
        }
        // a set that runs at double time (180 quarters) still gives 2 s bars with the folder's 60
        let mut fast = info.clone();
        fast.bpm = Some(180.0);
        fast.locators = vec![(12.0, "Verse".into()), (60.0, "Chorus".into())];
        let mut sf = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, meter_den: 4, ..Default::default() };
        sf.apply_ableton(&fast, Some(60.0));
        assert!((sf.bpm - 180.0).abs() < 1e-9, "{}", sf.bpm);
        // and 4/4 songs are untouched by all this
        let mut four = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, meter_den: 4, ..Default::default() };
        let mut i4 = info.clone();
        i4.meter = Some((4, 4));
        i4.beats_per_bar = Some(4);
        four.apply_ableton(&i4, Some(77.5));
        assert_eq!((four.beats_per_bar, four.meter_den, four.bpm), (4, 4, 77.5));
        assert_eq!(four.felt_per_beat(), 1.0);
    }

    #[test]
    fn set_meter_keeps_sections_where_they_are_in_the_audio() {
        // set up wrongly as 4/4 at 60 (4 s bars): sections at bars 2 and 4 = 4 s and 12 s
        let mut sf = SongFile { name: "S".into(), bpm: 60.0, beats_per_bar: 4, meter_den: 4, markers: vec![Marker { name: "A".into(), bar: 2, at: None }, Marker { name: "B".into(), bar: 4, at: None }], ..Default::default() };
        sf.set_meter(6, 8, 180.0); // 2 s bars
        let m: Vec<u32> = sf.markers.iter().map(|m| m.bar).collect();
        assert_eq!(m, [3, 7]);
    }

    #[test]
    fn reads_multitracks_folder_names() {
        assert_eq!(parse_folder_name("See a Victory-At Midnight-A-77.50bpm"), ("See a Victory".into(), Some("A".into()), Some(77.5)));
        assert_eq!(parse_folder_name("Way Maker-Bb-68bpm"), ("Way Maker".into(), Some("Bb".into()), Some(68.0)));
        assert_eq!(parse_folder_name("Goodness of God"), ("Goodness of God".into(), None, None));
    }

    #[test]
    fn finds_stems_in_a_multitracks_subfolder_and_reads_the_ableton_set() {
        let dir = std::env::temp_dir().join(format!("rig-mt-{}", std::process::id())).join("See a Victory-At Midnight-A-77.50bpm");
        std::fs::create_dir_all(dir.join("MultiTracks")).unwrap();
        std::fs::create_dir_all(dir.join("Ableton Project Info")).unwrap();
        for f in ["Drums.wav", "Click.wav", "Guide.wav", "._Drums.wav"] {
            std::fs::write(dir.join("MultiTracks").join(f), b"x").unwrap();
        }
        std::fs::write(dir.join("Album.jpg"), b"x").unwrap();
        std::fs::write(dir.join("MultiTrack.als"), r#"<Ableton><LiveSet><Locators><Locators>
            <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
            <Locator Id="1"><Time Value="16" /><Name Value="Verse" /></Locator>
            <Locator Id="2"><Time Value="48" /><Name Value="Chorus" /></Locator>
            <Locator Id="3"><Time Value="80" /><Name Value="Chorus" /></Locator>
            </Locators></Locators><Tempo><LomId Value="0" /><Manual Value="77.5" /></Tempo><Numerator Value="4" /></LiveSet></Ableton>"#).unwrap();
        let sf = SongFile::scan(&dir, 10).unwrap();
        assert_eq!(sf.name, "See a Victory");
        assert_eq!(sf.key, "A");
        assert_eq!(sf.bpm, 77.5);
        let files: Vec<&str> = sf.stems.iter().map(|s| s.file.as_str()).collect();
        assert_eq!(files, ["MultiTracks/Click.wav", "MultiTracks/Guide.wav", "MultiTracks/Drums.wav"]);
        assert_eq!(sf.markers_from.as_deref(), Some("ableton"));
        let m: Vec<(&str, u32)> = sf.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
        assert_eq!(m, [("Intro", 1), ("Verse", 5), ("Chorus 1", 13), ("Chorus 2", 21)]);
        // picking the MultiTracks folder itself works too
        let sf2 = SongFile::scan(&dir.join("MultiTracks"), 10).unwrap();
        assert_eq!(sf2.name, "See a Victory");
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

    #[test]
    fn double_time_ableton_set_lands_on_the_real_bar_grid() {
        // Live runs at 155 (eighth-note click) for a 77.5 BPM song. The clip starts at
        // arrangement beat 0, 0.1 s into the audio.
        let info = crate::als::AlsInfo {
            bpm: Some(155.0),
            beats_per_bar: Some(4),
            meter: Some((4, 4)),
            locators: vec![(16.0, "Intro".into()), (48.0, "Verse".into()), (80.0, "Build".into()), (112.0, "Chorus".into())],
            clip: Some(crate::als::ClipTiming { time: 0.0, start: 0.0, warped: true, warp: vec![(0.0, 0.1), (155.0, 60.1)] }),
            tempo_points: vec![],
            meter_points: vec![],
        };
        let mut sf = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, ..Default::default() };
        sf.apply_ableton(&info, Some(77.5));
        assert_eq!(sf.bpm, 77.5);
        assert!((sf.offset_ms - 100.0).abs() < 0.5, "offset {}", sf.offset_ms);
        let m: Vec<(&str, u32)> = sf.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
        assert_eq!(m, [("Intro", 3), ("Verse", 7), ("Chorus", 15)]);
        // every section is a whole number of bars on the 77.5 grid
        let (song, _) = sf.build(48_000, 48_000 * 60).unwrap();
        let bar = song.frames_per_bar();
        for s in &song.sections[1..song.sections.len() - 1] {
            let bars = s.len() as f64 / bar;
            assert!((bars - bars.round()).abs() * bar < 1.5, "{} is {bars} bars (more than a sample off)", s.name);
        }
    }

    #[test]
    fn tempo_change_scales_section_positions() {
        let mut sf = SongFile { name: "S".into(), bpm: 60.0, beats_per_bar: 4, offset_ms: 1000.0, markers: vec![Marker { name: "A".into(), bar: 1, at: None }, Marker { name: "B".into(), bar: 3, at: None }], ..Default::default() };
        sf.target_bpm = Some(120.0); // twice as fast: half the length
        let (song, _) = sf.build(1000, 9000).unwrap();
        assert_eq!(song.bpm, 120.0);
        assert_eq!(song.sections[1].start, 500, "downbeat moves from 1.0 s to 0.5 s");
        assert_eq!(song.sections[2].start, 500 + 4000);
    }

    #[test]
    fn tracks_are_ordered_like_a_band() {
        let mut v = vec!["BGV", "EG 2", "Keys 1", "Alto", "Bass", "Drums (Live)", "FX", "Click Track", "Perc Loop", "EG 10", "Strings", "AG", "Guide", "Choir", "Pad", "Synth Bass", "Rhodes"];
        v.sort_by_key(|n| stem_sort_key(n));
        assert_eq!(v, ["Click Track", "Guide", "Drums (Live)", "Perc Loop", "Bass", "Synth Bass", "AG", "EG 2", "EG 10", "Keys 1", "Pad", "Rhodes", "Strings", "Alto", "BGV", "Choir", "FX"]);
    }

    #[test]
    fn finds_bpm_in_names() {
        assert_eq!(bpm_in("Way Maker 68 BPM"), Some(68.0));
        assert_eq!(bpm_in("click_72bpm.wav"), Some(72.0));
        assert_eq!(bpm_in("BPM 140 - Drums"), Some(140.0));
        assert_eq!(bpm_in("Drums.wav"), None);
    }

    #[test]
    fn markers_and_blocks_become_engine_data() {
        let sf = SongFile {
            name: "S".into(),
            bpm: 60.0,
            beats_per_bar: 4,
            meter_den: 4,
            offset_ms: 500.0,
            key: "D".into(),
            click: true,
            click_div: 1,
                click_mix: Default::default(),
            markers: vec![Marker { name: "Verse".into(), bar: 1, at: None }, Marker { name: "Chorus".into(), bar: 3, at: None }],
            stems: vec![StemFile { file: "Drums.wav".into(), name: "Drums".into(), route: Route::Pair(0), gain: 1.0, muted: false }],
            arrangement: vec![
                Block { section: "Chorus".into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] },
                Block { section: "Verse".into(), muted: vec!["Drums".into()], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] },
                Block { section: "Missing".into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] },
            ],
            markers_from: None,
                transpose: 0,
                keep_pitch: vec![],
                follow_key: vec![],
                target_bpm: None,
                setup: SETUP_VERSION,
                grid_version: 0,
                tempo_from_set: false,
                guide_read: false,
                transition: Transition::default(),
                ending: None,
                beat_times: vec![],
                bus_mix: Default::default(),
        };
        let (song, arr) = sf.build(1000, 20_000).unwrap();
        let names: Vec<&str> = song.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Top", "Verse", "Chorus"], "pickup before the first downbeat becomes Top");
        assert_eq!(song.sections[1].start, 500);
        assert_eq!(song.sections[2].start, 8500);
        assert_eq!(song.sections[2].end, 20_000);
        assert_eq!(arr.items.len(), 2, "unknown section names are skipped");
        assert_eq!(arr.items[1].muted_stems, vec![0]);

        // Trims are in beats from the block's start; the ending fades the last block.
        let mut sf = sf;
        sf.arrangement[1].trims.push(TrimSpec { track: "Drums".into(), from: 2.0, to: 6.0, fade_in: 1.0, fade_out: 0.0 });
        sf.arrangement[1].trims.push(TrimSpec { track: "Nobody".into(), from: 0.0, to: 1.0, fade_in: 0.0, fade_out: 0.0 });
        sf.ending = Some(Ending { at: 1.0, bars: 0.5 });
        let (_, arr) = sf.build(1000, 20_000).unwrap();
        assert_eq!(arr.items[1].trims, vec![Trim { stem: 0, start: 2000, end: 6000, fade_in: 1000, fade_out: 0 }], "unknown tracks are skipped");
        assert_eq!(arr.items[1].fade_out, Some((4000, 2000)), "the ending is on the last block");
        assert_eq!(arr.items[0].fade_out, None);
        // A block with a beat cut off its end and half a beat off its start (60 BPM, SR
        // 1000): it plays 500..7500 of its section; a cut that would leave less than a beat
        // is ignored.
        sf.arrangement[0].cut = [0.5, 1.0];
        let (song2, arr) = sf.build(1000, 20_000).unwrap();
        assert_eq!(arr.items[0].cut, (500, 1000));
        assert_eq!(arr.items[0].span(&song2), (song2.sections[2].start + 500, song2.sections[2].len() - 1500));
        sf.arrangement[0].cut = [6.0, 6.0];
        assert_eq!(sf.build(1000, 20_000).unwrap().1.items[0].cut, (0, 0));
        assert!(serde_json::to_string(&sf.arrangement[1]).unwrap().find("cut").is_none(), "no cut, nothing saved");
        sf.arrangement[0].cut = [0.0; 2];
        // The guide's call before a block: its own, another section's, or none.
        sf.arrangement[0].guide = Some("Verse".into());
        assert_eq!(sf.build(1000, 20_000).unwrap().1.items[0].call, GuideCall::From(1));
        sf.arrangement[0].guide = Some(String::new());
        assert_eq!(sf.build(1000, 20_000).unwrap().1.items[0].call, GuideCall::Off);
        sf.arrangement[0].guide = Some("Nowhere".into());
        assert_eq!(sf.build(1000, 20_000).unwrap().1.items[0].call, GuideCall::Own, "a section that's gone: its own call");
        sf.arrangement[0].guide = None;
        // Pieces: muted, deleted and pasted (beats; 60 BPM at SR 1000). Unknown tracks and
        // kinds are skipped.
        sf.arrangement[0].pieces = vec![
            PieceSpec { track: "Drums".into(), from: 1.0, to: 2.0, kind: "mute".into(), src: None },
            PieceSpec { track: "Drums".into(), from: 3.0, to: 4.0, kind: "delete".into(), src: None },
            PieceSpec { track: "Drums".into(), from: 5.0, to: 6.0, kind: "paste".into(), src: Some(0.5) },
            PieceSpec { track: "Nobody".into(), from: 1.0, to: 2.0, kind: "mute".into(), src: None },
            PieceSpec { track: "Drums".into(), from: 1.0, to: 2.0, kind: "explode".into(), src: None },
        ];
        let p = sf.build(1000, 20_000).unwrap().1.items[0].pieces.clone();
        assert_eq!(p, vec![
            Piece { stem: 0, start: 1000, end: 2000, src: None, muted: true },
            Piece { stem: 0, start: 3000, end: 4000, src: None, muted: false },
            Piece { stem: 0, start: 5000, end: 6000, src: Some(500), muted: false },
        ]);
        sf.arrangement[0].pieces.clear();
        // An old song file (no transition, no ending, no trims) still loads.
        let old: SongFile = serde_json::from_str(r#"{"name":"S","bpm":60,"beats_per_bar":4,"click":false,"markers":[],"stems":[],"arrangement":[{"section":"Verse","muted":[]}]}"#).unwrap();
        assert_eq!(old.transition, Transition::default());
        assert_eq!(old.ending, None);
    }

    #[test]
    fn scan_builds_defaults_and_routes_cues_to_in_ears() {
        let dir = std::env::temp_dir().join(format!("rig-scan-{} 72 BPM", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["Drums.wav", "Click.wav", "Guide.wav", "notes.txt"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let sf = SongFile::scan(&dir, 10).unwrap();
        assert_eq!(sf.bpm, 72.0);
        assert!(!sf.click, "song has its own click stem");
        let names: Vec<&str> = sf.stems.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Click", "Guide", "Drums"]);
        assert_eq!(sf.stems[0].route, Route::Pair(2));
        assert_eq!(sf.stems[2].route, Route::Pair(0));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn effects_keep_their_pitch_unless_told_otherwise() {
        for n in ["FX", "Vox FX", "SFX 2", "Risers", "Impact", "Noise Sweep", "Vocal Effects"] {
            assert!(is_fx(n), "{n}");
        }
        for n in ["Keys 1", "Pad", "Bass", "Effie Vocal", "Atmos", "Fixed Synth"] {
            assert!(!is_fx(n), "{n}");
        }
        let mut f = SongFile {
            name: "S".into(),
            bpm: 120.0,
            beats_per_bar: 4,
            meter_den: 4,
            offset_ms: 0.0,
            key: "E".into(),
            click: true,
            click_div: 1,
                click_mix: Default::default(),
            markers: vec![],
            stems: vec![],
            arrangement: vec![],
            markers_from: None,
            transpose: 2,
            keep_pitch: vec![],
            follow_key: vec![],
            target_bpm: None,
            setup: SETUP_VERSION,
            grid_version: 0,
            tempo_from_set: false,
            guide_read: false,
            transition: Transition::default(),
            ending: None,
            beat_times: vec![],
            bus_mix: Default::default(),
        };
        assert!(f.keeps_pitch("Click Track") && f.keeps_pitch("Guide") && f.keeps_pitch("Vox FX"));
        assert!(!f.keeps_pitch("Keys 1"));
        f.follow_key.push("Vox FX".into());
        f.keep_pitch.push("Keys 1".into());
        assert!(!f.keeps_pitch("Vox FX") && f.keeps_pitch("Keys 1"));
        assert!(f.keeps_pitch("Click Track"), "the click never follows the key");
    }
}
