// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod als;
mod apc;
mod assistant;
mod audio;
mod clicksong;
mod decode;
mod guide;
mod kit;
mod metronome;
mod midi_io;
mod recover;
mod render_cache;
mod model;
mod pads;
mod preflight;
mod sets;
mod songfile;
mod stretch;
mod transition;

use audio::{OpenOutput, Output, OutputInfo, ToAudio};
use rig_engine::midi::{self, Action, Binding, Event, MidiMap};
use rig_engine::{stem_role, Arrangement, Command, Engine, Quantize, Role, Route, Snapshot, Song, StemAudio};
use serde::{Deserialize, Serialize};
use songfile::{Block, Ending, Marker, PadStart, SongFile, TrimSpec, Transition};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::UpdaterExt;

/* ---------------- state ---------------- */

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    output: Option<String>,
    midi: Option<String>,
    setlist: Vec<PathBuf>,
    current: Option<usize>,
    quantize: Quantize,
    count_in: bool,
    click_gain: f32,
    click_route: Option<Route>,
    /// The master fader: everything the app sends out.
    master_gain: f32,
    /// How jumps blend: inside a song (the music you leave rings out, see SetJoinTail)
    /// and when you cut to another song mid-song (the old one fades under the new).
    blend: Blend,
    /// Smooth transitions announce where they're going in the guide output.
    #[serde(default = "default_true")]
    announce: bool,
    /// Settings format; older settings are migrated on load.
    version: u32,
    /// Folder of pad files, one per key.
    pads_folder: Option<PathBuf>,
    /// Every pad sound added (one folder each); `pads_folder` is the one in use.
    pad_sounds: Vec<PadSound>,
    pad_level: f32,
    pad_route: Option<Route>,
    /// The free click's last tempo and meter.
    free_click_bpm: f64,
    free_click_bpb: u32,
    /// The free click's subdivision (clicks per beat).
    #[serde(default = "one_u32")]
    free_click_div: u32,
    /// The audio interface whose routing is in use (click_route, pad_route, bus outputs).
    routing_device: Option<String>,
    /// Routing remembered for every other interface, by name.
    device_routing: std::collections::BTreeMap<String, DeviceRouting>,
    /// Outputs on the interface in use (not saved; set when it opens).
    #[serde(skip)]
    out_channels: usize,
    /// 0.5.0's per-group buses (read once to carry their settings over; never written).
    #[serde(skip_serializing)]
    buses: Vec<Bus>,
    /// The buses, in track-list order. Shared by every song.
    bus_list: Vec<Bus>,
    /// Band tonight: the parts played live (songfile::BAND_PARTS). Their tracks are muted
    /// in every song, without touching each song's own mix.
    band: Vec<String>,
    /// The Drummer: level, tempo and feel when it plays on its own, how hard it plays.
    drum: DrumSettings,
    /// The saved set that's open (see sets.rs); its songs are `setlist`.
    set_id: Option<String>,
    /// The Drummer is playing over a song: the song's drums and percussion are quiet.
    #[serde(skip)]
    drummer_over_song: bool,
    /// Tracks moved to a bus by hand, by track name (lowercase) -> bus id.
    /// Applies to that track name in every song.
    bus_of_track: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct DrumSettings {
    gain: f32,
    /// Tempo, beats per bar and 6/8 feel when there's no song playing.
    bpm: f64,
    beats: u32,
    compound: bool,
    intensity: f32,
    half: bool,
}

impl Default for DrumSettings {
    fn default() -> Self {
        DrumSettings { gain: 0.9, bpm: 72.0, beats: 4, compound: false, intensity: 0.5, half: false }
    }
}

fn one_u32() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

/// How jumps blend (Setup → Blend).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
enum Blend {
    /// Straight cut (a 5 ms fade so it doesn't click).
    Cut,
    /// About a third of a second.
    #[default]
    Short,
    Beat,
    Bar,
}

/// The blend length in frames for a loaded song, at its playing tempo.
fn blend_frames(b: Blend, l: &Loaded) -> u64 {
    match b {
        Blend::Cut => 0,
        Blend::Short => (l.sample_rate as f64 * 0.3) as u64,
        Blend::Beat => l.song.frames_per_beat().round() as u64,
        Blend::Bar => l.song.frames_per_bar().round() as u64,
    }
}

/// A block's place in the engine's arrangement, from its place in the song file's
/// (blocks naming a section the song doesn't have are skipped by the engine).
fn arr_index(l: &Loaded, file_index: usize) -> Option<usize> {
    let known = |b: &Block| l.song.sections.iter().any(|s| s.name == b.section);
    if !l.file.arrangement.get(file_index).is_some_and(known) {
        return None;
    }
    Some(l.file.arrangement[..file_index].iter().filter(|b| known(b)).count())
}

/// Where a medley leaves this song (None = the end).
fn medley_exit(l: &Loaded) -> Option<usize> {
    let t = l.file.transition;
    if t.mode == songfile::TransitionMode::Stop {
        return None;
    }
    t.leave_after.and_then(|i| arr_index(l, i))
}

/// A pad sound: a folder with one file per key.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct PadSound {
    name: String,
    folder: PathBuf,
}

impl Settings {
    /// Settings from before pad sounds: the one pads folder becomes the first sound.
    fn ensure_pad_sounds(&mut self) {
        if let Some(f) = self.pads_folder.clone() {
            if !self.pad_sounds.iter().any(|s| s.folder == f) {
                self.pad_sounds.push(PadSound { name: pad_sound_name(&f), folder: f });
            }
        }
    }
}

fn pad_sound_name(f: &Path) -> String {
    f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Pads".into())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct Bus {
    id: String,
    name: String,
    gain: f32,
    muted: bool,
    /// Where the bus's tracks go; None = each track uses its own output.
    route: Option<Route>,
    /// Made with "New bus" (can be deleted).
    custom: bool,
}

impl Default for Bus {
    fn default() -> Self {
        Bus { id: String::new(), name: String::new(), gain: 1.0, muted: false, route: None, custom: false }
    }
}

/// Highest fader level: +10 dB (the output limiter keeps it from clipping).
const MAX_GAIN: f32 = 3.1623;
/// Highest bus level: 0 dB (0.21.7). A bus fader all the way up is exactly where it
/// started, on screen and on the controller. Older mixes saved above 0 dB play at 0 dB.
const BUS_MAX: f32 = 1.0;

/// The built-in buses and the track groups (songfile::stem_category) that go to each.
const DEFAULT_BUSES: [(&str, &str, &[u8]); 9] = [
    ("cues", "Click", &[0]),
    ("guide", "Guide", &[]),
    ("drums", "Drums & percussion", &[1, 2]),
    ("bass", "Bass", &[3]),
    ("guitars", "Guitars", &[4]),
    ("keys", "Keys", &[5]),
    ("other", "Other instruments", &[6]),
    ("vocals", "Vocals", &[7]),
    ("fx", "FX", &[8]),
];

impl Settings {
    /// Makes sure every built-in bus exists, carrying over 0.5.0's per-group settings.
    fn ensure_buses(&mut self) {
        // 0.14: the click track gets its own fader. The old "Click & guide" bus becomes
        // "Click", and a new "Guide" bus starts from its level, mute and output.
        let cues = self.bus_list.iter().find(|b| b.id == "cues").cloned();
        if let Some(c) = self.bus_list.iter_mut().find(|b| b.id == "cues" && b.name == "Click & guide") {
            c.name = "Click".into();
        }
        if let (Some(c), false) = (cues, self.bus_list.iter().any(|b| b.id == "guide")) {
            let at = self.bus_list.iter().position(|b| b.id == "cues").map_or(0, |p| p + 1);
            self.bus_list.insert(at, Bus { id: "guide".into(), name: "Guide".into(), gain: c.gain, muted: c.muted, route: c.route, custom: false });
        }
        for (i, (id, name, cats)) in DEFAULT_BUSES.iter().enumerate() {
            // Settings from 0.5.0 had one entry per group: copy them over.
            if let (Some(old), Some(b)) = (cats.first().and_then(|c| self.buses.get(*c as usize)).cloned(), self.bus_list.iter_mut().find(|b| b.id == *id)) {
                b.gain = old.gain;
                b.muted = old.muted;
                b.route = old.route;
            }
            if !self.bus_list.iter().any(|b| b.id == *id) {
                let old = cats.first().and_then(|c| self.buses.get(*c as usize)).cloned().unwrap_or_default();
                let b = Bus { id: id.to_string(), name: name.to_string(), gain: old.gain, muted: old.muted, route: old.route, custom: false };
                let at = self.bus_list.iter().take_while(|x| !x.custom && DEFAULT_BUSES.iter().position(|d| d.0 == x.id).map_or(false, |p| p < i)).count();
                self.bus_list.insert(at.min(self.bus_list.len()), b);
            }
        }
        self.buses.clear();
    }
    /// The bus a track belongs to: its hand-picked bus, else its group's built-in bus.
    fn bus_id_for(&self, track: &str) -> String {
        if let Some(id) = self.bus_of_track.get(&track.to_ascii_lowercase()) {
            if self.bus_list.iter().any(|b| &b.id == id) {
                return id.clone();
            }
        }
        let c = songfile::stem_category(track);
        if c == 0 && !track.to_ascii_lowercase().contains("click") {
            return "guide".into(); // the guide has its own fader
        }
        DEFAULT_BUSES.iter().find(|d| d.2.contains(&c)).map_or("other", |d| d.0).to_string()
    }
    fn bus_for(&self, track: &str) -> Bus {
        let id = self.bus_id_for(track);
        self.bus_list.iter().find(|b| b.id == id).cloned().unwrap_or_default()
    }
    fn bus_mut(&mut self, id: &str) -> Option<&mut Bus> {
        self.bus_list.iter_mut().find(|b| b.id == id)
    }
}

/// One interface's outputs: click, pad and bus outputs (None = the default for it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct DeviceRouting {
    click_route: Option<Route>,
    pad_route: Option<Route>,
    bus_routes: std::collections::BTreeMap<String, Route>,
}

impl Settings {
    /// Makes `device`'s routing the one in use: the current interface's routing is kept
    /// for when it comes back, and `device` gets what it had last time (or the
    /// defaults for its outputs). Returns true if anything changed.
    fn switch_device(&mut self, device: &str) -> bool {
        if self.routing_device.as_deref() == Some(device) {
            return false;
        }
        let live = DeviceRouting {
            click_route: self.click_route,
            pad_route: self.pad_route,
            bus_routes: self.bus_list.iter().filter_map(|b| b.route.map(|r| (b.id.clone(), r))).collect(),
        };
        match self.routing_device.take() {
            Some(old) => {
                self.device_routing.insert(old, live);
            }
            // The first interface the app remembers keeps the routing set up so far.
            None => {
                self.routing_device = Some(device.to_string());
                return false;
            }
        }
        let next = self.device_routing.get(device).cloned().unwrap_or_default();
        self.click_route = next.click_route;
        self.pad_route = next.pad_route;
        for b in self.bus_list.iter_mut() {
            b.route = next.bus_routes.get(&b.id).copied();
        }
        self.routing_device = Some(device.to_string());
        true
    }
}

impl Settings {
    /// Where a bus goes. Routing is by bus only: every track goes where its bus goes.
    /// Not set: Click & guide to the in-ears (3-4 on an interface with 4+ outputs), the
    /// rest to 1-2.
    fn bus_route(&self, id: &str) -> Route {
        match self.bus_list.iter().find(|b| b.id == id).and_then(|b| b.route) {
            Some(r) => r,
            None if id == "guide" => self.bus_route("cues"), // with the click unless set apart
            None if id == "cues" => songfile::default_route("click", self.out_channels),
            None => Route::Pair(0),
        }
    }
}

/// What the engine plays for a stem once its bus is applied: (gain, muted, route).
/// The bus level and mute come from the song's own mix when it has one for that bus.
fn effective(settings: &Settings, file: &SongFile, st: &songfile::StemFile) -> (f32, bool, Route) {
    let id = settings.bus_id_for(&st.name);
    let b = settings.bus_for(&st.name);
    let (g, m) = file.bus_mix.get(&id).map_or((b.gain, b.muted), |l| (l.gain, l.muted));
    (st.gain * g.min(BUS_MAX), st.muted || m || settings.plays_live(&st.name), settings.bus_route(&id))
}

impl Settings {
    /// The band plays this track's part live tonight.
    fn plays_live(&self, track: &str) -> bool {
        songfile::band_part(track).map_or(false, |p| self.band.iter().any(|b| b == p)) || (self.drummer_over_song && matches!(songfile::stem_category(track), 1 | 2))
    }
}

/// Sends every stem's bus-applied level, mute and output to the engine.
fn push_mix(core: &Core, settings: &Settings, file: &SongFile) {
    for (i, st) in file.stems.iter().enumerate() {
        let (g, m, r) = effective(settings, file, st);
        core.send(Command::SetStemGain(i, g));
        core.send(Command::SetStemMute(i, m));
        core.send(Command::SetStemRoute(i, r));
    }
}

impl Default for Settings {
    fn default() -> Self {
        let mut s = Settings {
            output: None,
            midi: None,
            setlist: vec![],
            current: None,
            quantize: Quantize::Bar,
            count_in: false,
            click_gain: 0.8,
            click_route: None,
            master_gain: 1.0,
            blend: Blend::Short,
            announce: true,
            version: 1,
            pads_folder: None,
            pad_sounds: vec![],
            pad_level: 0.6,
            pad_route: None,
            free_click_bpm: 120.0,
            free_click_bpb: 4,
            free_click_div: 1,
            routing_device: None,
            device_routing: Default::default(),
            out_channels: 2,
            buses: vec![],
            bus_list: vec![],
            band: vec![],
            drum: DrumSettings::default(),
            set_id: None,
            drummer_over_song: false,
            bus_of_track: Default::default(),
        };
        s.ensure_buses();
        s
    }
}

struct Loaded {
    folder: PathBuf,
    file: SongFile,
    song: Song,
    arr: Arrangement,
    stems: Vec<StemAudio>,
    sample_rate: u32,
    length: u64,
    /// Waveform overview per stem: one byte (0-255) per 10 ms, base64.
    peaks: Vec<String>,
    /// The song in the other keys its blocks modulate to.
    layers: Vec<rig_engine::KeyLayer>,
}

const PEAKS_PER_SEC: u32 = 100;

fn peaks(a: &StemAudio, sr: u32) -> String {
    use base64::Engine as _;
    let hop = (sr / PEAKS_PER_SEC).max(1) as usize;
    let ch = a.channels.max(1);
    let n = (a.frames() as usize) * ch;
    let out: Vec<u8> = a.data[..n].chunks(hop * ch).map(|c| (c.iter().fold(0f32, |m, x| m.max(x.abs())).min(1.0) * 255.0).round() as u8).collect();
    base64::engine::general_purpose::STANDARD.encode(out)
}

/// Shared with the MIDI and hold-timer threads.
struct Core {
    output: Mutex<Option<Output>>,
    status: Arc<Mutex<Option<Snapshot>>>,
    /// Counts handoffs to the next song done by the audio thread.
    segues: Arc<AtomicU64>,
    /// The free click is running (the audio thread stops it when a song starts).
    metro_on: Arc<AtomicBool>,
    /// The open audio device reported itself gone (unplugged).
    audio_failed: Arc<AtomicBool>,
    /// Peak level of each stem since the screen last asked (meters).
    levels: Arc<Mutex<[f32; 64]>>,
    /// The master fader's level (f32 bits), read by the audio thread every block.
    master: Arc<std::sync::atomic::AtomicU32>,
    /// Waiting for the chosen audio interface / MIDI controller to come back.
    audio_lost: AtomicBool,
    midi_lost: AtomicBool,
    map: Mutex<MidiMap>,
    /// What the Drummer is doing (written by the audio thread).
    drum: Arc<Mutex<audio::DrumState>>,
    /// The last MIDI message received: when (ms since start) and what it was.
    midi_last: Mutex<Option<(u64, [u8; 3], usize)>>,
    /// Controller faders' soft takeover: (last position, level they set).
    pickup: Mutex<std::collections::HashMap<String, (Option<f32>, Option<f32>)>>,
    config_dir: PathBuf,
    data_dir: PathBuf,
    start: Instant,
}

impl Core {
    fn send(&self, c: Command) -> bool {
        self.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map_or(false, |o| o.send(ToAudio::Cmd(c)))
    }
    fn snapshot(&self) -> Option<Snapshot> {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn playing(&self) -> bool {
        self.snapshot().map_or(false, |s| s.playing)
    }
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn save_map(&self) {
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner()).clone();
        write_json(&self.config_dir.join("midi.json"), &map);
    }
}

struct AppState {
    core: Arc<Core>,
    song: Mutex<Option<Loaded>>,
    settings: Mutex<Settings>,
    midi: Mutex<Option<midi_io::MidiPort>>,
    pad_on: Mutex<bool>,
    /// Pitch class of the pad loaded on the audio thread.
    pad_key: Mutex<Option<u8>>,
    /// The next song in the set, loaded ahead so switching (or a segue) is instant.
    next: Mutex<NextSong>,
    /// Handoffs already applied to `song` (see Core::segues).
    seen_segues: AtomicU64,
    /// The pad was brought in automatically for this song's ending.
    pad_auto: AtomicBool,
    /// A song to cut to on the next bar while the current one plays (set list place).
    jump_to: Mutex<Option<usize>>,
    /// The pad carried over from the last song by a manual switch: it keeps its key
    /// until play, then follows the new song.
    pad_hold: AtomicBool,
    /// The song's "after this song" action has been done for this stop.
    after_done: AtomicBool,
    /// The song's pad start (see PadStart): 0 waiting, 1 brought in by the start, 2 done.
    pad_start: std::sync::atomic::AtomicU8,
    /// The master level at the last status (to save a controller move once it settles).
    master_seen: std::sync::atomic::AtomicU32,
    /// A pad key picked on the Live page (None = the song's key). Back to the song's key
    /// when the song changes.
    pad_choice: Mutex<Option<u8>>,
    /// The block that was playing when the audio interface dropped out.
    resume: Mutex<Option<usize>>,
    /// The last session written (see Session).
    session: Mutex<Session>,
    /// After a crash: the song and block it was playing, picked up when that song loads.
    recovered: Mutex<Option<(PathBuf, usize)>>,
    /// Said once on screen when the set was picked back up.
    resumed: Mutex<Option<String>>,
    /// The Drummer's kit at the output rate (kept to hand it to a new audio stream), whether
    /// it's being downloaded, and the last taps for tap tempo.
    drum_kit: Mutex<Option<(u32, rig_engine::drummer::Kit)>>,
    drum_loading: AtomicBool,
    drum_taps: Mutex<Vec<u64>>,
    /// Saves waiting to be written (see `saver`).
    save_song_due: AtomicBool,
    save_settings_due: AtomicBool,
    /// The modulation last seen playing (semitones), so the pad follows it once.
    mod_semis: std::sync::atomic::AtomicI32,
    /// The APC mini's lights: its output port and what it's showing.
    lights: Mutex<Option<(midir::MidiOutputConnection, Option<Vec<apc::Light>>)>>,
}

impl AppState {
    fn write_session(&self, next: Session) {
        let mut cur = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if *cur != next {
            write_json(&self.core.config_dir.join("session.json"), &next);
            *cur = next;
        }
    }
}

/// Where the set was, written while it plays, so a crash mid-song comes back to the same
/// song and block. `clean` is set when the app quits normally.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Session {
    song: Option<PathBuf>,
    item: usize,
    playing: bool,
    clean: bool,
}

impl Session {
    /// What to pick back up after the last run: the song and block it was playing, if
    /// the app didn't quit normally.
    fn recovered(&self) -> Option<(PathBuf, usize)> {
        (!self.clean && self.playing).then(|| self.song.clone()).flatten().map(|p| (p, self.item))
    }
}

/// Everything a smooth transition needs, prepared off the audio thread (see transition.rs).
struct Prepared {
    sig: String,
    /// The block the next song comes in at.
    entry: usize,
    prelude: Option<rig_engine::Prelude>,
    /// The reverb wash (audio, output, frames before the change it starts).
    wash: Option<(StemAudio, Route, u64)>,
    /// The spoken cue (audio, output, level, frames before the change it starts).
    cue: Option<(StemAudio, Route, f32, u64)>,
    /// The last song's settle: over how many frames, down to what gain.
    settle: (u64, f32),
    /// How long the last song's sustained parts ring on.
    ring: u64,
}

/// One song's audio and mix, for preparing a transition.
struct Side {
    stems: Vec<StemAudio>,
    names: Vec<String>,
    gains: Vec<f32>,
    routes: Vec<Route>,
    song: Song,
    arr: Arrangement,
}

fn side(settings: &Settings, l: &Loaded) -> Side {
    let mix: Vec<_> = l.file.stems.iter().map(|st| effective(settings, &l.file, st)).collect();
    Side {
        stems: l.stems.clone(),
        names: l.file.stems.iter().map(|s| s.name.clone()).collect(),
        gains: mix.iter().map(|(g, m, _)| if *m { 0.0 } else { *g }).collect(),
        routes: mix.iter().map(|(_, _, r)| *r).collect(),
        song: l.song.clone(),
        arr: l.arr.clone(),
    }
}

/// Count-ins and pickups: a smooth transition comes in at the first block after them.
fn lead_in(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("count") || n.contains("pickup") || n == "top"
}

/// Where the next song comes in: the medley's entry, else its first real block.
fn entry_item(l: &Loaded, enter_at: Option<usize>) -> usize {
    if let Some(k) = enter_at.and_then(|i| arr_index(l, i)) {
        return k;
    }
    (0..l.arr.items.len()).find(|&k| !lead_in(&l.song.sections[l.arr.items[k].section].name)).unwrap_or(0)
}

/// Where the current song ends, as a source frame: its medley exit, else its last block.
fn exit_src(l: &Loaded) -> Option<u64> {
    let k = medley_exit(l).or_else(|| l.arr.items.len().checked_sub(1))?;
    let it = &l.arr.items[k];
    let (start, blen) = it.span(&l.song);
    let len = it.fade_out.map_or(blen, |(s, f)| blen.min(s + f));
    Some(start + len)
}

/// Builds a smooth transition from `cur` (ending at `exit`, a source frame; None for a
/// cut, where the moment isn't known yet) into `next` at block `entry`.
#[allow(clippy::too_many_arguments)]
fn prepare(sig: String, cur: Side, exit: Option<u64>, cur_bpm: f64, next: Side, entry: usize, title: String, announce: bool, fallback_cue: Route, sr: u32, cache: PathBuf) -> Prepared {
    let cview: Vec<(&StemAudio, &str, f32)> = (0..cur.stems.len()).map(|i| (&cur.stems[i], cur.names[i].as_str(), cur.gains[i])).collect();
    let nview: Vec<(&StemAudio, &str, f32)> = (0..next.stems.len()).map(|i| (&next.stems[i], next.names[i].as_str(), next.gains[i])).collect();
    let beat_out = (sr as f64 * 60.0 / cur_bpm.max(20.0)).round() as u64;
    let bar_out = beat_out * cur.song.beats_per_bar.max(1) as u64;
    let (sec_start, sec_len) = next.arr.items[entry].span(&next.song);
    let sec = rig_engine::Section { name: String::new(), start: sec_start, end: sec_start + sec_len };
    let to_bpm = next.song.bpm_at(sec.start as f64);
    let beat_src = sr as f64 * 60.0 / to_bpm.max(20.0);
    // The tempo glide: hold the last song's tempo two bars, ease in by the first guide call.
    let prelude = ((cur_bpm - to_bpm).abs() > 0.25).then(|| {
        let first_call = next.song.calls.iter().flatten().map(|(s, _)| *s).filter(|s| *s as f64 > sec.start as f64 + beat_src / 2.0).min();
        let to_call = first_call.map(|s| (s - sec.start) as f64 / beat_src);
        let g = transition::plan_glide(beat_src, next.song.beats_per_bar, to_call, sec.len() as f64 / beat_src);
        let mut p = transition::prelude(&next.stems, sr, entry, sec.start, beat_src, cur_bpm, to_bpm, g);
        // Its pads and keys swell in over the first beat, under the wash (as in the B3 test).
        let swell = beat_out as usize;
        for (i, a) in p.stems.iter_mut().enumerate() {
            if stem_role(&next.names[i]) == Role::Sustain {
                let ch = a.channels.max(1);
                let mut d = a.data.to_vec();
                for f in 0..swell.min(d.len() / ch) {
                    let w = (f as f32 / swell as f32 * std::f32::consts::FRAC_PI_2).sin();
                    d[f * ch..(f + 1) * ch].iter_mut().for_each(|v| *v *= w);
                }
                *a = StemAudio { channels: ch, data: d.into() };
            }
        }
        p
    });
    // Settle and wash: only where the last song's end is known (not a cut).
    let (settle, wash) = match exit {
        Some(x) => {
            let out_db = transition::mix_db(&cview, x.saturating_sub(bar_out), bar_out);
            let in_db = transition::mix_db(&nview, sec.start, (2.0 * beat_src * next.song.beats_per_bar as f64) as u64);
            let g = transition::settle_gain(out_db, in_db);
            let w = transition::wash(&cview, sr, x, beat_out, g);
            let route = (0..cur.names.len()).find(|&i| cur.gains[i] > 0.0 && stem_role(&cur.names[i]) == Role::Sustain).map_or(Route::Pair(0), |i| cur.routes[i]);
            ((2 * bar_out, g), Some((w, route, beat_out)))
        }
        None => ((0, 1.0), None),
    };
    // The spoken cue, in the guide's output, ending a beat before the change.
    let cue = announce
        .then(|| transition::speak(&transition::announcement(&title, &sec.name), sr, &cache))
        .flatten()
        .map(|a| {
            let g = (0..next.names.len()).find(|&i| stem_role(&next.names[i]) == Role::Guide);
            let (route, gain) = g.map_or((fallback_cue, 0.8), |i| (next.routes[i], next.gains[i].max(0.3)));
            let lead = a.frames() + beat_out;
            (a, route, gain, lead)
        });
    Prepared { sig, entry, prelude, wash, cue, settle, ring: 2 * beat_out }
}

#[derive(Default)]
struct NextSong {
    /// A smooth transition into it, and the one being prepared (by signature).
    prepared: Option<Prepared>,
    preparing: Option<String>,
    loaded: Option<Loaded>,
    /// Being loaded in the background.
    loading: Option<PathBuf>,
    /// Couldn't be loaded; not retried until the set changes.
    failed: Option<PathBuf>,
    /// What was last queued on the audio thread (current song, next song, transition).
    queued: Option<String>,
}

/// The song's key as played (recorded key + key change), as a pitch class.
fn song_key_pc(f: &SongFile) -> Option<u8> {
    pads::pitch_class(&f.key).map(|pc| ((pc as i32 + f.transpose).rem_euclid(12)) as u8)
}

/// Brings the pad in line with the switch and the song's key: fades in/out, or
/// crossfades to the pad for a new key (decoded on a worker thread).
fn pad_update(state: &AppState) -> Result<(), String> {
    let on = *state.pad_on.lock().unwrap_or_else(|e| e.into_inner());
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(o) = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.send(ToAudio::PadLevel(pads::level_gain(s.pad_level)));
        o.send(ToAudio::PadRoute(s.pad_route.unwrap_or(Route::Pair(0))));
        o.send(ToAudio::PadOn(on));
    }
    if !on {
        return Ok(());
    }
    let folder = s.pads_folder.clone().ok_or("Choose your pads folder in Setup → Pads first.")?;
    let chosen = *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner());
    // A modulation moves the pad with the song (while it plays in the new key).
    let semis = state.core.snapshot().filter(|x| x.playing).map_or(0, |x| x.semis);
    let song_pc = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|l| song_key_pc(&l.file)).map(|pc| ((pc as i32 + semis).rem_euclid(12)) as u8);
    let pc = chosen.or(song_pc).ok_or("This song has no key. Pick a pad key, or set the song's key in Song → Song details.")?;
    if *state.pad_key.lock().unwrap_or_else(|e| e.into_inner()) == Some(pc) {
        return Ok(());
    }
    let file = pads::scan(&folder)[pc as usize].clone().ok_or(format!("There's no {} pad in your pads folder.", pads::NAMES[pc as usize]))?;
    let sr = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.info.sample_rate).ok_or("No audio output is open.")?;
    *state.pad_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(pc);
    let core = state.core.clone();
    std::thread::spawn(move || {
        if let Ok(v) = decode::decode(&file, sr).and_then(|a| pads::make_voice(&a, sr)) {
            if let Some(o) = core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                o.send(ToAudio::Pad(Box::new(v)));
            }
        }
    });
    Ok(())
}

impl AppState {
    fn save_settings(&self) {
        // Saves from two threads can't land out of order: the copy is taken inside the save.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        write_json(&self.core.config_dir.join("settings.json"), &s);
        // The open set follows: its songs, where it is, Live tonight.
        if let Some(id) = &s.set_id {
            let name = sets::read(&self.core.config_dir, id).map(|x| x.name).unwrap_or_else(|| "My set".into());
            let set = sets::SetFile { name, setlist: s.setlist.clone(), current: s.current, band: s.band.clone(), modified: 0 };
            if let Err(e) = sets::write(&self.core.config_dir, id, &set) {
                eprintln!("{e}");
            }
        }
    }
}

/* ---------------- saved sets ---------------- */

#[tauri::command]
fn sets_list(state: State<'_, AppState>) -> Vec<sets::SetInfo> {
    sets::list(&state.core.config_dir)
}

/// Opens a saved set (stopped only): its songs, where it was, its Live tonight, and its
/// own song settings.
#[tauri::command]
fn set_open(state: State<'_, AppState>, id: String) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback to open another set.".into());
    }
    // A song loading in the background saves into the open set's store: let it finish first,
    // or its settings could land in the set being opened.
    if state.next.lock().unwrap_or_else(|e| e.into_inner()).loading.is_some() {
        return Err("The next song is still loading. Try again in a few seconds.".into());
    }
    let cfg = state.core.config_dir.clone();
    let target = sets::read(&cfg, &id).ok_or("That set couldn't be opened.")?;
    flush_saves(&state);
    state.save_settings(); // the set you're leaving keeps where it was
    open_set_now(&state, &id, &target);
    Ok(view(&state))
}

fn open_set_now(state: &AppState, id: &str, target: &sets::SetFile) {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.setlist = target.setlist.clone();
        s.current = target.current.filter(|c| *c < target.setlist.len());
        s.band = target.band.iter().filter(|b| songfile::BAND_PARTS.contains(&b.as_str())).cloned().collect();
        s.set_id = Some(id.to_string());
        s.drummer_over_song = false;
    }
    songfile::set_song_store(Some(sets::songs_dir(&state.core.config_dir, id)));
    // Nothing from the other set stays loaded.
    *state.song.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.jump_to.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.recovered.lock().unwrap_or_else(|e| e.into_inner()) = None;
    {
        let mut n = state.next.lock().unwrap_or_else(|e| e.into_inner());
        *n = NextSong::default();
    }
    if let Some(o) = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.send(ToAudio::Unqueue);
    }
    state.save_settings();
}

/// A new set: empty, or (`copy`) a copy of the open one with all its song settings ("Save as").
#[tauri::command]
fn set_new(state: State<'_, AppState>, name: String, copy: bool) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback to start another set.".into());
    }
    let name = name.trim().chars().take(60).collect::<String>();
    let name = if name.is_empty() { "New set".to_string() } else { name };
    let cfg = state.core.config_dir.clone();
    flush_saves(&state);
    state.save_settings();
    let id = sets::new_id(&cfg, &name);
    let cur = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let set = if copy {
        if let Some(from) = &cur.set_id {
            sets::copy_songs(&cfg, from, &id)?;
        }
        sets::SetFile { name, setlist: cur.setlist.clone(), current: cur.current, band: cur.band.clone(), modified: 0 }
    } else {
        sets::SetFile { name, ..Default::default() }
    };
    sets::write(&cfg, &id, &set)?;
    open_set_now(&state, &id, &set);
    Ok(view(&state))
}

#[tauri::command]
fn set_rename(state: State<'_, AppState>, id: String, name: String) -> Result<AppView, String> {
    let cfg = state.core.config_dir.clone();
    let mut set = sets::read(&cfg, &id).ok_or("That set couldn't be found.")?;
    let name = name.trim().chars().take(60).collect::<String>();
    if name.is_empty() {
        return Err("Give the set a name.".into());
    }
    set.name = name;
    sets::write(&cfg, &id, &set)?;
    Ok(view(&state))
}

/// Deletes a saved set (never the open one).
#[tauri::command]
fn set_delete(state: State<'_, AppState>, id: String) -> Result<AppView, String> {
    if state.settings.lock().unwrap_or_else(|e| e.into_inner()).set_id.as_deref() == Some(id.as_str()) {
        return Err("Open another set before deleting this one.".into());
    }
    sets::delete(&state.core.config_dir, &id)?;
    Ok(view(&state))
}

fn write_json<T: Serialize>(path: &Path, v: &T) {
    if let Ok(text) = serde_json::to_string_pretty(v) {
        if let Err(e) = songfile::safe_write(path, &text) {
            eprintln!("Couldn't save {}: {e}", path.display());
        }
    }
}

/// Reads settings and the like; a damaged file falls back to its last good backup, and
/// only then to the defaults (keeping the damaged file aside so it isn't overwritten).
fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &Path) -> T {
    match songfile::read_with_backup(path, |t| serde_json::from_str::<T>(t).is_ok()) {
        Some(t) => serde_json::from_str(&t).unwrap_or_default(),
        None => {
            if path.exists() {
                let _ = std::fs::rename(path, path.with_extension("json.damaged"));
            }
            T::default()
        }
    }
}

/* ---------------- MIDI → engine ---------------- */

/// Fader position (0-1) to gain, with an audio taper. Top of the fader is about +2 dB.
fn fader(v: f32) -> f32 {
    (v * v * 1.25).min(2.0)
}

/// A bus's level and mute as heard now: the song's own mix, else the default mix.
/// Every bar line (seconds in the source audio) for a song whose tempo or meter changes;
/// empty for one steady tempo and meter (the screen works those out itself). Inside each
/// section the bars start from that section's shift, the way the engine counts them, so a
/// 6/8 bar in a 12/8 song moves every later bar line instead of leaving sections a beat
/// off the grid (O Come All Ye Faithful, 0.21.8).
fn song_downbeats(song: &Song, length: u64, sr: f64) -> Vec<f64> {
    let shifted = song.bar_shifts.iter().any(|x| x.is_finite() && *x != 0.0);
    if song.beat_frames.is_empty() && !shifted {
        return vec![];
    }
    let bpb = song.beats_per_bar.max(1) as f64;
    let last = song.beat_pos(length as f64);
    let mut order: Vec<usize> = (0..song.sections.len()).collect();
    order.sort_by_key(|&k| song.sections[k].start);
    // (first beat, shift) for each stretch of the song; before the first section, no shift.
    let mut spans: Vec<(f64, f64, Option<u64>)> = vec![(f64::NEG_INFINITY, 0.0, None)];
    for &k in &order {
        let at = song.sections[k].start;
        spans.push((song.beat_pos(at as f64), song.bar_shift(k), Some(at)));
    }
    let mut out: Vec<f64> = vec![];
    for (i, &(from, shift, at)) in spans.iter().enumerate() {
        let from = from.max(0.0);
        let to = spans.get(i + 1).map_or(last + 1e-6, |n| n.0);
        // The first bar line at or after `from` on this stretch's grid.
        let mut b = ((from - shift - 0.05) / bpb).ceil() * bpb + shift;
        while b < to - 0.05 && b <= last + 1e-6 {
            // Less than half a bar left before the next section: that's one long bar (the
            // guide counts "1 2 3 4 5"), not a short bar of its own.
            if i + 1 < spans.len() && to - b < bpb / 2.0 - 0.05 && b > from + 0.05 {
                break;
            }
            // A section that starts on a bar: the line sits exactly where the section does.
            let t = match at {
                Some(f) if (b - from).abs() < 0.05 => f as f64 / sr,
                _ => (song.beat_frame(b) / sr * 1000.0).round() / 1000.0,
            };
            if out.last().map_or(true, |&p| t - p > 1e-4) {
                out.push(t);
            }
            b += bpb;
        }
    }
    out
}

fn bus_level(s: &Settings, song: Option<&Loaded>, id: &str) -> (f32, bool) {
    let def = s.bus_list.iter().find(|b| b.id == id).map_or((1.0, false), |b| (b.gain, b.muted));
    let (g, m) = song.and_then(|l| l.file.bus_mix.get(id)).map_or(def, |l| (l.gain, l.muted));
    (g.min(BUS_MAX), m)
}

/// Soft takeover for a controller fader (see midi::picks_up). Once it has taken over it
/// stays in control until the level is changed some other way (the screen, a new song).
fn take_over(core: &Core, key: &str, cur_gain: f32, cur_pos: f32, pos: f32, new_gain: f32) -> bool {
    let mut m = core.pickup.lock().unwrap_or_else(|e| e.into_inner());
    let e = m.entry(key.to_string()).or_insert((None, None));
    let engaged = e.1.map_or(false, |g: f32| (g - cur_gain).abs() < 1e-4);
    let ok = engaged || midi::picks_up(cur_pos, e.0, pos);
    e.0 = Some(pos);
    e.1 = if ok { Some(new_gain) } else { None };
    ok
}

fn dispatch(core: &Core, app: &AppHandle, ev: Event) {
    match ev {
        Event::Learned(_) => {
            core.save_map();
            let _ = app.emit("midi-learned", ());
        }
        Event::Level(Action::StemLevel(i), v) => {
            let g = fader(v);
            core.send(Command::SetStemGain(i, g));
            let _ = app.emit("stem-level", (i, g));
        }
        Event::Level(Action::ClickLevel, v) => {
            let Some(st) = app.try_state::<AppState>() else { return };
            let cur = st.settings.lock().unwrap_or_else(|e| e.into_inner()).click_gain;
            let g = v * 1.5;
            if take_over(core, "click", cur, cur / 1.5, v, g) {
                let _ = cmd(st, UiCmd::ClickGain { gain: g });
                let _ = app.emit("click-level", g);
            }
        }
        Event::Level(Action::PadLevel, v) => {
            let Some(st) = app.try_state::<AppState>() else { return };
            let cur = st.settings.lock().unwrap_or_else(|e| e.into_inner()).pad_level;
            let g = v * 1.5;
            if take_over(core, "pad", cur, cur / 1.5, v, g) {
                let _ = pad_mix(st, Some(g), None);
                let _ = app.emit("pad-level", g);
            }
        }
        Event::Level(Action::BusLevel(i), v) => {
            // A controller fader on a bus: the same as moving that bus's fader on screen,
            // on the same dB law, taking over only once it reaches the on-screen level.
            let Some(st) = app.try_state::<AppState>() else { return };
            let cur = {
                let s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
                let song = st.song.lock().unwrap_or_else(|e| e.into_inner());
                s.bus_list.get(i).map(|b| (b.id.clone(), bus_level(&s, song.as_ref(), &b.id).0))
            };
            let Some((id, cur)) = cur else { return };
            let g = midi::bus_gain(v);
            if take_over(core, &format!("bus:{id}"), cur, midi::bus_pos(cur), v, g) {
                let _ = cmd(st, UiCmd::BusGain { bus: id.clone(), gain: g });
                let _ = app.emit("bus-level", (id, g));
            }
        }
        Event::Level(Action::MasterLevel, v) => {
            let cur = f32::from_bits(core.master.load(Ordering::Relaxed));
            let g = midi::db_gain(v);
            if take_over(core, "master", cur, midi::db_pos(cur), v, g) {
                core.master.store(g.to_bits(), Ordering::Relaxed);
                let _ = app.emit("master-level", g);
            }
        }
        Event::Level(Action::DrumIntensity, v) => {
            if let Some(st) = app.try_state::<AppState>() {
                let _ = drum_do(app, &st, DrumUi::Intensity { x: v });
                let _ = app.emit("drum-intensity", v);
            }
        }
        Event::Level(..) => {}
        Event::Fire(a) => match a {
            Action::PlayStop => {
                core.send(if core.playing() { Command::Stop } else { Command::Play });
            }
            Action::Panic => {
                core.send(Command::Stop);
            }
            Action::Next => {
                core.send(Command::Next);
            }
            Action::SkipAhead => {
                core.send(Command::Next);
                core.send(Command::Next);
            }
            Action::Repeat => {
                core.send(Command::RepeatCurrent);
            }
            Action::ToggleVamp => {
                core.send(Command::ToggleVamp);
            }
            Action::NextSong => {
                let _ = app.emit("pedal", "next-song");
            }
            Action::Song(i) => {
                let _ = app.emit("pedal", format!("song:{i}"));
            }
            Action::PadOnly => {
                let _ = app.emit("pedal", "pad-only");
            }
            Action::ToggleView => {
                let _ = app.emit("pedal", "toggle-view");
            }
            Action::FadeOut => {
                if let Some(st) = app.try_state::<AppState>() {
                    fade_out(&st, 2.0);
                }
            }
            Action::FreeClick => {
                let Some(st) = app.try_state::<AppState>() else { return };
                let (bpm, bpb) = {
                    let s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
                    (s.free_click_bpm, s.free_click_bpb)
                };
                let on = !st.core.metro_on.load(Ordering::Acquire);
                if free_click(st.clone(), on, bpm, bpb, None).is_ok() {
                    let _ = app.emit("pedal", "refresh");
                }
            }
            Action::BusMute(i) => {
                let Some(st) = app.try_state::<AppState>() else { return };
                let cur = {
                    let s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
                    let song = st.song.lock().unwrap_or_else(|e| e.into_inner());
                    s.bus_list.get(i).map(|b| (b.id.clone(), bus_level(&s, song.as_ref(), &b.id).1))
                };
                if let Some((id, muted)) = cur {
                    let _ = cmd(st, UiCmd::BusMute { bus: id, muted: !muted });
                    let _ = app.emit("pedal", "refresh");
                }
            }
            Action::GotoBlock(i) => {
                if let Some(st) = app.try_state::<AppState>() {
                    let n = st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |l| l.arr.items.len());
                    if i < n {
                        let _ = cmd(st, UiCmd::Goto { block: i });
                    }
                }
            }
            Action::BandPart(i) => {
                if let (Some(st), Some(p)) = (app.try_state::<AppState>(), songfile::BAND_PARTS.get(i)) {
                    let mut band = st.settings.lock().unwrap_or_else(|e| e.into_inner()).band.clone();
                    if let Some(k) = band.iter().position(|b| b == p) {
                        band.remove(k);
                    } else {
                        band.push(p.to_string());
                    }
                    apply_band(app, &st, band);
                    let _ = app.emit("pedal", "refresh");
                }
            }
            Action::PrevSong => {
                let _ = app.emit("pedal", "prev-song");
            }
            Action::CancelJump => {
                core.send(Command::CancelJump);
                if let Some(st) = app.try_state::<AppState>() {
                    if st.jump_to.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
                        sync_next(app, &st);
                    }
                }
                let _ = app.emit("pedal", "refresh");
            }
            Action::DrumStartStop | Action::DrumFill | Action::DrumBuild | Action::DrumDrop | Action::DrumHit | Action::DrumHalfTime | Action::DrumTap | Action::DrumFaster | Action::DrumLevel(_) => {
                let Some(st) = app.try_state::<AppState>() else { return };
                let ui = match a {
                    Action::DrumStartStop => DrumUi::StartStop,
                    Action::DrumFill => DrumUi::Cue { cue: DrumCue::Fill },
                    Action::DrumBuild => DrumUi::Cue { cue: DrumCue::Build },
                    Action::DrumDrop => DrumUi::Cue { cue: DrumCue::Drop },
                    Action::DrumHit => DrumUi::Cue { cue: DrumCue::Hit },
                    Action::DrumHalfTime => DrumUi::Half { on: !st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.half },
                    Action::DrumTap => DrumUi::Tap,
                    Action::DrumFaster => DrumUi::Faster,
                    Action::DrumLevel(n) => DrumUi::Level { level: n },
                    _ => return,
                };
                if let Err(e) = drum_do(app, &st, ui) {
                    let _ = app.emit("audio-error", e);
                }
                let _ = app.emit("pedal", "refresh");
            }
            Action::StemLevel(_) | Action::ClickLevel | Action::MasterLevel | Action::BusLevel(_) | Action::PadLevel | Action::DrumIntensity => {}
        },
    }
}

fn start_midi(core: &Arc<Core>, app: &AppHandle, name: &str) -> Result<midi_io::MidiPort, String> {
    let core = core.clone();
    let app = app.clone();
    midi_io::open(name, move |bytes| {
        // A bug in handling one message must never take the app down mid-service.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // (for Setup → MIDI: shows that the controller is getting through)
            if let Ok(mut l) = core.midi_last.try_lock() {
                let mut b = [0u8; 3];
                for (d, s) in b.iter_mut().zip(bytes.iter()) {
                    *d = *s;
                }
                *l = Some((core.now_ms(), b, bytes.len()));
            }
            let ev = core.map.lock().unwrap_or_else(|e| e.into_inner()).handle(bytes, core.now_ms());
            if let Some(ev) = ev {
                dispatch(&core, &app, ev);
            }
        }));
        if r.is_err() {
            eprintln!("A MIDI message couldn't be handled; carrying on.");
        }
    })
}

fn open_output(core: &Core, app: &AppHandle, name: Option<String>) -> Result<OpenOutput, String> {
    *core.output.lock().unwrap_or_else(|e| e.into_inner()) = None; // close the old one first
    *core.status.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let h = app.clone();
    let failed = core.audio_failed.clone();
    failed.store(false, Ordering::Release);
    let out = audio::open(name, core.status.clone(), core.segues.clone(), core.metro_on.clone(), core.levels.clone(), core.master.clone(), core.drum.clone(), move |e, gone| {
        if gone {
            failed.store(true, Ordering::Release); // the watcher takes it from here
        } else {
            let _ = h.emit("audio-error", e);
        }
    })?;
    let info = out.info.clone();
    *core.output.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
    Ok(info)
}

/* ---------------- staying connected ---------------- */

/// Runs for the life of the app: reconnects the audio interface and the MIDI controller
/// when they come back after being unplugged. The set stays loaded meanwhile.
fn watch(app: AppHandle) {
    let midi = midi_io::Watcher::new();
    let mut tick = 0u64;
    loop {
        std::thread::sleep(Duration::from_millis(1500));
        let st = app.state::<AppState>();
        watch_audio(&app, &st);
        if tick % 2 == 0 {
            watch_midi(&app, &st, &midi);
        }
        tick += 1;
    }
}

fn watch_audio(app: &AppHandle, st: &AppState) {
    let want = st.settings.lock().unwrap_or_else(|e| e.into_inner()).output.clone();
    let open = st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.info.name.clone());
    let failed = st.core.audio_failed.load(Ordering::Acquire);
    let listed: Vec<String> = audio::list_outputs().into_iter().map(|o| o.name).collect();
    let playing = st.core.playing();
    match recover::audio_step(want.as_deref(), open.as_deref(), failed, &listed, playing) {
        recover::Step::Drop => {
            *st.resume.lock().unwrap_or_else(|e| e.into_inner()) = st.core.snapshot().map(|s| s.item);
            *st.core.output.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *st.core.status.lock().unwrap_or_else(|e| e.into_inner()) = None;
            st.core.metro_on.store(false, Ordering::Release);
            st.next.lock().unwrap_or_else(|e| e.into_inner()).queued = None;
            st.core.audio_lost.store(true, Ordering::Release);
            let _ = app.emit("connection", "audio-lost");
        }
        recover::Step::Open(name) => {
            if let Ok(info) = open_output(&st.core, app, name) {
                st.settings.lock().unwrap_or_else(|e| e.into_inner()).out_channels = info.channels;
                if st.settings.lock().unwrap_or_else(|e| e.into_inner()).switch_device(&info.name) {
                    st.save_settings();
                }
                reinstall(st);
                drum_kit_install(app);
                st.core.audio_lost.store(false, Ordering::Release);
                let _ = app.emit("connection", "audio-back");
            }
        }
        recover::Step::Fine | recover::Step::Wait => {}
    }
}

/// After the audio output reopened: the loaded song, the pad and the next song's queue
/// go onto the new stream, stopped at the block that was playing.
fn reinstall(st: &AppState) {
    let (sr, ch) = match st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(o) => (o.info.sample_rate, o.info.channels),
        None => return,
    };
    let reload = st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|l| l.sample_rate != sr).map(|l| l.folder.clone());
    if let Some(folder) = reload {
        if let Ok(l) = load(&folder, sr, ch) {
            *st.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
        }
    }
    let settings = st.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    {
        let g = st.song.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = g.as_ref() {
            let _ = install(&st.core, &settings, l);
        }
    }
    if let Some(i) = st.resume.lock().unwrap_or_else(|e| e.into_inner()).take() {
        st.core.send(Command::Locate(i));
    }
    st.next.lock().unwrap_or_else(|e| e.into_inner()).queued = None;
    *st.pad_key.lock().unwrap_or_else(|e| e.into_inner()) = None; // load the pad again on the new stream
    let _ = pad_update(st);
}

fn watch_midi(app: &AppHandle, st: &AppState, w: &midi_io::Watcher) {
    let want = st.settings.lock().unwrap_or_else(|e| e.into_inner()).midi.clone();
    // The APC mini (or a MIDImix) is plugged in but the app is listening to something else
    // with nothing assigned (e.g. the audio interface's own MIDI port): switch to it.
    let names = w.names();
    let has_bindings = !st.core.map.lock().unwrap_or_else(|e| e.into_inner()).bindings.is_empty();
    if let Some(name) = recover::pick_controller(want.as_deref(), has_bindings, &names, |n| is_apc(n) || is_midimix(n)) {
        *st.midi.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Ok(p) = start_midi(&st.core, app, &name) {
            *st.midi.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
            if !has_bindings {
                if let Some(l) = layout_for(&name) {
                    st.core.map.lock().unwrap_or_else(|e| e.into_inner()).bindings = l;
                    st.core.save_map();
                }
            }
            open_lights(st, Some(&name));
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).midi = Some(name.clone());
            st.save_settings();
            st.core.midi_lost.store(false, Ordering::Release);
            let _ = app.emit("connection", format!("midi-auto:{name}"));
        }
        return;
    }
    let connected = st.midi.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    match recover::midi_step(want.as_deref(), connected, &w.names()) {
        recover::Step::Drop => {
            *st.midi.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *st.lights.lock().unwrap_or_else(|e| e.into_inner()) = None;
            st.core.midi_lost.store(want.is_some(), Ordering::Release);
            let _ = app.emit("connection", "midi-lost");
        }
        recover::Step::Open(Some(name)) => {
            if let Ok(p) = start_midi(&st.core, app, &name) {
                *st.midi.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
                open_lights(st, Some(&name));
                st.core.midi_lost.store(false, Ordering::Release);
                let _ = app.emit("connection", "midi-back");
            }
        }
        recover::Step::Wait => st.core.midi_lost.store(true, Ordering::Release),
        _ => {}
    }
}

/* ---------------- songs ---------------- */

/// Where click and guide tracks peak after loading (-3 dBFS).
const CUE_PEAK: f32 = 0.708;

/// Scales a stem so its loudest sample is at `peak` (silent stems are left alone; very
/// quiet ones are raised at most 20 dB so hiss isn't turned into a click).
fn even_peak(a: &StemAudio, peak: f32) -> StemAudio {
    let max = a.data.iter().fold(0f32, |m, v| m.max(v.abs()));
    if max < 1e-4 {
        return a.clone();
    }
    let k = (peak / max).min(10.0);
    StemAudio { channels: a.channels, data: a.data.iter().map(|v| v * k).collect::<Vec<_>>().into() }
}

/// The source ranges each key needs: (semitones, first frame, end frame). A modulated
/// block needs its section; its lift needs the end of the block before it.
fn layer_spec(song: &Song, arr: &Arrangement) -> Vec<(i32, u64, u64)> {
    let mut spec: Vec<(i32, u64, u64)> = vec![];
    let mut add = |s: i32, a: u64, b: u64| {
        if s == 0 || b <= a {
            return;
        }
        match spec.iter_mut().find(|x| x.0 == s) {
            Some(x) => {
                x.1 = x.1.min(a);
                x.2 = x.2.max(b);
            }
            None => spec.push((s, a, b)),
        }
    };
    for (i, it) in arr.items.iter().enumerate() {
        let (a, n) = it.span(song);
        add(it.semis, a, a + n);
        if it.lift > 0 && i > 0 {
            let (pa, pn) = arr.items[i - 1].span(song);
            add(it.semis, (pa + pn).saturating_sub(it.lift).max(pa), pa + pn);
        }
    }
    spec.sort_by_key(|x| x.0);
    spec
}

/// Whether these layers cover every range the arrangement needs.
fn layers_cover(layers: &[rig_engine::KeyLayer], spec: &[(i32, u64, u64)]) -> bool {
    spec.iter().all(|&(s, a, b)| {
        layers.iter().any(|l| {
            // Where the layer's audio runs out (a stem ends with the song, so the longest one).
            let end = l.stems.iter().flatten().map(|x| l.start + x.frames()).max();
            l.semis == s && l.start <= a && end.map_or(true, |e| e >= b)
        })
    })
}

/// Renders the song in each key its blocks modulate to (only the part that's needed, from
/// the tracks as loaded: key and tempo change already in). Stems that keep their pitch
/// play as recorded. Reuses `have` where it already covers a key; saved in the render
/// cache like any other render.
fn render_layers(file: &SongFile, folder: &Path, stems: &[StemAudio], song: &Song, arr: &Arrangement, sr: u32, have: &[rig_engine::KeyLayer]) -> Vec<rig_engine::KeyLayer> {
    let spec = layer_spec(song, arr);
    let pad = (sr as u64) * 2; // pitch shifting needs a run-up either side
    spec.iter()
        .map(|&(semis, a, b)| {
            if let Some(l) = have.iter().find(|l| layers_cover(std::slice::from_ref(l), &[(semis, a, b)])) {
                return l.clone();
            }
            let from = a.saturating_sub(pad);
            let jobs: Vec<(bool, PathBuf, &StemAudio)> = file.stems.iter().zip(stems.iter()).map(|(st, audio)| (file.keeps_pitch(&st.name), folder.join(&st.file), audio)).collect();
            let parts: Vec<Option<StemAudio>> = in_waves(jobs, |(keep, path, audio)| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Option<StemAudio> {
                            if keep {
                                return None;
                            }
                            let ch = audio.channels.max(1);
                            let end = (b + pad).min(audio.frames());
                            if end <= from {
                                return None;
                            }
                            let salt = format!("mod|{}|{semis}|{a}|{b}", file.transpose);
                            let key = RENDERS.get().and_then(|d| render_cache::key_salted(&path, sr, file.stretch(), file.transpose as f32 + semis as f32, &salt).map(|k| (d, k)));
                            if let Some((d, k)) = &key {
                                if let Some(x) = render_cache::get(d, k) {
                                    return Some(x);
                                }
                            }
                            let slice = StemAudio { channels: ch, data: audio.data[(from as usize) * ch..(end as usize) * ch].to_vec().into() };
                            let shifted = stretch::apply(&slice, sr, 1.0, semis as f32);
                            // Drop the run-up before `a`; keep the run-out (tails ring into it).
                            let skip = ((a - from) as usize) * ch;
                            let out = StemAudio { channels: ch, data: shifted.data[skip.min(shifted.data.len())..].to_vec().into() };
                            if let Some((d, k)) = &key {
                                render_cache::put(d, k, &out);
                            }
                            Some(out)
                }))
                .unwrap_or(None)
            });
            rig_engine::KeyLayer { semis, start: a, stems: parts }
        })
        .collect()
}

/// A song is playing: background work (loading the next song, rendering) stays on two
/// cores so it can never starve the audio. Kept up to date by the status poll.
static LIVE: AtomicBool = AtomicBool::new(false);

/// Runs `f` on every job, all at once when stopped, two at a time while a song plays.
fn in_waves<J: Send, R: Send>(jobs: Vec<J>, f: impl Fn(J) -> R + Sync) -> Vec<R> {
    let par = if LIVE.load(Ordering::Relaxed) { 2 } else { jobs.len().max(1) };
    let mut out = Vec::with_capacity(jobs.len());
    let mut it = jobs.into_iter().peekable();
    while it.peek().is_some() {
        let wave: Vec<J> = it.by_ref().take(par).collect();
        let f = &f;
        let done: Vec<R> = std::thread::scope(|s| {
            let hs: Vec<_> = wave.into_iter().map(|j| s.spawn(move || f(j))).collect();
            hs.into_iter().map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
        });
        out.extend(done);
    }
    out
}

/// Where rendered stems are kept (see render_cache); set when the app starts.
static RENDERS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// One stem at the interface's rate with the song's key and tempo change: read back from
/// the render cache if it was rendered before, else decoded and rendered (and saved when
/// that took real work: resampling, a key or tempo change).
fn render_stem(path: &Path, sample_rate: u32, length: f64, semitones: f32) -> Result<StemAudio, String> {
    let cached = RENDERS.get().and_then(|d| render_cache::key(path, sample_rate, length, semitones).map(|k| (d, k)));
    if let Some((d, k)) = &cached {
        if let Some(a) = render_cache::get(d, k) {
            return Ok(a);
        }
    }
    let (a, native) = decode::decode_native(path, sample_rate)?;
    let a = stretch::apply(&a, sample_rate, length, semitones);
    let worked = native != sample_rate || (length - 1.0).abs() > 1e-6 || semitones != 0.0;
    if let (Some((d, k)), true) = (&cached, worked) {
        render_cache::put(d, k, &a);
    }
    Ok(a)
}

/// Renders every song in the set ahead of time (resampling, key and tempo changes), one
/// stem at a time on one thread and only while nothing plays, so the first time a song
/// is picked it loads as fast as one played before.
fn warm_renders(app: AppHandle) {
    let mut done: std::collections::HashSet<String> = Default::default();
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let Some(st) = app.try_state::<AppState>() else { continue };
        let Some(dir) = RENDERS.get() else { return };
        let sr = match st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(o) => o.info.sample_rate,
            None => continue,
        };
        let setlist = st.settings.lock().unwrap_or_else(|e| e.into_inner()).setlist.clone();
        'songs: for folder in setlist {
            let Ok(file) = SongFile::scan(&folder, 2) else { continue };
            for s in &file.stems {
                let p = folder.join(&s.file);
                let semis = if file.keeps_pitch(&s.name) { 0.0 } else { file.transpose as f32 };
                let Some(k) = render_cache::key(&p, sr, file.stretch(), semis) else { continue };
                if done.contains(&k) {
                    continue;
                }
                let needed = (file.stretch() - 1.0).abs() > 1e-6 || semis != 0.0 || decode::native_rate(&p).is_some_and(|r| r != sr);
                if needed && !dir.join(&k).exists() {
                    if st.core.playing() {
                        break 'songs; // never while a song plays; next pass
                    }
                    let _ = render_stem(&p, sr, file.stretch(), semis);
                }
                done.insert(k);
            }
        }
    }
}

fn load(folder: &Path, sample_rate: u32, channels: usize) -> Result<Loaded, String> {
    let file = SongFile::scan(folder, channels)?;
    // Key and tempo changes are rendered here, one thread per stem. Click and guide
    // are only time-stretched, never pitch-shifted.
    let length_factor = file.stretch();
    let jobs: Vec<(PathBuf, f32)> = file.stems.iter().map(|st| (folder.join(&st.file), if file.keeps_pitch(&st.name) { 0.0 } else { file.transpose as f32 })).collect();
    let results: Vec<Result<StemAudio, String>> = in_waves(jobs, |(p, semis)| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_stem(&p, sample_rate, length_factor, semis))).unwrap_or_else(|_| Err("A stem failed to load.".into()))
    });
    let mut stems = results.into_iter().collect::<Result<Vec<_>, _>>()?;
    // Click and guide tracks come at very different levels from song to song: bring each
    // to the same peak (-3 dBFS) so the in-ear level is the same every song.
    for (i, st) in file.stems.iter().enumerate() {
        if songfile::is_click(&st.name) || songfile::is_guide(&st.name) {
            stems[i] = even_peak(&stems[i], CUE_PEAK);
        }
    }
    let length = stems.iter().map(|s| s.frames()).max().unwrap_or(0);
    // Songs set up automatically get their grid lined up with the click you hear.
    let mut file = file;
    if file.grid_version < songfile::GRID_VERSION && matches!(file.markers_from.as_deref(), Some("ableton") | Some("guide")) {
        let ableton = (file.markers_from.as_deref() == Some("ableton")).then(|| als::find(folder).and_then(|p| als::read(&p).ok())).flatten();
        let had_map = !file.beat_times.is_empty();
        // The Ableton set's tempo automation is how the song was made: when it has one, it
        // wins over listening to the click (which can't follow a ritardando or odd bars).
        let tempo_map = ableton.as_ref().filter(|a| a.tempo_varies());
        if let (Some(info), true) = (tempo_map, file.beat_times.is_empty()) {
            let len = length as f64 / sample_rate as f64 / file.stretch();
            if let Some(g) = info.beat_grid(file.bpm, file.offset_ms / 1000.0, len) {
                file.set_beat_grid(g);
            }
            file.tempo_from_set = true; // read once; not again on every load
        } else if let Some(i) = file.stems.iter().position(|s| songfile::is_click(&s.name)) {
            let click = guide::to_mono(&stems[i]);
            // A song still on the 4/4 default whose click accents say 6/8 or 3/4 (and the
            // Ableton set, if any, didn't say otherwise) moves to that meter.
            let als_meter = ableton.as_ref().and_then(|a| a.meter).filter(|m| *m != (4, 4));
            if (file.beats_per_bar, file.meter_den) == (4, 4) && als_meter.is_none() && file.beat_times.is_empty() {
                if let Some((n, d, pulse)) = guide::meter_from_click(&click, sample_rate) {
                    if (n, d) != (4, 4) {
                        let k = file.stretch();
                        // the grid counts in the click's pulse (eighths in 6/8); a pulse
                        // close to a multiple of the folder's tempo takes that exact value
                        let pulse = pulse * k;
                        let bpm = [file.bpm, 2.0 * file.bpm, 3.0 * file.bpm]
                            .into_iter()
                            .find(|c| (c / pulse - 1.0).abs() < 0.02)
                            .unwrap_or((pulse * 100.0).round() / 100.0);
                        file.set_meter(n, d, bpm);
                    }
                }
            }
            guide::snap_grid_to_click(&mut file, &click, sample_rate);
            // Songs whose tempo changes: the grid follows every beat of the click.
            if file.beat_times.is_empty() {
                if let Some(g) = guide::beat_grid_from_click(&click, sample_rate, file.play_bpm()) {
                    let k = file.stretch();
                    file.set_beat_grid(g.iter().map(|t| t / k).collect());
                }
            }
        } else if file.beat_times.is_empty() {
            // No click: the Ableton set's tempo automation, if it has any.
            if let Some(info) = &ableton {
                let len = length as f64 / sample_rate as f64 / file.stretch();
                if let Some(g) = info.beat_grid(file.bpm, file.offset_ms / 1000.0, len) {
                    file.set_beat_grid(g);
                }
            }
        }
        // A new tempo map: put the Ableton markers back where they are in the audio.
        if !had_map && !file.beat_times.is_empty() {
            if let Some(info) = &ableton {
                file.place_locators(info);
            }
        }
        // Sections start a bar after the guide's call: move each marker onto the
        // section start the guide gives beside it, and drop numbering that isn't needed.
        // (A song whose meter changes keeps the Ableton set's sections exactly.)
        let exact = file.markers.iter().any(|m| m.at.is_some());
        if let (Some(g), false) = (file.stems.iter().position(|s| songfile::is_guide(&s.name)), exact) {
            let starts = guide::call_starts_on(&guide::to_mono(&stems[g]), sample_rate, &guide::Grid::of(&file));
            guide::align_markers_to_calls(&mut file.markers, &starts);
        }
        for (old, new) in guide::tidy_names(&mut file.markers) {
            for b in file.arrangement.iter_mut().filter(|b| b.section == old) {
                b.section = new.clone();
            }
        }
        file.grid_version = songfile::GRID_VERSION;
        let _ = file.save(folder);
    }
    // Every song, every load: the bar lines sit on the click you hear. However the grid
    // was found (Ableton set, guide, by hand), if the click plays a steady few ms off it
    // (an .m4a decoder's lead-in, a set whose clips start late), the grid moves onto it.
    if let Some(i) = file.stems.iter().position(|s| songfile::is_click(&s.name)) {
        if let Some(d) = guide::click_drift(&guide::to_mono(&stems[i]), sample_rate, &guide::Grid::of(&file)) {
            if d.abs() > 0.002 {
                file.shift_grid(d / file.stretch());
                let _ = file.save(folder);
            }
        }
    }
    let (mut song, arr) = file.build(sample_rate, length)?;
    cut_guide(&mut song, &file, &stems, sample_rate);
    let peaks = std::thread::scope(|s| {
        let hs: Vec<_> = stems.iter().map(|a| s.spawn(move || peaks(a, sample_rate))).collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    if let Some(dir) = RENDERS.get() {
        let keep: Vec<String> = file.stems.iter().filter_map(|st| render_cache::key(&folder.join(&st.file), sample_rate, file.stretch(), if file.keeps_pitch(&st.name) { 0.0 } else { file.transpose as f32 })).collect();
        render_cache::trim(dir, render_cache::CAP, &keep);
    }
    let layers = render_layers(&file, folder, &stems, &song, &arr, sample_rate, &[]);
    Ok(Loaded { folder: folder.to_path_buf(), file, song, arr, stems, sample_rate, length, peaks, layers })
}

/// Cuts the guide by section, so it calls whatever section actually comes next.
fn cut_guide(song: &mut Song, file: &SongFile, stems: &[StemAudio], sample_rate: u32) {
    if let Some(g) = file.stems.iter().position(|s| songfile::is_guide(&s.name)) {
        let c = guide::calls_on(&guide::to_mono(&stems[g]), sample_rate, &guide::Grid::of(file));
        song.calls = guide::call_regions(song, &c, sample_rate);
        song.guide_stem = Some(g);
    }
}

/// The commands that set an engine's mixer and options from the settings.
fn mix_commands(settings: &Settings, l: &Loaded, ch: usize) -> Vec<Command> {
    let mut c = vec![
        Command::SetQuantize(settings.quantize),
        Command::SetClick(l.file.click),
        Command::SetClickGain(settings.click_gain),
        Command::SetClickRoute(settings.click_route.unwrap_or(songfile::default_route("click", ch))),
        // Ring-out at jumps (Setup → Smooth jumps): about a third of a second.
        Command::SetJoinTail(blend_frames(settings.blend, l)),
        Command::SetEndAfter(medley_exit(l)),
        Command::SetClickDiv(l.file.click_div),
        Command::SetClickMix(l.file.click_mix),
    ];
    for (i, st) in l.file.stems.iter().enumerate() {
        let (g, m, r) = effective(settings, &l.file, st);
        c.extend([Command::SetStemGain(i, g), Command::SetStemMute(i, m), Command::SetStemRoute(i, r)]);
    }
    c
}

fn make_engine(settings: &Settings, l: &Loaded, ch: usize) -> Result<Engine, String> {
    let mut e = Engine::new(l.song.clone(), l.arr.clone(), l.stems.clone(), ch)?;
    e.set_layers(l.layers.clone());
    e.handle(Command::SetCountIn(settings.count_in));
    for c in mix_commands(settings, l, ch) {
        e.handle(c);
    }
    Ok(e)
}

/// Keeps the next song loaded and queued on the audio thread, following the set and
/// the current song's transition. Called on every status poll; cheap when nothing changed.
fn sync_next(app: &AppHandle, state: &AppState) {
    let jump = *state.jump_to.lock().unwrap_or_else(|e| e.into_inner());
    let want = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        match jump {
            Some(j) => s.setlist.get(j).cloned(),
            None => s.current.and_then(|c| s.setlist.get(c + 1)).cloned(),
        }
    };
    let cur = {
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|l| (l.folder.clone(), l.file.transition, end_bar(l), l.sample_rate, l.file.stems.iter().enumerate().filter(|(_, s)| songfile::is_click(&s.name) || songfile::is_guide(&s.name)).map(|(i, _)| i).collect::<Vec<_>>()))
    };
    let Some((cur_folder, tr, bar, sr, cues)) = cur else { return };
    let cut_fade = {
        let b = state.settings.lock().unwrap_or_else(|e| e.into_inner()).blend;
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map_or(0, |l| blend_frames(b, l)).max((sr / 50) as u64)
    };
    let want = want.filter(|w| *w != cur_folder);
    // Load it in the background if it isn't loaded (or is loaded for another output rate).
    let start_load = {
        let mut n = state.next.lock().unwrap_or_else(|e| e.into_inner());
        let have = n.loaded.as_ref().filter(|l| l.sample_rate == sr).map(|l| l.folder.clone());
        if have != want {
            n.loaded = None;
            n.queued = None; // forces an Unqueue below
            n.prepared = None;
            n.preparing = None;
        }
        // A song that failed is tried again once the set moves on to something else.
        if n.failed.is_some() && n.failed != want {
            n.failed = None;
        }
        if want.is_some() && n.loaded.is_none() && n.loading.is_none() && n.failed != want {
            n.loading = want.clone();
            want.clone()
        } else {
            None
        }
    };
    if let Some(folder) = start_load {
        let ch = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(2, |o| o.info.channels);
        let app = app.clone();
        std::thread::spawn(move || {
            let r = load(&folder, sr, ch);
            let st = app.state::<AppState>();
            let mut n = st.next.lock().unwrap_or_else(|e| e.into_inner());
            if n.loading.as_ref() == Some(&folder) {
                n.loading = None;
                match r {
                    Ok(l) => n.loaded = Some(l),
                    Err(e) => {
                        // Say so (a segue into it would quietly become a stop), and drop a cut
                        // to it that can't happen.
                        let name = folder.file_name().and_then(|x| x.to_str()).unwrap_or("The next song").to_string();
                        let _ = app.emit("audio-error", format!("{name} couldn't be loaded: {e}"));
                        n.failed = Some(folder.clone());
                        drop(n);
                        let j = *st.jump_to.lock().unwrap_or_else(|e| e.into_inner());
                        let cut = j.and_then(|i| st.settings.lock().unwrap_or_else(|e| e.into_inner()).setlist.get(i).cloned());
                        if cut.as_ref() == Some(&folder) {
                            let mut jj = st.jump_to.lock().unwrap_or_else(|e| e.into_inner());
                            if *jj == j {
                                *jj = None;
                            }
                        }
                        return;
                    }
                }
            }
        });
    }
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let smooth = jump.is_some() || tr.mode == songfile::TransitionMode::Smooth;
    // A smooth transition is prepared in the background (stretching, the wash, the voice);
    // until it's ready a plain one is queued, so nothing is ever left without a next song.
    if smooth {
        let start = {
            let n = state.next.lock().unwrap_or_else(|e| e.into_inner());
            n.loaded.as_ref().map(|l| {
                let entry = entry_item(l, if jump.is_some() { None } else { tr.enter_at });
                let psig = format!("{}|{}|{:?}|{:?}|{entry}|{}|{:?}", cur_folder.display(), l.folder.display(), jump, tr.leave_after, settings.announce, (settings.bus_list.iter().map(|b| b.muted).collect::<Vec<_>>(), &settings.band));
                let todo = n.prepared.as_ref().map(|p| &p.sig) != Some(&psig) && n.preparing.as_ref() != Some(&psig);
                (psig, entry, todo)
            })
        };
        if let Some((psig, entry, true)) = start {
            let built = {
                let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
                let n = state.next.lock().unwrap_or_else(|e| e.into_inner());
                match (g.as_ref(), n.loaded.as_ref()) {
                    (Some(c), Some(l)) => {
                        let exit = if jump.is_some() { None } else { exit_src(c) };
                        let bpm = match (jump, exit) {
                            (None, Some(x)) => c.song.bpm_at(x.saturating_sub(1) as f64),
                            _ => state.core.snapshot().map_or(c.song.bpm, |s| s.bpm),
                        };
                        Some((side(&settings, c), exit, bpm, side(&settings, l), l.file.name.clone()))
                    }
                    _ => None,
                }
            };
            if let Some((cs, exit, bpm, ns, title)) = built {
                state.next.lock().unwrap_or_else(|e| e.into_inner()).preparing = Some(psig.clone());
                let (app2, announce, cache) = (app.clone(), settings.announce, state.core.data_dir.join("voice"));
                let fallback = settings.click_route.unwrap_or(Route::Pair(0));
                std::thread::spawn(move || {
                    let p = prepare(psig.clone(), cs, exit, bpm, ns, entry, title, announce, fallback, sr, cache);
                    let st = app2.state::<AppState>();
                    let mut n = st.next.lock().unwrap_or_else(|e| e.into_inner());
                    if n.preparing.as_ref() == Some(&psig) {
                        n.preparing = None;
                        n.prepared = Some(p);
                    }
                });
            }
        }
    }
    // Queue it for the handoff, or take it off the queue.
    let mut n = state.next.lock().unwrap_or_else(|e| e.into_inner());
    let ready = smooth && n.prepared.is_some() && n.preparing.is_none();
    let sig = match (&n.loaded, tr.mode) {
        (Some(l), _) if ready => format!("smooth|{}|{}", l.folder.display(), n.prepared.as_ref().unwrap().sig),
        (Some(l), _) if jump.is_some() => format!("cut|{}|{}|{}", cur_folder.display(), l.folder.display(), cut_fade),
        (Some(l), m) if m != songfile::TransitionMode::Stop => format!("{}|{}|{:?}|{}|{}|{:?}", cur_folder.display(), l.folder.display(), m, tr.bars, bar, tr.enter_at),
        _ => "none".to_string(),
    };
    // Band tonight changes every song's mix, the queued one too.
    let sig = if sig == "none" { sig } else { format!("{sig}|{:?}", settings.band) };
    if n.queued.as_deref() == Some(sig.as_str()) {
        return;
    }
    let mut out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
    let Some(o) = out.as_mut() else { return };
    let cues = [cues.first().copied(), cues.get(1).copied()];
    // The current song's exit: ringing on and settling only for a smooth transition at its end.
    let (exit_ring, settle) = match n.prepared.as_ref() {
        Some(p) if ready && jump.is_none() => (p.ring, p.settle),
        _ => (0, (0, 1.0)),
    };
    o.send(ToAudio::Cmd(Command::SetExitRing(exit_ring)));
    o.send(ToAudio::Cmd(Command::SetSettle(settle.0, settle.1)));
    let sent = match (&n.loaded, sig != "none") {
        (Some(l), true) => match make_engine(&settings, l, o.info.channels) {
            Ok(mut e) if ready => {
                let p = n.prepared.as_ref().unwrap();
                e.handle(Command::SetCountIn(false));
                e.handle(Command::Locate(p.entry));
                if let Some(pr) = p.prelude.clone() {
                    e.set_prelude(pr);
                }
                let wash = p.wash.as_ref().map(|(a, r, lead)| Box::new(audio::Overlay { audio: a.clone(), route: *r, lead: *lead, gain: 1.0 }));
                let cue = p.cue.as_ref().map(|(a, r, g, lead)| Box::new(audio::Overlay { audio: a.clone(), route: *r, lead: *lead, gain: *g }));
                let h = audio::Handoff { overlap: 0, fade: cut_fade, cues, at_bar: jump.is_some(), ring: if jump.is_some() { p.ring } else { 0 }, overlays: [wash, cue] };
                o.send(ToAudio::Queue(Box::new(e), h))
            }
            Ok(mut e) if jump.is_some() => {
                // Cut to another song: it takes over on the next bar, the old one fading under it.
                e.handle(Command::SetCountIn(false));
                let h = audio::Handoff { overlap: 0, fade: cut_fade, cues, at_bar: true, ring: 0, overlays: [None, None] };
                o.send(ToAudio::Queue(Box::new(e), h))
            }
            Ok(mut e) => {
                e.handle(Command::SetCountIn(false)); // it follows straight on
                // A medley enters the next song partway in.
                if let Some(k) = tr.enter_at.and_then(|i| arr_index(l, i)) {
                    e.handle(Command::Locate(k));
                }
                let (overlap, fade) = match tr.mode {
                    songfile::TransitionMode::Crossfade => {
                        let f = (tr.bars.max(0.0) * bar).round() as u64;
                        (f, f)
                    }
                    _ => (0, 0),
                };
                let h = audio::Handoff { overlap, fade, cues, at_bar: false, ring: 0, overlays: [None, None] };
                o.send(ToAudio::Queue(Box::new(e), h))
            }
            Err(_) => false,
        },
        _ => o.send(ToAudio::Unqueue),
    };
    if sent {
        n.queued = Some(sig);
    }
}

/// Length in frames of the song's last bar (where a crossfade happens), following
/// any tempo change.
fn end_bar(l: &Loaded) -> f64 {
    let end = l.arr.items.last().map_or(l.length, |it| { let (a, n) = it.span(&l.song); a + n }) as f64;
    let e = l.song.beat_pos(end);
    let bpb = l.song.beats_per_bar.max(1) as f64;
    (l.song.beat_frame(e) - l.song.beat_frame(e - bpb)).max(1.0)
}

/// After the audio thread handed over to the next song: make it the current song.
fn take_segue(state: &AppState) -> bool {
    let done = state.core.segues.load(Ordering::Acquire);
    if done == state.seen_segues.swap(done, Ordering::AcqRel) {
        return false;
    }
    let next = {
        let mut n = state.next.lock().unwrap_or_else(|e| e.into_inner());
        n.queued = None;
        n.loaded.take()
    };
    let Some(l) = next else { return false };
    flush_saves(state); // the last fader moves belong to the song that's ending
    *state.jump_to.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ch = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(2, |o| o.info.channels);
    // The queued engine was set up when it was queued; bring its mixer up to date.
    for c in mix_commands(&settings, &l, ch) {
        state.core.send(c);
    }
    let idx = settings.setlist.iter().position(|p| *p == l.folder);
    *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
    if idx.is_some() {
        state.settings.lock().unwrap_or_else(|e| e.into_inner()).current = idx;
        state.save_settings();
    }
    state.pad_auto.store(false, Ordering::Relaxed);
    state.pad_start.store(0, Ordering::Relaxed);
    *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = pad_update(state); // the pad follows the new song's key
    true
}

/// The last block of the song's opening (count-in, pickup, intro), by name: the pad that
/// starts "through the intro" fades out after it. A song that opens straight into a verse
/// counts its first block as the intro.
fn intro_last(names: &[&str]) -> usize {
    let opening = |n: &&&str| {
        let n = n.to_lowercase();
        n.contains("intro") || n.contains("count") || n.contains("pickup") || n == "top"
    };
    names.iter().take_while(opening).count().saturating_sub(1)
}

/// What the song's pad start asks for now: Some(true) bring the pad in, Some(false) fade it
/// out, None leave it. `stage` is AppState::pad_start and is updated here.
fn pad_start_step(mode: PadStart, playing: bool, item: usize, intro_last: usize, stage: &mut u8) -> Option<bool> {
    if !playing {
        // Stopped while the intro's pad was up (a false start, or stopped to jump ahead):
        // take it out, so starting again from the verse doesn't keep it under the song.
        let out = mode == PadStart::Intro && *stage == 1;
        *stage = 0;
        return out.then_some(false);
    }
    match (mode, *stage) {
        (PadStart::Off, _) => None,
        (_, 0) if mode == PadStart::Song || item <= intro_last => {
            *stage = 1;
            Some(true)
        }
        (_, 0) => {
            *stage = 2; // started later in the song: leave the pad alone
            None
        }
        (PadStart::Intro, 1) if item > intro_last => {
            *stage = 2;
            Some(false)
        }
        _ => None,
    }
}

/// Switches the pad on or off for the automatic pad features; false if it couldn't.
fn pad_switch(state: &AppState, on: bool) -> bool {
    if on && state.settings.lock().unwrap_or_else(|e| e.into_inner()).pads_folder.is_none() {
        return false;
    }
    *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = on;
    if pad_update(state).is_err() {
        *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let _ = pad_update(state);
        return false;
    }
    true
}

/// The pad's automatic parts: the song's pad start (none / through the intro / whole song)
/// and "Pad underneath" (the pad comes in when the song's last block starts).
fn auto_pad(state: &AppState, snap: &Option<Snapshot>) -> bool {
    let Some(sn) = snap else { return false };
    // Play pressed after a manual switch: the carried pad moves to this song's key.
    if sn.playing && state.pad_hold.swap(false, Ordering::Relaxed) {
        *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = pad_update(state);
        return true;
    }
    let plan = {
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|l| {
            let names: Vec<&str> = l.file.arrangement.iter().map(|b| b.section.as_str()).collect();
            (l.file.transition.pad_start, intro_last(&names))
        })
    };
    if let Some((mode, il)) = plan {
        let mut stage = state.pad_start.load(Ordering::Relaxed);
        let step = pad_start_step(mode, sn.playing && !sn.finished, sn.item, il, &mut stage);
        state.pad_start.store(stage, Ordering::Relaxed);
        if let Some(on) = step {
            if on != *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) && pad_switch(state, on) {
                return true;
            }
        }
    }
    let (want, last) = {
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            Some(l) => (l.file.transition.pad, sn.item + 1 >= l.arr.items.len()),
            None => (false, false),
        }
    };
    if !(want && sn.playing && last) {
        if !last {
            state.pad_auto.store(false, Ordering::Relaxed);
        }
        return false;
    }
    if state.pad_auto.swap(true, Ordering::Relaxed) || *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) {
        return false;
    }
    if state.settings.lock().unwrap_or_else(|e| e.into_inner()).pads_folder.is_none() {
        return false;
    }
    *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = true;
    if pad_update(state).is_err() {
        *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let _ = pad_update(state);
        return false;
    }
    true
}

/// Builds a fresh engine for the loaded song and hands it to the audio thread.
fn install(core: &Core, settings: &Settings, l: &Loaded) -> Result<(), String> {
    let mut out = core.output.lock().unwrap_or_else(|e| e.into_inner());
    let o = out.as_mut().ok_or("No audio output is open. Pick one at the top of the window.")?;
    if o.info.sample_rate != l.sample_rate {
        return Err("The audio output changed sample rate. Reload the song.".into());
    }
    let e = make_engine(settings, l, o.info.channels)?;
    if !o.send(ToAudio::Swap(Box::new(e))) {
        return Err("The audio thread is busy. Try again.".into());
    }
    o.collect_garbage();
    Ok(())
}

/* ---------------- views for the UI ---------------- */

#[derive(Serialize)]
struct SectionView {
    name: String,
    bar: i64,
    bars: f64,
    start_sec: f64,
    secs: f64,
}

#[derive(Serialize)]
struct BlockView {
    section: String,
    section_index: usize,
    muted: Vec<String>,
    bars: f64,
    /// Tracks playing only part of this block (beats from the block's start).
    trims: Vec<TrimSpec>,
    /// The block fades out early: (start, length) in bars.
    fade_out: Option<(f64, f64)>,
    note: String,
    /// Modulation: semitones from the song's key, and the lift into it (beats).
    semis: i32,
    lift: f64,
    /// Beats cut off the section's start and end for this block, and the same in seconds.
    cut: [f64; 2],
    cut_secs: [f64; 2],
    /// What the guide calls before this block (see songfile::Block::guide).
    guide: Option<String>,
    /// Pieces of single tracks edited in this block (beats from the block's start).
    pieces: Vec<songfile::PieceSpec>,
}

#[derive(Serialize)]
struct StemView {
    name: String,
    route: Route,
    gain: f32,
    muted: bool,
    /// Keeps its pitch on a key change (click, guide, effects, or set by hand).
    keeps_pitch: bool,
    /// The live part it is (Band tonight), if any.
    part: Option<&'static str>,
}

#[derive(Serialize)]
struct SongView {
    folder: String,
    name: String,
    bpm: f64,
    beats_per_bar: u32,
    /// The time signature's note value (4, or 8 for 6/8).
    meter_den: u32,
    /// Grid notes per felt beat: 3 in 6/8 (felt in dotted quarters), else 1. The tempo
    /// shown is bpm / felt_per_beat.
    felt_per_beat: f64,
    offset_ms: f64,
    key: String,
    click: bool,
    click_div: u8,
    click_mix: rig_engine::ClickMix,
    seconds: f64,
    sample_rate: u32,
    markers: Vec<Marker>,
    sections: Vec<SectionView>,
    stems: Vec<StemView>,
    blocks: Vec<BlockView>,
    has_click: bool,
    has_guide: bool,
    /// Markers haven't been set up yet (by the guide or by hand).
    needs_setup: bool,
    /// "ableton", "guide", "manual" or None.
    markers_from: Option<String>,
    /// Key change in semitones; `bpm` is the recorded tempo, `play_bpm` what plays.
    transpose: i32,
    play_bpm: f64,
    transition: Transition,
    ending: Option<Ending>,
    /// Songs whose tempo changes: the time (seconds, as it plays) of every bar line.
    /// Empty for a steady tempo.
    downbeats: Vec<f64>,
    /// (bar, BPM as it plays) where the tempo changes. Empty for a steady tempo.
    tempo_changes: Vec<(u32, f64)>,
}

/// Grid notes per beat of the tempo shown, so it reads like the folder's own number
/// (MultiTracks gives 6/8 songs in quarter notes, "More Than Able" 73: eighths at 146 → 2).
/// Without a number in the folder name, compound meters show dotted quarters.
fn shown_per_beat(l: &Loaded) -> f64 {
    if let Some(f) = songfile::parse_folder_name(&songfile::song_title(&l.folder)).2 {
        let r = l.file.bpm / f;
        if let Some(c) = [1.0, 2.0, 3.0, 1.5].into_iter().find(|c| (r / c - 1.0).abs() < 0.02) {
            return c;
        }
    }
    l.file.felt_per_beat()
}

impl SongView {
    fn from(l: &Loaded) -> Self {
        let bar = l.song.frames_per_bar();
        let bpb = l.song.beats_per_bar.max(1) as f64;
        let sr = l.sample_rate as f64;
        // Songs whose tempo or meter changes: every downbeat, so the ruler follows them.
        let downbeats = song_downbeats(&l.song, l.length, sr);
        SongView {
            folder: l.folder.display().to_string(),
            name: l.file.name.clone(),
            bpm: l.file.bpm,
            beats_per_bar: l.file.beats_per_bar,
            meter_den: l.file.meter_den,
            felt_per_beat: shown_per_beat(l),
            offset_ms: l.file.offset_ms,
            key: l.file.key.clone(),
            click: l.file.click,
            click_div: l.file.click_div,
            click_mix: l.file.click_mix,
            seconds: l.length as f64 / l.sample_rate as f64,
            sample_rate: l.sample_rate,
            markers: l.file.markers.clone(),
            sections: l
                .song
                .sections
                .iter()
                .map(|s| SectionView {
                    name: s.name.clone(),
                    bar: (l.song.beat_pos(s.start as f64) / bpb).round() as i64 + 1,
                    bars: (l.song.beat_pos(s.end as f64) - l.song.beat_pos(s.start as f64)) / bpb,
                    start_sec: s.start as f64 / l.sample_rate as f64,
                    secs: s.len() as f64 / l.sample_rate as f64,
                })
                .collect(),
            stems: l.file.stems.iter().map(|s| StemView { name: s.name.clone(), route: s.route, gain: s.gain, muted: s.muted, keeps_pitch: l.file.keeps_pitch(&s.name), part: songfile::band_part(&s.name) }).collect(),
            blocks: l
                .arr
                .items
                .iter()
                .zip(l.file.block_notes(&l.song).into_iter().chain(std::iter::repeat(String::new())))
                .map(|(it, note)| BlockView {
                    section: l.song.sections[it.section].name.clone(),
                    section_index: it.section,
                    muted: it.muted_stems.iter().map(|&i| l.file.stems[i].name.clone()).collect(),
                    bars: it.span(&l.song).1 as f64 / bar,
                    cut: {
                        // The cuts in beats (as saved) and in seconds (for the timeline).
                        let sec = &l.song.sections[it.section];
                        let (a, n) = it.span(&l.song);
                        let bp = |f: u64| l.song.beat_pos(f as f64);
                        let r = |x: f64| (x * 1000.0).round() / 1000.0;
                        [r(bp(a) - bp(sec.start)), r(bp(sec.end) - bp(a + n))]
                    },
                    pieces: it
                        .pieces
                        .iter()
                        .map(|p| {
                            let b = |f: u64| (f as f64 / l.song.frames_per_beat() * 1000.0).round() / 1000.0;
                            songfile::PieceSpec {
                                track: l.file.stems[p.stem].name.clone(),
                                from: b(p.start),
                                to: b(p.end),
                                kind: if p.src.is_some() { "paste" } else if p.muted { "mute" } else { "delete" }.into(),
                                src: p.src.map(b),
                            }
                        })
                        .collect(),
                    guide: match it.call {
                        rig_engine::GuideCall::Own => None,
                        rig_engine::GuideCall::Off => Some(String::new()),
                        rig_engine::GuideCall::From(k) => l.song.sections.get(k).map(|x| x.name.clone()),
                    },
                    cut_secs: {
                        let sec = &l.song.sections[it.section];
                        let (a, n) = it.span(&l.song);
                        [(a - sec.start) as f64 / l.sample_rate as f64, (sec.end - a - n) as f64 / l.sample_rate as f64]
                    },
                    trims: it
                        .trims
                        .iter()
                        .map(|t| {
                            let b = |f: u64| (f as f64 / l.song.frames_per_beat() * 1000.0).round() / 1000.0;
                            TrimSpec { track: l.file.stems[t.stem].name.clone(), from: b(t.start), to: b(t.end), fade_in: b(t.fade_in), fade_out: b(t.fade_out) }
                        })
                        .collect(),
                    fade_out: it.fade_out.map(|(s, n)| (s as f64 / bar, n as f64 / bar)),
                    note,
                    semis: it.semis,
                    lift: (it.lift as f64 / l.song.frames_per_beat() * 4.0).round() / 4.0,
                })
                .collect(),
            has_click: l.file.stems.iter().any(|s| songfile::is_click(&s.name)),
            has_guide: l.file.stems.iter().any(|s| songfile::is_guide(&s.name)),
            needs_setup: l.file.markers_from.is_none(),
            markers_from: l.file.markers_from.clone(),
            transpose: l.file.transpose,
            play_bpm: l.file.play_bpm(),
            transition: l.file.transition,
            ending: l.file.ending,
            downbeats,
            tempo_changes: l.file.tempo_changes().into_iter().map(|(b, t)| (b, (t / l.file.stretch() * 10.0).round() / 10.0)).collect(),
        }
    }
}

#[derive(Serialize)]
struct SetItem {
    name: String,
    path: String,
    found: bool,
    transition: songfile::TransitionMode,
    /// The key as played (with any key change) and the tempo as counted, for the set list.
    key: Option<String>,
    bpm: Option<f64>,
    /// How the pad starts it, for the Next song card.
    pad_start: PadStart,
    /// Its arrangement, block by block (for picking a medley's way in).
    blocks: Vec<String>,
}

#[derive(Serialize)]
struct DrumView {
    running: bool,
    waiting: bool,
    level: u8,
    bpm: f64,
    has_kit: bool,
    kit_ready: bool,
    downloading: bool,
    over_song: bool,
    settings: DrumSettings,
}

#[derive(Serialize)]
struct AppView {
    outputs: Vec<OutputInfo>,
    output: Option<OpenOutput>,
    midi_inputs: Vec<String>,
    midi: Option<String>,
    setlist: Vec<SetItem>,
    current: Option<usize>,
    song: Option<SongView>,
    quantize: Quantize,
    count_in: bool,
    click_gain: f32,
    click_route: Route,
    master_gain: f32,
    blend: Blend,
    announce: bool,
    /// Band tonight: the parts played live.
    band: Vec<String>,
    /// Said once: the set was picked back up after a crash.
    resumed: Option<String>,
    drum: DrumView,
    /// A song being cut to on the next bar (set list place), while one plays.
    jump_to: Option<usize>,
    bindings: Vec<Binding>,
    learning: bool,
    pads: PadsView,
    /// Buses for the groups in the current song, in track-list order.
    buses: Vec<BusView>,
    /// The next song in the set is loaded and ready.
    next_ready: bool,
    free_click: FreeClickView,
    /// The loaded song has its own mix (bus levels saved with it).
    song_mix: bool,
    /// Every bus and where it goes on the interface in use (Setup → Outputs).
    all_buses: Vec<BusOut>,
    /// An Anthropic API key is saved (the arrangement assistant can be used).
    has_api_key: bool,
    /// The open saved set: (id, name).
    set: Option<(String, String)>,
}

#[derive(Serialize)]
struct BusOut {
    id: String,
    name: String,
    route: Route,
}

#[derive(Serialize)]
struct FreeClickView {
    on: bool,
    bpm: f64,
    beats_per_bar: u32,
    div: u32,
}

#[derive(Serialize)]
struct BusView {
    id: String,
    custom: bool,
    name: String,
    gain: f32,
    muted: bool,
    route: Option<Route>,
    /// Indices of this song's stems in the group.
    stems: Vec<usize>,
}

#[derive(Serialize)]
struct PadsView {
    folder: Option<String>,
    /// The pad sounds to choose from, and the one in use.
    sounds: Vec<String>,
    sound: Option<usize>,
    /// Keys with a pad file, e.g. ["C", "D", "A"].
    keys: Vec<String>,
    on: bool,
    level: f32,
    route: Route,
    /// The key the pad plays for the current song.
    song_key: Option<String>,
    /// A key picked by hand (None = the song's key).
    chosen: Option<String>,
}

fn view(state: &AppState) -> AppView {
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let output = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.info.clone());
    let ch = output.as_ref().map_or(2, |o| o.channels);
    let (bindings, learning) = {
        let map = state.core.map.lock().unwrap_or_else(|e| e.into_inner());
        (map.bindings.clone(), map.is_learning())
    };
    // Take each lock on its own line: a guard inside the struct literal below would
    // live until the end of the whole expression, and locking the same mutex twice
    // there deadlocks (that froze 0.4.0 on launch).
    let (song, song_key, stem_names, bus_mix) = {
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = g.as_ref().map(|l| l.file.stems.iter().map(|st| st.name.clone()).collect()).unwrap_or_default();
        let mix = g.as_ref().map(|l| l.file.bus_mix.clone()).unwrap_or_default();
        let sv = g.as_ref().map(SongView::from);
        (sv, g.as_ref().and_then(|l| song_key_pc(&l.file)).map(|pc| pads::NAMES[pc as usize].to_string()), names, mix)
    };
    // Buses in their own order, each with this song's tracks in track-list order.
    // Built-in buses with no tracks in this song are hidden; your own always show.
    let mut buses: Vec<BusView> = s
        .bus_list
        .iter()
        .map(|b| {
            let (gain, muted) = bus_mix.get(&b.id).map_or((b.gain, b.muted), |l| (l.gain, l.muted));
            let gain = gain.min(BUS_MAX);
            BusView { id: b.id.clone(), custom: b.custom, name: b.name.clone(), gain, muted, route: Some(s.bus_route(&b.id)), stems: vec![] }
        })
        .collect();
    for (i, n) in stem_names.iter().enumerate() {
        let id = s.bus_id_for(n);
        if let Some(b) = buses.iter_mut().find(|b| b.id == id) {
            b.stems.push(i);
        }
    }
    buses.retain(|b| b.custom || !b.stems.is_empty());
    let all_buses: Vec<BusOut> = s.bus_list.iter().map(|b| BusOut { id: b.id.clone(), name: b.name.clone(), route: s.bus_route(&b.id) }).collect();
    let midi = state.midi.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|m| m.name.clone());
    let next_ready = state.next.lock().unwrap_or_else(|e| e.into_inner()).loaded.is_some();
    let pad_choice = *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner());
    let free_click = FreeClickView { on: state.core.metro_on.load(Ordering::Acquire), bpm: s.free_click_bpm, beats_per_bar: s.free_click_bpb, div: s.free_click_div };
    let pad_on = *state.pad_on.lock().unwrap_or_else(|e| e.into_inner());
    AppView {
        outputs: audio::list_outputs(),
        output,
        midi_inputs: midi_io::inputs(),
        midi,
        setlist: s
            .setlist
            .iter()
            .map(|p| {
                let found = p.is_dir();
                let file = std::fs::read_to_string(SongFile::path(p)).ok().and_then(|t| serde_json::from_str::<SongFile>(&t).ok());
                let transition = file.as_ref().map_or(songfile::TransitionMode::Stop, |f| f.transition.mode);
                let key = file.as_ref().and_then(song_key_pc).map(|pc| pads::NAMES[pc as usize].to_string());
                let bpm = file.as_ref().map(|f| f.play_bpm() / f.felt_per_beat().max(1e-9)).filter(|b| b.is_finite() && *b > 0.0);
                let pad_start = file.as_ref().map_or(PadStart::Off, |f| f.transition.pad_start);
                let blocks = file.as_ref().map(|f| f.arrangement.iter().map(|b| b.section.clone()).collect()).unwrap_or_default();
                let name = file.map(|f| f.name).unwrap_or_else(|| p.file_name().and_then(|n| n.to_str()).unwrap_or("Song").to_string());
                SetItem { name, path: p.display().to_string(), found, transition, key, bpm, pad_start, blocks }
            })
            .collect(),
        current: s.current,
        song,
        next_ready,
        quantize: s.quantize,
        count_in: s.count_in,
        click_gain: s.click_gain,
        click_route: s.click_route.unwrap_or(songfile::default_route("click", ch)),
        master_gain: f32::from_bits(state.core.master.load(Ordering::Relaxed)),
        blend: s.blend,
        announce: s.announce,
        band: s.band.clone(),
        resumed: state.resumed.lock().unwrap_or_else(|e| e.into_inner()).take(),
        drum: {
            let ds = *state.core.drum.lock().unwrap_or_else(|e| e.into_inner());
            DrumView { running: ds.running, waiting: ds.waiting, level: ds.level, bpm: ds.bpm, has_kit: ds.has_kit, kit_ready: kit::ready(&state.core.data_dir), downloading: state.drum_loading.load(Ordering::Relaxed), over_song: s.drummer_over_song, settings: s.drum.clone() }
        },
        jump_to: *state.jump_to.lock().unwrap_or_else(|e| e.into_inner()),
        bindings,
        learning,
        buses,
        pads: PadsView {
            folder: s.pads_folder.as_ref().map(|p| p.display().to_string()),
            sounds: s.pad_sounds.iter().map(|x| x.name.clone()).collect(),
            sound: s.pad_sounds.iter().position(|x| Some(&x.folder) == s.pads_folder.as_ref()),
            keys: s.pads_folder.as_ref().map(|f| pads::scan(f).iter().enumerate().filter(|(_, p)| p.is_some()).map(|(i, _)| pads::NAMES[i].to_string()).collect()).unwrap_or_default(),
            on: pad_on,
            level: s.pad_level,
            route: s.pad_route.unwrap_or(Route::Pair(0)),
            song_key,
            chosen: pad_choice.map(|pc| pads::NAMES[pc as usize].to_string()),
        },
        free_click,
        song_mix: !bus_mix.is_empty(),
        all_buses,
        has_api_key: read_key(&state.core).is_some(),
        set: s.set_id.clone().map(|id| {
            let name = sets::read(&state.core.config_dir, &id).map(|x| x.name).unwrap_or_else(|| "My set".into());
            (id, name)
        }),
    }
}

/* ---------------- commands ---------------- */

#[tauri::command]
fn app_state(state: State<'_, AppState>) -> AppView {
    view(&state)
}

#[derive(Serialize)]
struct Status {
    snapshot: Option<Snapshot>,
    learning: bool,
    /// The next song took over (segue or crossfade): reload the view.
    song_changed: bool,
    /// The pad was switched on or off here (pad underneath): reload the view.
    pad_changed: bool,
    /// The free click is running.
    free_click: bool,
    /// Waiting for the audio interface / MIDI controller to be plugged back in.
    audio_lost: bool,
    midi_lost: bool,
    /// Each stem's peak level (0-1+) since the last status, for meters.
    levels: Vec<f32>,
    /// The master output's peak since the last status.
    master_level: f32,
    /// What the Drummer is doing.
    drum: audio::DrumState,
    /// The last MIDI message: (seconds ago, its bytes).
    midi_last: Option<(f64, Vec<u8>)>,
}

#[tauri::command]
fn status(app: AppHandle, state: State<'_, AppState>) -> Status {
    if let Some(o) = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.collect_garbage();
    }
    let song_changed = take_segue(&state);
    let snapshot = state.core.snapshot();
    LIVE.store(snapshot.is_some_and(|x| x.playing), Ordering::Relaxed);
    {
        let song = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.folder.clone());
        let (item, playing) = snapshot.map_or((0, false), |s| (s.item, s.playing));
        state.write_session(Session { song, item, playing, clean: false });
    }
    // The Drummer over a song: when it stops, the song's drums come back; when the song
    // stops under it, it carries on by itself with its own click.
    {
        let ds = *state.core.drum.lock().unwrap_or_else(|e| e.into_inner());
        let song_playing = snapshot.is_some_and(|x| x.playing);
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if s.drummer_over_song && (!ds.running && !ds.waiting || !song_playing) {
            s.drummer_over_song = false;
            if let Some(l) = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                push_mix(&state.core, &s, &l.file);
            }
            if ds.running && !song_playing {
                let ch = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(2, |o| o.info.channels);
                let r = s.click_route.unwrap_or_else(|| songfile::default_route("click", ch));
                drum_send(&state.core, rig_engine::drummer::DrumCmd::Click(true, s.click_gain, r));
            }
        }
    }
    // A modulation: the pad follows the new key.
    {
        let semis = snapshot.filter(|x| x.playing).map_or(0, |x| x.semis);
        if state.mod_semis.swap(semis, Ordering::Relaxed) != semis && *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = pad_update(&state);
        }
    }
    update_lights(&state);
    // On the tick the next song takes over, the snapshot can still be the old song's:
    // the pad logic waits for the next tick.
    let pad_changed = !song_changed && auto_pad(&state, &snapshot);
    // After this song (Stay / Cue next / Top of set), once, when it ends by itself.
    if let Some(sn) = snapshot.as_ref() {
        if sn.playing {
            state.after_done.store(false, Ordering::Relaxed);
        } else if sn.finished && !song_changed && !state.after_done.swap(true, Ordering::Relaxed) {
            let (after, mode) = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or((songfile::AfterSong::Stay, songfile::TransitionMode::Stop), |l| (l.file.transition.after, l.file.transition.mode));
            let (cur, len) = {
                let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                (s.current, s.setlist.len())
            };
            let target = match (after, mode) {
                (songfile::AfterSong::CueNext, songfile::TransitionMode::Stop) => cur.map(|c| c + 1).filter(|n| *n < len),
                (songfile::AfterSong::Top, songfile::TransitionMode::Stop) => (len > 0 && cur != Some(0)).then_some(0),
                _ => None,
            };
            if let Some(t) = target {
                let _ = app.emit("pedal", format!("song:{t}"));
            }
        }
    }
    // A cut to another song that hadn't happened yet is dropped when you stop.
    if !snapshot.as_ref().is_some_and(|s| s.playing) && state.jump_to.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
        sync_next(&app, &state);
    }
    // A master level moved from a controller: keep the saved setting in step (saved once
    // the fader has stopped moving).
    let mg = f32::from_bits(state.core.master.load(Ordering::Relaxed));
    let prev = f32::from_bits(state.master_seen.swap(mg.to_bits(), Ordering::Relaxed));
    let saved = state.settings.lock().unwrap_or_else(|e| e.into_inner()).master_gain;
    if mg != saved && mg == prev {
        state.settings.lock().unwrap_or_else(|e| e.into_inner()).master_gain = mg;
        state.save_settings();
    }
    sync_next(&app, &state);
    let learning = state.core.map.lock().unwrap_or_else(|e| e.into_inner()).is_learning();
    let n = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |l| l.file.stems.len()).min(audio::MASTER_SLOT);
    let levels = {
        let mut lv = state.core.levels.lock().unwrap_or_else(|e| e.into_inner());
        let v = (lv[..n].to_vec(), lv[audio::MASTER_SLOT]);
        lv.iter_mut().for_each(|x| *x = 0.0);
        v
    };
    let (levels, master_level) = levels;
    Status {
        snapshot,
        learning,
        song_changed,
        pad_changed,
        free_click: state.core.metro_on.load(Ordering::Acquire),
        audio_lost: state.core.audio_lost.load(Ordering::Acquire),
        midi_lost: state.core.midi_lost.load(Ordering::Acquire),
        levels,
        master_level,
        drum: *state.core.drum.lock().unwrap_or_else(|e| e.into_inner()),
        midi_last: (*state.core.midi_last.lock().unwrap_or_else(|e| e.into_inner())).map(|(t, b, n)| ((state.core.now_ms().saturating_sub(t)) as f64 / 1000.0, b[..n.min(3)].to_vec())),
    }
}

async fn reload_current(state: &AppState) -> Result<(), String> {
    let folder = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.folder.clone());
    let Some(folder) = folder else { return Ok(()) };
    let (sr, ch) = {
        let out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
        let o = out.as_ref().ok_or("No audio output is open.")?;
        (o.info.sample_rate, o.info.channels)
    };
    let loaded = tauri::async_runtime::spawn_blocking(move || load(&folder, sr, ch)).await.map_err(|e| e.to_string())??;
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    install(&state.core, &settings, &loaded)?;
    *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
    Ok(())
}

#[tauri::command]
async fn choose_output(app: AppHandle, state: State<'_, AppState>, name: Option<String>) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback before changing the audio output.".into());
    }
    let info = open_output(&state.core, &app, name)?;
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.output = Some(info.name.clone());
        s.out_channels = info.channels;
        s.switch_device(&info.name);
    }
    state.save_settings();
    *state.pad_key.lock().unwrap_or_else(|e| e.into_inner()) = None; // the new output starts without a pad
    reload_current(&state).await?;
    drum_kit_install(&app);
    let _ = pad_update(&state);
    Ok(view(&state))
}

#[tauri::command]
fn choose_midi(app: AppHandle, state: State<'_, AppState>, name: Option<String>) -> Result<AppView, String> {
    *state.midi.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if let Some(n) = &name {
        let port = start_midi(&state.core, &app, n)?;
        *state.midi.lock().unwrap_or_else(|e| e.into_inner()) = Some(port);
        // A MIDImix or APC mini with nothing assigned yet gets its ready-made layout.
        let fresh = state.core.map.lock().unwrap_or_else(|e| e.into_inner()).bindings.is_empty();
        if let (true, Some(l)) = (fresh, layout_for(n)) {
            state.core.map.lock().unwrap_or_else(|e| e.into_inner()).bindings = l;
            state.core.save_map();
        }
    }
    open_lights(&state, name.as_deref());
    state.settings.lock().unwrap_or_else(|e| e.into_inner()).midi = name;
    state.save_settings();
    Ok(view(&state))
}

#[tauri::command]
async fn add_songs(app: AppHandle, state: State<'_, AppState>) -> Result<AppView, String> {
    let picked = app.dialog().file().set_title("Choose song folders (one folder of stems per song)").blocking_pick_folders();
    if let Some(folders) = picked {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        for f in folders {
            if let Ok(p) = f.into_path() {
                if !s.setlist.contains(&p) {
                    s.setlist.push(p);
                }
            }
        }
    }
    state.save_settings();
    Ok(view(&state))
}

#[tauri::command]
fn remove_song(state: State<'_, AppState>, index: usize) -> Result<AppView, String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if index >= s.setlist.len() {
            return Err("That song isn't in the set.".into());
        }
        if s.current == Some(index) {
            if state.core.playing() {
                return Err("Stop playback before removing the current song.".into());
            }
            s.current = None;
            *state.song.lock().unwrap_or_else(|e| e.into_inner()) = None;
        } else if let Some(c) = s.current.filter(|&c| c > index) {
            s.current = Some(c - 1);
        }
        s.setlist.remove(index);
    }
    state.save_settings();
    Ok(view(&state))
}

#[tauri::command]
fn move_song(state: State<'_, AppState>, index: usize, delta: i32) -> Result<AppView, String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        let j = index as i64 + delta as i64;
        if index >= s.setlist.len() || j < 0 || j as usize >= s.setlist.len() {
            drop(s);
            return Ok(view(&state));
        }
        let j = j as usize;
        s.setlist.swap(index, j);
        s.current = s.current.map(|c| if c == index { j } else if c == j { index } else { c });
    }
    state.save_settings();
    Ok(view(&state))
}

#[tauri::command]
async fn select_song(state: State<'_, AppState>, index: usize) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback to change songs.".into());
    }
    flush_saves(&state);
    let folder = state.settings.lock().unwrap_or_else(|e| e.into_inner()).setlist.get(index).cloned().ok_or("That song isn't in the set.")?;
    // The song that's loaded: back to its top, nothing to load.
    let here = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|l| l.folder == folder) && state.settings.lock().unwrap_or_else(|e| e.into_inner()).current == Some(index);
    if here {
        state.core.send(Command::Locate(0));
        return Ok(view(&state));
    }
    let (sr, ch) = {
        let out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
        let o = out.as_ref().ok_or("No audio output is open. Pick one at the top of the window.")?;
        (o.info.sample_rate, o.info.channels)
    };
    // The next song is usually loaded already.
    let ready = {
        let mut n = state.next.lock().unwrap_or_else(|e| e.into_inner());
        let hit = n.loaded.as_ref().is_some_and(|l| l.folder == folder && l.sample_rate == sr);
        if hit {
            n.queued = None;
            n.loaded.take()
        } else {
            None
        }
    };
    let loaded = match ready {
        Some(l) => l,
        None => tauri::async_runtime::spawn_blocking(move || load(&folder, sr, ch)).await.map_err(|e| e.to_string())??,
    };
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    install(&state.core, &settings, &loaded)?;
    if !SongFile::path(&loaded.folder).exists() {
        let _ = loaded.file.save(&loaded.folder);
    }
    // Back after a crash: the song comes back at the block it was playing (stopped).
    // (kept until the song it belongs to loads, whatever is picked first)
    let back = {
        let mut r = state.recovered.lock().unwrap_or_else(|e| e.into_inner());
        if r.as_ref().is_some_and(|(f, _)| *f == loaded.folder) { r.take() } else { None }
    };
    match back {
        Some((f, item)) if f == loaded.folder && item < loaded.arr.items.len() => {
            state.core.send(Command::Locate(item));
            let section = loaded.arr.items.get(item).and_then(|it| loaded.song.sections.get(it.section)).map(|s| s.name.clone()).unwrap_or_default();
            *state.resumed.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("The app closed while {} was playing. It's back at {section}: press play to carry on.", loaded.file.name));
        }
        _ => {}
    }
    *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
    state.settings.lock().unwrap_or_else(|e| e.into_inner()).current = Some(index);
    state.save_settings();
    // A pad that's playing stays as it is when you switch songs by hand: it moves to the
    // new song's key when you press play (or you turn it off).
    if *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) {
        let sounding = *state.pad_key.lock().unwrap_or_else(|e| e.into_inner());
        *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = sounding;
        state.pad_hold.store(sounding.is_some(), Ordering::Relaxed);
    } else {
        *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = None;
        state.pad_hold.store(false, Ordering::Relaxed);
    }
    let _ = pad_update(&state);
    Ok(view(&state))
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum UiCmd {
    PlayStop,
    Stop,
    Next,
    SkipAhead,
    Repeat,
    Vamp,
    CancelJump,
    Goto { block: usize },
    Seek { block: usize, frame: u64 },
    Quantize { q: Quantize },
    CountIn { on: bool },
    Click { on: bool },
    ClickGain { gain: f32 },
    MasterGain { gain: f32 },
    Blend { blend: Blend },
    Announce { on: bool },
    ClickDiv { div: u8 },
    ClickMix { mix: rig_engine::ClickMix },
    ClickRoute { route: Route },
    StemGain { stem: usize, gain: f32 },
    StemMute { stem: usize, muted: bool },
    /// Mute without saving (used for solo).
    StemMuteLive { stem: usize, muted: bool },
    BusGain { bus: String, gain: f32 },
    BusMute { bus: String, muted: bool },
    /// None: the group's stems use their own outputs.
    BusRoute { bus: String, route: Option<Route> },
    /// Fade the song out over this many bars and stop.
    FadeOut { bars: f64 },
}

/// Sets a bus's level or mute in the song's own mix (or the default mix with no song).
fn set_bus_level(s: &mut Settings, song: Option<&mut Loaded>, bus: &str, gain: Option<f32>, muted: Option<bool>, save_song: &mut bool, save_settings: &mut bool) {
    let Some(def) = s.bus_list.iter().find(|b| b.id == bus).map(|b| songfile::BusLevel { gain: b.gain, muted: b.muted }) else { return };
    match song {
        Some(l) => {
            let e = l.file.bus_mix.entry(bus.to_string()).or_insert(def);
            if let Some(g) = gain {
                e.gain = g;
            }
            if let Some(m) = muted {
                e.muted = m;
            }
            *save_song = true;
        }
        None => {
            if let Some(b) = s.bus_mut(bus) {
                if let Some(g) = gain {
                    b.gain = g;
                }
                if let Some(m) = muted {
                    b.muted = m;
                }
            }
            *save_settings = true;
        }
    }
}

/// The song's own mix: "reset" goes back to the default mix; "default" makes this
/// song's mix the default for songs you haven't mixed.
#[tauri::command]
fn song_mix(state: State<'_, AppState>, action: String) -> Result<AppView, String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner()); // settings, then song (see cmd)
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_mut().ok_or("Load a song first.")?;
        match action.as_str() {
            "reset" => l.file.bus_mix.clear(),
            "default" => {
                for (id, lv) in &l.file.bus_mix {
                    if let Some(b) = s.bus_mut(id) {
                        b.gain = lv.gain;
                        b.muted = lv.muted;
                    }
                }
            }
            _ => return Err("Unknown mix action.".into()),
        }
        l.file.save(&l.folder)?;
        push_mix(&state.core, &s, &l.file);
    }
    state.save_settings();
    Ok(view(&state))
}

/// "Fade out now": the tracks and guide fade over `bars` of the song's bars; the click
/// keeps going until you stop (like MultiTracks Playback).
fn fade_out(state: &AppState, bars: f64) {
    let frames = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| (bars.max(0.25) * l.song.frames_per_bar()).round() as u64);
    if let Some(f) = frames {
        state.core.send(Command::FadeTracks(f));
    }
}

#[tauri::command]
fn cmd(state: State<'_, AppState>, c: UiCmd) -> Result<(), String> {
    let core = &state.core;
    let mut save_song = false;
    let mut save_settings = false;
    {
        // Lock order everywhere: settings, then song (the other way round can deadlock with
        // the status poll or the controller).
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        match c {
            UiCmd::PlayStop => {
                core.send(if core.playing() { Command::Stop } else { Command::Play });
            }
            UiCmd::Stop => {
                core.send(Command::Stop);
            }
            UiCmd::Next => {
                core.send(Command::Next);
            }
            UiCmd::SkipAhead => {
                core.send(Command::Next);
                core.send(Command::Next);
            }
            UiCmd::Repeat => {
                core.send(Command::RepeatCurrent);
            }
            UiCmd::Vamp => {
                core.send(Command::ToggleVamp);
            }
            UiCmd::CancelJump => {
                core.send(Command::CancelJump);
            }
            UiCmd::FadeOut { bars } => {
                // Tracks and guide fade; the click carries on until you stop.
                if let Some(l) = song.as_ref() {
                    core.send(Command::FadeTracks((bars.max(0.25) * l.song.frames_per_bar()).round() as u64));
                }
            }
            UiCmd::Goto { block } => {
                core.send(Command::Goto(block));
            }
            UiCmd::Seek { block, frame } => {
                core.send(Command::Seek(block, frame));
            }
            UiCmd::Quantize { q } => {
                s.quantize = q;
                save_settings = true;
                core.send(Command::SetQuantize(q));
            }
            UiCmd::CountIn { on } => {
                s.count_in = on;
                save_settings = true;
                core.send(Command::SetCountIn(on));
            }
            UiCmd::ClickMix { mix } => {
                if let Some(l) = song.as_mut() {
                    l.file.click_mix = mix;
                    save_song = true;
                }
                core.send(Command::SetClickMix(mix));
            }
            UiCmd::ClickDiv { div } => {
                let div = div.clamp(1, 4);
                if let Some(l) = song.as_mut() {
                    l.file.click_div = div;
                    save_song = true;
                }
                core.send(Command::SetClickDiv(div));
            }
            UiCmd::Announce { on } => {
                s.announce = on;
                save_settings = true;
            }
            UiCmd::Blend { blend } => {
                s.blend = blend;
                save_settings = true;
                if let Some(l) = song.as_ref() {
                    core.send(Command::SetJoinTail(blend_frames(blend, l)));
                }
            }
            UiCmd::MasterGain { gain } => {
                s.master_gain = if gain.is_finite() { gain.clamp(0.0, MAX_GAIN) } else { 1.0 };
                save_settings = true;
                core.master.store(s.master_gain.to_bits(), Ordering::Relaxed);
            }
            UiCmd::ClickGain { gain } => {
                s.click_gain = gain;
                save_settings = true;
                core.send(Command::SetClickGain(gain));
            }
            UiCmd::ClickRoute { route } => {
                s.click_route = Some(route);
                save_settings = true;
                core.send(Command::SetClickRoute(route));
            }
            UiCmd::Click { on } => {
                if let Some(l) = song.as_mut() {
                    l.file.click = on;
                    save_song = true;
                }
                core.send(Command::SetClick(on));
            }
            UiCmd::StemGain { stem, gain } => {
                if let Some(st) = song.as_mut().and_then(|l| l.file.stems.get_mut(stem)) {
                    st.gain = gain;
                    save_song = true;
                }
                if let Some(l) = song.as_ref() {
                    if let Some(st) = l.file.stems.get(stem) {
                        core.send(Command::SetStemGain(stem, effective(&s, &l.file, st).0));
                    }
                }
            }
            UiCmd::StemMute { stem, muted } => {
                if let Some(st) = song.as_mut().and_then(|l| l.file.stems.get_mut(stem)) {
                    st.muted = muted;
                    save_song = true;
                }
                if let Some(l) = song.as_ref() {
                    if let Some(st) = l.file.stems.get(stem) {
                        core.send(Command::SetStemMute(stem, effective(&s, &l.file, st).1));
                    }
                }
            }
            UiCmd::StemMuteLive { stem, muted } => {
                let bus_muted = song.as_ref().and_then(|l| l.file.stems.get(stem).map(|st| effective(&s, &l.file, st).1)).unwrap_or(false);
                core.send(Command::SetStemMute(stem, muted || bus_muted));
            }
            // Bus levels are part of the song's own mix (the default mix is only for
            // songs you haven't mixed). With no song loaded they set the default.
            UiCmd::BusGain { bus, gain } => {
                set_bus_level(&mut s, song.as_mut(), &bus, Some(if gain.is_finite() { gain.clamp(0.0, BUS_MAX) } else { 1.0 }), None, &mut save_song, &mut save_settings);
                if let Some(l) = song.as_ref() {
                    push_mix(core, &s, &l.file);
                }
            }
            UiCmd::BusMute { bus, muted } => {
                set_bus_level(&mut s, song.as_mut(), &bus, None, Some(muted), &mut save_song, &mut save_settings);
                if let Some(l) = song.as_ref() {
                    push_mix(core, &s, &l.file);
                }
            }
            UiCmd::BusRoute { bus, route } => {
                if let Some(b) = s.bus_mut(&bus) {
                    b.route = route;
                }
                save_settings = true;
                if let Some(l) = song.as_ref() {
                    push_mix(core, &s, &l.file);
                }
            }
        }
        if save_song {
            if let Some(l) = song.as_mut() {
                // Keep the in-memory song in step so a rebuild keeps the mix.
                for (i, st) in l.file.stems.iter().enumerate() {
                    if let Some(m) = l.song.stems.get_mut(i) {
                        m.gain = st.gain;
                        m.muted = st.muted;
                        m.route = st.route;
                    }
                }
                // Saved once the fader settles (a controller fader sends ~100 moves a second).
                state.save_song_due.store(true, Ordering::Release);
            }
        }
    }
    if save_settings {
        state.save_settings_due.store(true, Ordering::Release);
    }
    Ok(())
}

/// Saves what changed, off the controller and screen threads, at most a few times a second.
fn saver(app: AppHandle) {
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let Some(st) = app.try_state::<AppState>() else { continue };
        flush_saves(&st);
    }
}

fn flush_saves(st: &AppState) {
    // Free what the audio thread has finished with, even if the screen isn't polling
    // (a hidden window can be slowed down by macOS).
    if let Some(o) = st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.collect_garbage();
    }
    if st.save_settings_due.swap(false, Ordering::AcqRel) {
        st.save_settings();
    }
    if st.save_song_due.swap(false, Ordering::AcqRel) {
        let f = st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| (l.folder.clone(), l.file.clone()));
        if let Some((folder, file)) = f {
            if let Err(e) = file.save(&folder) {
                eprintln!("{e}");
            }
        }
    }
}

#[derive(Deserialize)]
struct SongMeta {
    name: String,
    bpm: f64,
    beats_per_bar: u32,
    /// The time signature's note value (4 or 8); older screens don't send it.
    #[serde(default)]
    meter_den: Option<u32>,
    offset_ms: f64,
    key: String,
    markers: Vec<Marker>,
}

fn edit_song(state: &AppState, f: impl FnOnce(&mut SongFile)) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback before editing the song.".into());
    }
    {
        let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone(); // settings, then song
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_mut().ok_or("Load a song first.")?;
        let mut file = l.file.clone();
        f(&mut file);
        let (mut s, a) = file.build(l.sample_rate, l.length)?;
        cut_guide(&mut s, &file, &l.stems, l.sample_rate);
        l.file = file;
        l.song = s;
        l.arr = a;
        install(&state.core, &settings, l)?;
        l.file.save(&l.folder)?;
    }
    Ok(view(state))
}

#[tauri::command]
fn update_song(state: State<'_, AppState>, meta: SongMeta) -> Result<AppView, String> {
    edit_song(&state, |f| {
        f.markers_from = Some("manual".into());
        if !meta.name.trim().is_empty() {
            f.name = meta.name.trim().to_string();
        }
        let bpm = meta.bpm.clamp(30.0, 300.0);
        let offset = meta.offset_ms.max(0.0);
        let den = meta.meter_den.filter(|d| [2, 4, 8, 16].contains(d)).unwrap_or(f.meter_den);
        if (bpm - f.bpm).abs() > 1e-9 || meta.beats_per_bar != f.beats_per_bar || den != f.meter_den {
            f.beat_times.clear(); // a new tempo by hand: one steady tempo
        } else if !f.beat_times.is_empty() {
            // moving the downbeat moves the whole tempo map
            let d = (offset - f.offset_ms) / 1000.0;
            f.beat_times.iter_mut().for_each(|t| *t += d);
        }
        f.bpm = bpm;
        f.beats_per_bar = meta.beats_per_bar.clamp(1, 12);
        f.meter_den = den;
        f.offset_ms = offset;
        f.key = meta.key.trim().to_string();
        let mut m = meta.markers;
        m.retain(|x| !x.name.trim().is_empty());
        m.sort_by_key(|x| x.bar);
        f.markers = m;
    })
}

/// Where the Anthropic API key for the arrangement assistant is kept: its own file in
/// the app's settings folder, readable only by you (never in settings.json or a song).
fn key_path(core: &Core) -> PathBuf {
    core.config_dir.join("anthropic-key")
}

fn read_key(core: &Core) -> Option<String> {
    std::fs::read_to_string(key_path(core)).ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

/// Saves (or, with an empty key, removes) the API key.
#[tauri::command]
fn set_api_key(state: State<'_, AppState>, key: String) -> Result<AppView, String> {
    let p = key_path(&state.core);
    let key = key.trim();
    if key.is_empty() {
        let _ = std::fs::remove_file(&p);
    } else {
        std::fs::write(&p, key).map_err(|e| format!("Couldn't save the key: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(view(&state))
}

/// Plain-words arrangement change: returns a proposal; nothing changes until the UI
/// applies it with set_arrangement.
#[tauri::command]
async fn ask_arrangement(state: State<'_, AppState>, request: String, blocks: Vec<assistant::BlockIn>) -> Result<assistant::Proposal, String> {
    let key = read_key(&state.core).ok_or("Add your Anthropic API key in Setup → Arrangement assistant to type changes in plain words. A plain list (I, V1, C1 x2, B) works without it.")?;
    let sections: Vec<(String, f64)> = {
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = g.as_ref().ok_or("Load a song first.")?;
        let bar = l.song.frames_per_bar();
        l.song.sections.iter().filter(|s| s.len() as f64 > bar * 0.05).map(|s| (s.name.clone(), s.len() as f64 / bar)).collect()
    };
    if request.trim().is_empty() {
        return Err("Type what you want to change.".into());
    }
    tauri::async_runtime::spawn_blocking(move || assistant::ask(&key, &sections, &blocks, &request)).await.map_err(|e| e.to_string())?
}

/// The song's transition into the next one, and its ending. The transition can change
/// while playing; the ending changes the arrangement, so it needs playback stopped.
#[tauri::command]
fn set_transition(state: State<'_, AppState>, transition: Transition, ending: Option<Ending>) -> Result<AppView, String> {
    let same_ending = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().ok_or("Load a song first.")?.file.ending == ending;
    let mut t = transition;
    t.bars = t.bars.clamp(0.25, 64.0);
    if same_ending {
        {
            let mut g = state.song.lock().unwrap_or_else(|e| e.into_inner());
            let l = g.as_mut().ok_or("Load a song first.")?;
            if let (Some(i), false) = (t.leave_after, l.file.arrangement.is_empty()) {
                t.leave_after = Some(i.min(l.file.arrangement.len() - 1));
            }
            l.file.transition = t;
            l.file.save(&l.folder)?;
            // The medley's way out applies to the song as it plays.
            state.core.send(Command::SetEndAfter(medley_exit(l)));
        }
        return Ok(view(&state));
    }
    if state.core.playing() {
        return Err("Stop playback before changing the ending.".into());
    }
    edit_song(&state, |f| {
        f.transition = t;
        f.ending = ending.map(|e| Ending { at: e.at.max(0.0), bars: e.bars.clamp(0.25, 64.0) });
    })
}

/// Saves a new arrangement. While playing it is swapped in live: `keep` is the
/// new index of the block that's playing, so playback carries on from there.
#[tauri::command]
async fn set_arrangement(state: State<'_, AppState>, blocks: Vec<Block>, keep: Option<usize>) -> Result<AppView, String> {
    // A modulation needs the song in the new key: render what isn't there yet (stopped only).
    let todo = {
        let song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_ref().ok_or("Load a song first.")?;
        let mut file = l.file.clone();
        file.arrangement = blocks.clone();
        let (s, arr) = file.build(l.sample_rate, l.length)?;
        let spec = layer_spec(&s, &arr);
        (!layers_cover(&l.layers, &spec)).then(|| (file, l.folder.clone(), l.stems.clone(), s, arr, l.sample_rate, l.layers.clone()))
    };
    if let Some((file, folder, stems, s, arr, sr, have)) = todo {
        if state.core.playing() {
            return Err("Stop playback to change a section's key (the new key is rendered first).".into());
        }
        let layers = tauri::async_runtime::spawn_blocking(move || render_layers(&file, &folder, &stems, &s, &arr, sr, &have)).await.map_err(|e| e.to_string())?;
        if let Some(l) = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            l.layers = layers;
        }
    }
    if !state.core.playing() {
        return edit_song(&state, |f| f.arrangement = blocks);
    }
    {
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_mut().ok_or("Load a song first.")?;
        let mut file = l.file.clone();
        file.arrangement = blocks;
        let (_, arr) = file.build(l.sample_rate, l.length)?;
        let keep = keep.or_else(|| state.core.snapshot().map(|s| s.item)).unwrap_or(0).min(arr.items.len() - 1);
        let sent = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map_or(false, |o| o.send(ToAudio::Arrange(Box::new(arr.clone()), keep)));
        if !sent {
            return Err("The audio thread is busy. Try again.".into());
        }
        l.arr = arr;
        l.file = file;
        l.file.save(&l.folder)?;
    }
    Ok(view(&state))
}

/* ---------------- drag and drop ---------------- */

#[derive(Serialize, Clone, Default)]
struct DropResult {
    songs_added: usize,
    tracks_added: Vec<String>,
    message: Option<String>,
}

/// Copies dropped audio files in next to the song's stems (the folder its first stem
/// is in), renaming instead of overwriting. Returns the new tracks' names.
fn copy_tracks(song_folder: &Path, first_stem: Option<&str>, files: &[PathBuf]) -> Result<Vec<String>, String> {
    let rel_dir = first_stem.and_then(|f| Path::new(f).parent()).map(PathBuf::from).unwrap_or_default();
    let dir = song_folder.join(&rel_dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut names = vec![];
    for src in files {
        let stem = src.file_stem().and_then(|n| n.to_str()).unwrap_or("Track").to_string();
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("wav").to_string();
        if src.parent() == Some(dir.as_path()) {
            names.push(stem); // already there
            continue;
        }
        let mut name = stem.clone();
        let mut n = 2;
        while dir.join(format!("{name}.{ext}")).exists() {
            name = format!("{stem} {n}");
            n += 1;
        }
        std::fs::copy(src, dir.join(format!("{name}.{ext}"))).map_err(|e| format!("Couldn't copy {}: {e}", src.display()))?;
        names.push(name);
    }
    Ok(names)
}

/// Folders dropped on the window become songs in the set; audio files dropped while a
/// song is loaded become new tracks of that song (starting at bar 1).
async fn handle_drop(app: &AppHandle, paths: Vec<PathBuf>) -> DropResult {
    let state = app.state::<AppState>();
    let mut r = DropResult::default();
    let (dirs, files): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.is_dir());
    let audio: Vec<PathBuf> = files.iter().filter(|p| decode::is_audio(p)).cloned().collect();
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        for d in dirs {
            if songfile::find_stems(&d).is_ok() && !s.setlist.contains(&d) {
                s.setlist.push(d);
                r.songs_added += 1;
            }
        }
    }
    if r.songs_added > 0 {
        state.save_settings();
    }
    if audio.len() < files.len() {
        r.message = Some("Some dropped files aren't audio, so they were skipped.".into());
    }
    if audio.is_empty() {
        return r;
    }
    if state.core.playing() {
        r.message = Some("Stop playback before adding tracks.".into());
        return r;
    }
    let target = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| (l.folder.clone(), l.file.stems.first().map(|s| s.file.clone())));
    let Some((folder, first)) = target else {
        r.message = Some("Load a song first, then drop audio files on it to add them as tracks.".into());
        return r;
    };
    let names = match copy_tracks(&folder, first.as_deref(), &audio) {
        Ok(n) => n,
        Err(e) => {
            r.message = Some(e);
            return r;
        }
    };
    if let Err(e) = reload_current(&state).await {
        r.message = Some(e);
        return r;
    }
    r.tracks_added = names;
    r
}

/// Bus management: make, rename and delete buses, and move a track to a bus.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum BusEdit {
    Create { name: String },
    Rename { bus: String, name: String },
    Delete { bus: String },
    /// Move every track with this name (in any song) to a bus; None = its default bus.
    Assign { track: String, bus: Option<String> },
}

#[tauri::command]
fn bus_edit(state: State<'_, AppState>, edit: BusEdit) -> Result<AppView, String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.ensure_buses();
        match edit {
            BusEdit::Create { name } => {
                let name = name.trim();
                let name = if name.is_empty() { "New bus" } else { name };
                let mut n = 1;
                let id = loop {
                    let id = format!("bus-{n}");
                    if !s.bus_list.iter().any(|b| b.id == id) {
                        break id;
                    }
                    n += 1;
                };
                s.bus_list.push(Bus { id, name: name.to_string(), custom: true, ..Default::default() });
            }
            BusEdit::Rename { bus, name } => {
                let name = name.trim().to_string();
                if name.is_empty() {
                    return Err("A bus needs a name.".into());
                }
                s.bus_mut(&bus).ok_or("That bus doesn't exist.")?.name = name;
            }
            BusEdit::Delete { bus } => {
                let b = s.bus_list.iter().find(|b| b.id == bus).ok_or("That bus doesn't exist.")?;
                if !b.custom {
                    return Err("Built-in buses can't be deleted. You can rename them, or move their tracks elsewhere.".into());
                }
                s.bus_list.retain(|b| b.id != bus);
                s.bus_of_track.retain(|_, v| *v != bus); // its tracks go back to their default bus
            }
            BusEdit::Assign { track, bus } => {
                let key = track.trim().to_ascii_lowercase();
                match bus {
                    Some(id) if s.bus_list.iter().any(|b| b.id == id) => {
                        s.bus_of_track.insert(key, id);
                    }
                    Some(_) => return Err("That bus doesn't exist.".into()),
                    None => {
                        s.bus_of_track.remove(&key);
                    }
                }
            }
        }
    }
    // Settings and the song are locked one after the other, never together.
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(l) = state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        push_mix(&state.core, &s, &l.file);
    }
    state.save_settings();
    Ok(view(&state))
}

#[tauri::command]
async fn choose_pads_folder(app: AppHandle, state: State<'_, AppState>) -> Result<AppView, String> {
    let picked = app.dialog().file().set_title("Choose your pads folder (one audio file per key)").blocking_pick_folder();
    if let Some(p) = picked.and_then(|f| f.into_path().ok()) {
        if pads::scan(&p).iter().all(|f| f.is_none()) {
            return Err("No pad files found there. Each file's name needs its key in it, like \"A Pad.wav\" or \"Pad - Bb.m4a\".".into());
        }
        {
            let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
            if !s.pad_sounds.iter().any(|x| x.folder == p) {
                s.pad_sounds.push(PadSound { name: pad_sound_name(&p), folder: p.clone() });
            }
            s.pads_folder = Some(p);
        }
        state.save_settings();
        *state.pad_key.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = pad_update(&state);
    }
    Ok(view(&state))
}

/// Switches to another pad sound (Pads tab). A playing pad crossfades to the new sound.
#[tauri::command]
fn pad_sound(state: State<'_, AppState>, index: usize, remove: Option<bool>) -> Result<AppView, String> {
    let before = state.settings.lock().unwrap_or_else(|e| e.into_inner()).pads_folder.clone();
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        let snd = s.pad_sounds.get(index).cloned().ok_or("That pad sound isn't there any more.")?;
        if remove == Some(true) {
            s.pad_sounds.remove(index);
            if s.pads_folder.as_ref() == Some(&snd.folder) {
                s.pads_folder = s.pad_sounds.first().map(|x| x.folder.clone());
            }
        } else {
            if pads::scan(&snd.folder).iter().all(|f| f.is_none()) {
                return Err(format!("Can't find the pad files for {} (was the folder moved?).", snd.name));
            }
            s.pads_folder = Some(snd.folder);
        }
    }
    state.save_settings();
    if state.settings.lock().unwrap_or_else(|e| e.into_inner()).pads_folder != before {
        *state.pad_key.lock().unwrap_or_else(|e| e.into_inner()) = None; // reload in the new sound
        if pad_update(&state).is_err() {
            // no sound left (or its files moved): the pad fades out rather than carry on
            *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = false;
            let _ = pad_update(&state);
        }
    }
    Ok(view(&state))
}

#[tauri::command]
fn pad_set(state: State<'_, AppState>, on: bool) -> Result<AppView, String> {
    if !on && state.pad_hold.swap(false, Ordering::Relaxed) {
        *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = on;
    if let Err(e) = pad_update(&state) {
        *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let _ = pad_update(&state);
        return Err(e);
    }
    Ok(view(&state))
}

/// Plays the pad in a key picked by hand (None = back to the song's key).
#[tauri::command]
fn pad_key(state: State<'_, AppState>, key: Option<String>) -> Result<AppView, String> {
    let pc = match key.as_deref() {
        Some(k) => Some(pads::pitch_class(k).ok_or(format!("\"{k}\" isn't a key."))?),
        None => None,
    };
    *state.pad_choice.lock().unwrap_or_else(|e| e.into_inner()) = pc;
    state.pad_hold.store(false, Ordering::Relaxed);
    *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = true;
    if let Err(e) = pad_update(&state) {
        *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let _ = pad_update(&state);
        return Err(e);
    }
    Ok(view(&state))
}

/// The free click: a click with no song (between songs, announcements, rehearsal).
/// It goes to the click output at the click level, and stops when a song starts.
#[tauri::command]
fn free_click(state: State<'_, AppState>, on: bool, bpm: f64, beats_per_bar: u32, div: Option<u32>) -> Result<AppView, String> {
    let bpm = bpm.clamp(30.0, 300.0);
    let bpb = beats_per_bar.clamp(1, 12);
    if on && state.core.playing() {
        return Err("A song is playing; its own click is on. Stop the song to run the free click.".into());
    }
    let (gain, route) = {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.free_click_bpm = bpm;
        s.free_click_bpb = bpb;
        if let Some(d) = div {
            s.free_click_div = d.clamp(1, 4);
        }
        (s.click_gain, s.click_route)
    };
    let div = state.settings.lock().unwrap_or_else(|e| e.into_inner()).free_click_div;
    state.save_settings();
    {
        let mut out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
        let o = out.as_mut().ok_or("No audio output is open.")?;
        let route = route.unwrap_or(songfile::default_route("click", o.info.channels));
        if !o.send(ToAudio::Metro { on, bpm, beats_per_bar: bpb, gain, route, div }) {
            return Err("The audio thread is busy. Try again.".into());
        }
    }
    state.core.metro_on.store(on, Ordering::Release);
    Ok(view(&state))
}

#[tauri::command]
fn pad_mix(state: State<'_, AppState>, level: Option<f32>, route: Option<Route>) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = level {
            s.pad_level = l.clamp(0.0, 1.5);
        }
        if let Some(r) = route {
            s.pad_route = Some(r);
        }
    }
    state.save_settings_due.store(true, Ordering::Release);
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(o) = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.send(ToAudio::PadLevel(pads::level_gain(s.pad_level)));
        o.send(ToAudio::PadRoute(s.pad_route.unwrap_or(Route::Pair(0))));
    }
    Ok(())
}

/// Makes a click (and spoken guide) song, adds it to the end of the set and returns
/// its position in the set.
#[tauri::command]
async fn create_click_song(app: AppHandle, state: State<'_, AppState>, spec: clicksong::Spec) -> Result<usize, String> {
    let root = app
        .path()
        .audio_dir()
        .or_else(|_| app.path().document_dir())
        .map_err(|e| e.to_string())?
        .join("Playback Rig")
        .join("Click Songs");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let work = state.core.data_dir.join("voice");
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let (folder, _guide) = tauri::async_runtime::spawn_blocking(move || {
        let voice = clicksong::mac_voice(work);
        clicksong::create(&root, &spec, &voice)
    })
    .await
    .map_err(|e| e.to_string())??;
    let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
    s.setlist.push(folder);
    let i = s.setlist.len() - 1;
    drop(s);
    state.save_settings();
    Ok(i)
}

/// Changes the key (semitones) and/or tempo, then re-renders the stems.
#[tauri::command]
async fn set_key_tempo(app: AppHandle, state: State<'_, AppState>, transpose: i32, bpm: Option<f64>) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback before changing the key or tempo.".into());
    }
    let (folder, sr, ch) = {
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_mut().ok_or("Load a song first.")?;
        let mut f = l.file.clone();
        f.transpose = transpose.clamp(-12, 12);
        f.target_bpm = bpm.filter(|b| (b - f.bpm).abs() > 0.004).map(|b| b.clamp(f.bpm * 0.5, f.bpm * 2.0));
        f.save(&l.folder)?;
        let out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
        let o = out.as_ref().ok_or("No audio output is open.")?;
        (l.folder.clone(), o.info.sample_rate, o.info.channels)
    };
    let _ = app.emit("analysis", AnalysisProgress { stage: "Changing key and tempo".into(), progress: 0.4 });
    let loaded = tauri::async_runtime::spawn_blocking(move || load(&folder, sr, ch)).await.map_err(|e| e.to_string())??;
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    install(&state.core, &settings, &loaded)?;
    *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
    let _ = pad_update(&state);
    Ok(view(&state))
}

/// While a song plays: cut to another song in the set on the next bar, blended (Setup →
/// Blend). The song loads in the background first. The same song again (or the one
/// playing) cancels.
#[tauri::command]
fn cut_to_song(app: AppHandle, state: State<'_, AppState>, index: usize) -> Result<AppView, String> {
    if !state.core.playing() {
        return Err("Nothing is playing: pick the song to load it.".into());
    }
    let (len, cur) = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        (s.setlist.len(), s.current)
    };
    if index >= len {
        return Err("That song isn't in the set.".into());
    }
    {
        let mut j = state.jump_to.lock().unwrap_or_else(|e| e.into_inner());
        *j = if *j == Some(index) || cur == Some(index) { None } else { Some(index) };
    }
    sync_next(&app, &state);
    Ok(view(&state))
}

/// Sets whether a track keeps its pitch on a key change; re-renders if the key is changed.
#[tauri::command]
async fn set_keep_pitch(app: AppHandle, state: State<'_, AppState>, stem: String, keep: bool) -> Result<AppView, String> {
    if state.core.playing() {
        return Err("Stop playback before changing this.".into());
    }
    let (folder, sr, ch, rerender) = {
        let mut song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_mut().ok_or("Load a song first.")?;
        let f = &mut l.file;
        f.keep_pitch.retain(|n| n != &stem);
        f.follow_key.retain(|n| n != &stem);
        if keep != f.keeps_pitch(&stem) {
            if keep { f.keep_pitch.push(stem.clone()) } else { f.follow_key.push(stem.clone()) }
        }
        f.save(&l.folder)?;
        let out = state.core.output.lock().unwrap_or_else(|e| e.into_inner());
        let o = out.as_ref().ok_or("No audio output is open.")?;
        (l.folder.clone(), o.info.sample_rate, o.info.channels, f.transpose != 0)
    };
    if rerender {
        let _ = app.emit("analysis", AnalysisProgress { stage: "Changing key".into(), progress: 0.4 });
        let loaded = tauri::async_runtime::spawn_blocking(move || load(&folder, sr, ch)).await.map_err(|e| e.to_string())??;
        let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
        install(&state.core, &settings, &loaded)?;
        *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
    }
    Ok(view(&state))
}

#[derive(Serialize)]
struct PeaksView {
    per_sec: u32,
    stems: Vec<String>,
}

#[tauri::command]
fn song_peaks(state: State<'_, AppState>) -> Option<PeaksView> {
    state.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| PeaksView { per_sec: PEAKS_PER_SEC, stems: l.peaks.clone() })
}

#[derive(Serialize, Clone)]
struct AnalysisProgress {
    stage: String,
    progress: f32,
}

#[derive(Serialize)]
struct AnalysisResult {
    view: AppView,
    heard: Vec<(f64, String)>,
    found_tempo: bool,
    sections: usize,
}

/// Reads the Click (tempo, downbeat) and Guide (section cues) stems and sets up the
/// song's markers. Downloads the speech model the first time.
#[tauri::command]
async fn analyze_song(app: AppHandle, state: State<'_, AppState>) -> Result<AnalysisResult, String> {
    if state.core.playing() {
        return Err("Stop playback before reading the guide.".into());
    }
    // Read the original recordings from disk, not the key/tempo-changed copies.
    let (click_path, guide_path, sr, bpb, bpm, known_bpm, meter) = {
        let song = state.song.lock().unwrap_or_else(|e| e.into_inner());
        let l = song.as_ref().ok_or("Load a song first.")?;
        let known_bpm = songfile::parse_folder_name(&songfile::song_title(&l.folder)).2;
        let find = |f: fn(&str) -> bool| l.file.stems.iter().find(|s| f(&s.name)).map(|s| l.folder.join(&s.file));
        (find(songfile::is_click), find(songfile::is_guide), l.sample_rate, l.file.beats_per_bar, l.file.bpm, known_bpm, (l.file.beats_per_bar, l.file.meter_den))
    };
    if click_path.is_none() && guide_path.is_none() {
        return Err("This song has no Click or Guide stem to read. Add sections by hand in the Song panel.".into());
    }
    let (click, guide) = tauri::async_runtime::spawn_blocking(move || {
        let read = |p: Option<PathBuf>| p.map(|p| decode::decode(&p, sr)).transpose();
        Ok::<_, String>((read(click_path)?, read(guide_path)?))
    })
    .await
    .map_err(|e| e.to_string())??;
    // A song still on the 4/4 default: the click's accents may say 6/8 or 3/4. The grid then
    // counts the click's pulse (eighths in 6/8), at the multiple of the folder's tempo it matches.
    let (bpb, known_bpm, new_meter) = match (meter == (4, 4)).then(|| click.as_ref().and_then(|c| guide::meter_from_click(&guide::to_mono(c), sr))).flatten() {
        Some((n, d, pulse)) if (n, d) != (4, 4) => {
            let base = known_bpm.unwrap_or(bpm);
            let k = [base, 2.0 * base, 3.0 * base].into_iter().find(|c| (c / pulse - 1.0).abs() < 0.02).unwrap_or((pulse * 100.0).round() / 100.0);
            (n, Some(k), Some((n, d)))
        }
        _ => (bpb, known_bpm, None),
    };
    let data_dir = state.core.data_dir.clone();
    let h = app.clone();
    let analysis = tauri::async_runtime::spawn_blocking(move || {
        let emit = |stage: &str, p: f32| {
            let _ = h.emit("analysis", AnalysisProgress { stage: stage.into(), progress: p });
        };
        let model = match &guide {
            Some(_) => Some(model::ensure(&data_dir, |p| emit("Downloading the speech model (one time, about 150 MB)", p))?),
            None => None,
        };
        guide::analyze(click.as_ref(), guide.as_ref(), sr, bpb, bpm, known_bpm, model.as_deref(), |s, p| emit(s, p))
    })
    .await
    .map_err(|e| e.to_string())??;
    let found_tempo = analysis.bpm.is_some();
    let sections = analysis.markers.len();
    let view = edit_song(&state, |f| {
        if analysis.bpm.is_some() || analysis.offset_ms.is_some() {
            f.beat_times.clear(); // reading the guide sets one steady tempo
        }
        if let Some((n, d)) = new_meter {
            f.beats_per_bar = n;
            f.meter_den = d;
            if let Some(k) = known_bpm {
                f.bpm = k;
            }
        }
        if let Some(b) = analysis.bpm {
            f.bpm = b;
        }
        if let Some(o) = analysis.offset_ms {
            f.offset_ms = o;
        }
        if !analysis.markers.is_empty() {
            f.markers = analysis.markers.clone();
            f.arrangement = vec![];
        }
        f.markers_from = Some(if analysis.markers.is_empty() { "manual" } else { "guide" }.into());
        f.guide_read = true; // kept on later loads, even when the Ableton set has sections
        if analysis.offset_ms.is_some() {
            f.grid_version = songfile::GRID_VERSION; // the guide reading already put bar 1 on the click
        }
    })?;
    Ok(AnalysisResult { view, heard: analysis.heard, found_tempo, sections })
}

/// Check the set: the rig, the routing and every song, before the service.
#[tauri::command]
async fn check_set(state: State<'_, AppState>) -> Result<Vec<preflight::Check>, String> {
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let open = state.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| (o.info.name.clone(), o.info.channels));
    let midi_connected = state.midi.lock().unwrap_or_else(|e| e.into_inner()).is_some() && !state.core.midi_lost.load(Ordering::Relaxed);
    let master = f32::from_bits(state.core.master.load(Ordering::Relaxed));
    let setlist = s.setlist.clone();
    let checks = tauri::async_runtime::spawn_blocking(move || {
        let ch = open.as_ref().map_or(2, |o| o.1);
        let songs: Vec<_> = setlist
            .iter()
            .map(|p| {
                let f = if p.is_dir() { SongFile::scan(p, ch) } else { Err("the song's folder is missing (moved or renamed?).".to_string()) };
                (p.clone(), f)
            })
            .collect();
        let found = s.pads_folder.as_deref().map(pads::scan).unwrap_or_default();
        let rig = preflight::Rig {
            want_output: s.output.as_deref(),
            open_output: open.as_ref().map(|(n, c)| (n.as_str(), *c)),
            click: s.bus_route("cues"),
            guide: s.bus_route("guide"),
            foh: s.bus_route("drums"),
            builtin_click: s.click_route.unwrap_or_else(|| songfile::default_route("click", ch)),
            want_midi: s.midi.as_deref(),
            midi_connected,
            on_battery: preflight::on_battery(),
            master_gain: master,
            pads_folder: s.pads_folder.as_deref(),
            pad_keys: std::array::from_fn(|i| found[i].is_some()),
            band: &s.band,
        };
        preflight::run(&rig, &songs)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(checks)
}

/// Band tonight: which parts the band plays live (their tracks go quiet in every song).
#[tauri::command]
fn set_band(app: AppHandle, state: State<'_, AppState>, parts: Vec<String>) -> Result<AppView, String> {
    apply_band(&app, &state, parts);
    Ok(view(&state))
}

fn apply_band(app: &AppHandle, state: &AppState, parts: Vec<String>) {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.band = songfile::BAND_PARTS.iter().filter(|p| parts.iter().any(|x| x == *p)).map(|p| p.to_string()).collect();
        let g = state.song.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = g.as_ref() {
            push_mix(&state.core, &s, &l.file);
        }
    }
    state.save_settings();
    sync_next(app, state);
}

/* ---------------- the Drummer ---------------- */

fn drum_send(core: &Core, c: rig_engine::drummer::DrumCmd) {
    if let Some(o) = core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        o.send(ToAudio::Drum(c));
    }
}

/// Hands the kit to the audio thread, loading it (at the output's rate) if needed. Off the
/// audio thread; does nothing until the kit has been downloaded.
fn drum_kit_install(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let st = app.state::<AppState>();
        if !kit::ready(&st.core.data_dir) {
            return;
        }
        let Some(sr) = st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.info.sample_rate) else { return };
        let have = st.drum_kit.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(r, _)| *r == sr).map(|(_, k)| k.clone());
        let k = match have {
            Some(k) => k,
            None => match kit::load(&kit::folder(&st.core.data_dir), sr) {
                Ok(k) => {
                    *st.drum_kit.lock().unwrap_or_else(|e| e.into_inner()) = Some((sr, k.clone()));
                    k
                }
                Err(e) => {
                    let _ = app.emit("audio-error", e);
                    return;
                }
            },
        };
        if let Some(o) = st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            o.send(ToAudio::DrumKit(Box::new(k)));
        }
        drum_configure(&st);
        let _ = app.emit("pedal", "refresh");
    });
}

/// Level and output (front of house: wherever the drums bus goes).
fn drum_configure(st: &AppState) {
    use rig_engine::drummer::DrumCmd;
    let s = st.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    drum_send(&st.core, DrumCmd::Gain(s.drum.gain));
    drum_send(&st.core, DrumCmd::Route(s.bus_route("drums")));
}

/// What can be asked of the Drummer, from the screen or the controller.
#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(tag = "type")]
enum DrumUi {
    StartStop,
    Cue { cue: DrumCue },
    Level { level: u8 },
    Intensity { x: f32 },
    Tempo { bpm: f64 },
    Tap,
    Faster,
    Half { on: bool },
    Meter { compound: bool },
    Gain { gain: f32 },
}

#[derive(Deserialize, Clone, Copy, Debug)]
enum DrumCue {
    Fill,
    Build,
    Drop,
    Hit,
    Stop,
}

/// Does what was asked; a message for the screen when it can't.
fn drum_do(app: &AppHandle, st: &AppState, a: DrumUi) -> Result<(), String> {
    use rig_engine::drummer::{Cue, DrumCmd};
    let ds = *st.core.drum.lock().unwrap_or_else(|e| e.into_inner());
    let song_playing = st.core.playing();
    let mut save = true;
    match a {
        DrumUi::StartStop => {
            save = false;
            if ds.waiting {
                drum_send(&st.core, DrumCmd::Halt);
            } else if ds.running {
                drum_send(&st.core, DrumCmd::Cue(Cue::Stop));
            } else {
                if !ds.has_kit {
                    return Err(if st.drum_loading.load(Ordering::Relaxed) { "The drum kit is still downloading.".into() } else { "Download the drum kit first (Live → Drummer).".into() });
                }
                drum_configure(st);
                let s = st.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
                drum_send(&st.core, DrumCmd::Intensity(s.drum.intensity));
                drum_send(&st.core, DrumCmd::HalfTime(s.drum.half));
                // The free click and the Drummer's click would double up.
                if st.core.metro_on.load(Ordering::Acquire) {
                    let _ = free_click(app.state::<AppState>(), false, s.free_click_bpm, s.free_click_bpb, None);
                }
                let song_meter = st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| (l.file.beats_per_bar, l.file.meter_den == 8 && l.file.beats_per_bar % 3 == 0));
                match (song_playing, song_meter) {
                    (true, Some((beats, compound))) => {
                        // Over the song: in on its next bar, at its tempo; its click stays, its drums go quiet.
                        drum_send(&st.core, DrumCmd::Meter(beats, compound));
                        drum_send(&st.core, DrumCmd::Click(false, 0.0, Route::Pair(0)));
                        drum_send(&st.core, DrumCmd::StartSynced);
                        let mut s2 = st.settings.lock().unwrap_or_else(|e| e.into_inner());
                        s2.drummer_over_song = true;
                        if let Some(l) = st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                            push_mix(&st.core, &s2, &l.file);
                        }
                    }
                    _ => {
                        let ch = st.core.output.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(2, |o| o.info.channels);
                        drum_send(&st.core, DrumCmd::Tempo(s.drum.bpm));
                        drum_send(&st.core, DrumCmd::Meter(s.drum.beats, s.drum.compound));
                        drum_send(&st.core, DrumCmd::Click(true, s.click_gain, s.click_route.unwrap_or_else(|| songfile::default_route("click", ch))));
                        drum_send(&st.core, DrumCmd::Start);
                    }
                }
            }
        }
        DrumUi::Cue { cue } => {
            save = false;
            if !ds.running {
                return Err("Start the Drummer first.".into());
            }
            let c = match cue {
                DrumCue::Fill => Cue::Fill,
                DrumCue::Build => Cue::Build,
                DrumCue::Drop => Cue::Drop,
                DrumCue::Hit => Cue::Hit,
                DrumCue::Stop => Cue::Stop,
            };
            drum_send(&st.core, DrumCmd::Cue(c));
        }
        DrumUi::Level { level } => {
            let x = if level == 0 { 0.0 } else { (level.min(5) as f32 - 0.5) / 5.0 };
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.intensity = x;
            drum_send(&st.core, DrumCmd::Intensity(x));
        }
        DrumUi::Intensity { x } => {
            let x = x.clamp(0.0, 1.0);
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.intensity = x;
            drum_send(&st.core, DrumCmd::Intensity(x));
        }
        DrumUi::Tempo { bpm } => {
            if st.settings.lock().unwrap_or_else(|e| e.into_inner()).drummer_over_song {
                return Err("The Drummer follows the song's tempo while the song plays.".into());
            }
            let bpm = bpm.clamp(40.0, 220.0);
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.bpm = bpm;
            drum_send(&st.core, DrumCmd::Tempo(bpm));
        }
        DrumUi::Tap => {
            let now = st.core.now_ms();
            let bpm = {
                let mut t = st.drum_taps.lock().unwrap_or_else(|e| e.into_inner());
                t.retain(|x| now.saturating_sub(*x) < 2500);
                t.push(now);
                (t.len() >= 3).then(|| 60_000.0 / ((t[t.len() - 1] - t[0]) as f64 / (t.len() - 1) as f64))
            };
            save = false;
            if let Some(b) = bpm {
                // In 6/8 you tap the big beat (three eighths); the Drummer counts eighths.
                let b = if st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.compound { b * 3.0 } else { b };
                return drum_do(app, st, DrumUi::Tempo { bpm: (b * 2.0).round() / 2.0 });
            }
        }
        DrumUi::Faster => {
            if st.settings.lock().unwrap_or_else(|e| e.into_inner()).drummer_over_song {
                return Err("The Drummer follows the song's tempo while the song plays.".into());
            }
            let to = (ds.bpm.max(40.0) + 8.0).min(220.0);
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.bpm = to;
            drum_send(&st.core, DrumCmd::GlideTo(to, 4));
        }
        DrumUi::Half { on } => {
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.half = on;
            drum_send(&st.core, DrumCmd::HalfTime(on));
        }
        DrumUi::Meter { compound } => {
            {
                let mut s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
                s.drum.compound = compound;
                s.drum.beats = if compound { 6 } else { 4 };
            }
            if !st.settings.lock().unwrap_or_else(|e| e.into_inner()).drummer_over_song {
                drum_send(&st.core, DrumCmd::Meter(if compound { 6 } else { 4 }, compound));
            }
        }
        DrumUi::Gain { gain } => {
            st.settings.lock().unwrap_or_else(|e| e.into_inner()).drum.gain = gain.clamp(0.0, MAX_GAIN);
            drum_configure(st);
        }
    }
    if save {
        st.save_settings();
    }
    Ok(())
}

#[tauri::command]
fn drummer(app: AppHandle, state: State<'_, AppState>, a: DrumUi) -> Result<AppView, String> {
    drum_do(&app, &state, a)?;
    std::thread::sleep(Duration::from_millis(15)); // let the audio thread take it in for the view
    Ok(view(&state))
}

/// Downloads the drum kit (once), then loads it.
#[tauri::command]
async fn drum_download(app: AppHandle, state: State<'_, AppState>) -> Result<AppView, String> {
    if state.drum_loading.swap(true, Ordering::AcqRel) {
        return Err("The drum kit is already downloading.".into());
    }
    let dir = state.core.data_dir.clone();
    let h = app.clone();
    let r = tauri::async_runtime::spawn_blocking(move || kit::download(&dir, |p| {
        let _ = h.emit("drum-download", p);
    }))
    .await
    .map_err(|e| e.to_string())?;
    state.drum_loading.store(false, Ordering::Release);
    r?;
    drum_kit_install(&app);
    Ok(view(&state))
}

/// The controller is an Akai APC mini mk2 (its Control port, not Notes).
fn is_apc(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("apc mini") && !n.contains("notes")
}

/// The ready-made layout for this controller, if there is one.
fn layout_for(name: &str) -> Option<Vec<Binding>> {
    if is_apc(name) {
        Some(midi::apc_mini_mk2())
    } else if is_midimix(name) {
        Some(midi::midimix())
    } else {
        None
    }
}

/// Opens the APC's lights (or closes them for any other controller).
fn open_lights(state: &AppState, name: Option<&str>) {
    *state.lights.lock().unwrap_or_else(|e| e.into_inner()) = name.filter(|n| is_apc(n)).and_then(midi_io::open_out).map(|c| (c, None));
}

/// Sends the APC's lights that changed since the last time.
fn update_lights(state: &AppState) {
    let mut g = state.lights.lock().unwrap_or_else(|e| e.into_inner());
    let Some((conn, shown)) = g.as_mut() else { return };
    let snap = state.core.snapshot();
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
    let song = state.song.lock().unwrap_or_else(|e| e.into_inner());
    let blocks: Vec<String> = song.as_ref().map(|l| l.arr.items.iter().map(|it| l.song.sections.get(it.section).map(|x| x.name.clone()).unwrap_or_default()).collect()).unwrap_or_default();
    let mut band = [false; 6];
    for (i, p) in songfile::BAND_PARTS.iter().enumerate() {
        band[i] = s.band.iter().any(|b| b == p);
    }
    let mut bus_muted = [false; 8];
    for (i, b) in s.bus_list.iter().take(8).enumerate() {
        bus_muted[i] = bus_level(&s, song.as_ref(), &b.id).1;
    }
    let l = apc::Lights {
        songs: s.setlist.len(),
        current: s.current,
        cut_to: *state.jump_to.lock().unwrap_or_else(|e| e.into_inner()),
        blocks: &blocks,
        block: song.as_ref().and(snap.map(|x| x.item)),
        pending: snap.and_then(|x| x.pending),
        playing: snap.is_some_and(|x| x.playing),
        vamp: snap.is_some_and(|x| x.vamp),
        fading: snap.is_some_and(|x| x.tracks_out),
        pad: *state.pad_on.lock().unwrap_or_else(|e| e.into_inner()),
        free_click: state.core.metro_on.load(Ordering::Acquire),
        band,
        bus_muted,
        drum: {
            let ds = *state.core.drum.lock().unwrap_or_else(|e| e.into_inner());
            (ds.running, ds.waiting, ds.level, s.drum.half)
        },
    };
    let new = apc::lights(&l);
    for m in apc::changes(shown.as_deref(), &new) {
        if conn.send(&m).is_err() {
            *g = None;
            return;
        }
    }
    *shown = Some(new);
}

/// The controller is an Akai MIDImix (by its port name).
fn is_midimix(name: &str) -> bool {
    let n: String = name.to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    n.contains("midimix")
}

/// Replaces every assignment with the MIDImix's ready-made layout.
#[tauri::command]
fn midi_preset(state: State<'_, AppState>) -> AppView {
    let name = state.settings.lock().unwrap_or_else(|e| e.into_inner()).midi.clone().unwrap_or_default();
    state.core.map.lock().unwrap_or_else(|e| e.into_inner()).bindings = layout_for(&name).unwrap_or_else(midi::midimix);
    state.core.pickup.lock().unwrap_or_else(|e| e.into_inner()).clear();
    state.core.save_map();
    view(&state)
}

#[tauri::command]
fn midi_learn(state: State<'_, AppState>, tap: Action, hold: Option<Action>) {
    state.core.map.lock().unwrap_or_else(|e| e.into_inner()).learn(tap, hold);
}

#[tauri::command]
fn midi_cancel(state: State<'_, AppState>) {
    state.core.map.lock().unwrap_or_else(|e| e.into_inner()).cancel_learn();
}

#[tauri::command]
fn midi_unbind(state: State<'_, AppState>, index: usize) -> AppView {
    {
        let mut m = state.core.map.lock().unwrap_or_else(|e| e.into_inner());
        if index < m.bindings.len() {
            m.bindings.remove(index);
        }
    }
    state.core.save_map();
    view(&state)
}

/* ---------------- updates ---------------- */

#[derive(Serialize)]
struct UpdateInfo {
    version: String,
    current: String,
    notes: Option<String>,
}

/// Asks GitHub Releases whether a newer version exists. None = up to date.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    let u = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("Couldn't check for updates. Check the internet connection. ({e})"))?;
    Ok(u.map(|u| UpdateInfo { version: u.version.clone(), current: u.current_version.clone(), notes: u.body.clone() }))
}

/// Downloads the new version, checks its signature, installs it and restarts.
/// Refused while playing.
#[tauri::command]
async fn install_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.core.playing() {
        return Err("Stop playback before updating.".into());
    }
    let u = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("Couldn't check for updates. ({e})"))?
        .ok_or("You're already on the latest version.")?;
    let h = app.clone();
    let mut got = 0u64;
    u.download_and_install(
        move |chunk, total| {
            got += chunk as u64;
            if let Some(t) = total.filter(|t| *t > 0) {
                let _ = h.emit("update-progress", got as f32 / t as f32);
            }
        },
        || {},
    )
    .await
    .map_err(|e| format!("The update didn't install: {e}"))?;
    *state.core.output.lock().unwrap_or_else(|e| e.into_inner()) = None; // close the audio device cleanly
    mark_clean(&app);
    app.restart();
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                let app = window.app_handle().clone();
                let paths = paths.clone();
                tauri::async_runtime::spawn(async move {
                    let r = handle_drop(&app, paths).await;
                    let _ = app.emit("dropped", r);
                });
            }
        })
        .setup(|app| {
            let dir = app.path().app_config_dir()?;
            std::fs::create_dir_all(&dir)?;
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let mut settings: Settings = read_json(&dir.join("settings.json"));
            settings.ensure_buses();
            settings.ensure_pad_sounds();
            if settings.version < 1 {
                settings.count_in = false; // count-in is now off unless asked for
                settings.version = 1;
                write_json(&dir.join("settings.json"), &settings);
            }
            let _ = RENDERS.set(data_dir.join("renders"));
            // Saved sets: the first time, the set as it is becomes the first saved set
            // (its songs keep the settings they have now).
            let open = settings.set_id.clone().filter(|id| sets::read(&dir, id).is_some());
            let id = match open {
                Some(id) => id,
                None => {
                    let id = sets::new_id(&dir, "My set");
                    let set = sets::SetFile { name: "My set".into(), setlist: settings.setlist.clone(), current: settings.current, band: settings.band.clone(), modified: 0 };
                    if sets::write(&dir, &id, &set).is_ok() {
                        for f in &settings.setlist {
                            let own = f.join(songfile::FILE_NAME);
                            if own.exists() {
                                let _ = std::fs::create_dir_all(sets::songs_dir(&dir, &id));
                                let _ = std::fs::copy(&own, sets::songs_dir(&dir, &id).join(format!("{}.json", songfile::folder_key(f))));
                            }
                        }
                    }
                    settings.set_id = Some(id.clone());
                    write_json(&dir.join("settings.json"), &settings);
                    id
                }
            };
            songfile::set_song_store(Some(sets::songs_dir(&dir, &id)));
            let map: MidiMap = read_json(&dir.join("midi.json"));
            let recovered = read_json::<Session>(&dir.join("session.json")).recovered();
            let core = Arc::new(Core {
                output: Mutex::new(None),
                status: Arc::new(Mutex::new(None)),
                segues: Arc::new(AtomicU64::new(0)),
                metro_on: Arc::new(AtomicBool::new(false)),
                audio_failed: Arc::new(AtomicBool::new(false)),
                levels: Arc::new(Mutex::new([0.0; 64])),
                master: Arc::new(std::sync::atomic::AtomicU32::new(settings.master_gain.to_bits())),
                audio_lost: AtomicBool::new(false),
                midi_lost: AtomicBool::new(false),
                map: Mutex::new(map),
                pickup: Default::default(),
                drum: Default::default(),
                midi_last: Mutex::new(None),
                config_dir: dir,
                data_dir,
                start: Instant::now(),
            });
            let handle = app.handle().clone();
            let opened = open_output(&core, &handle, settings.output.clone()).or_else(|_| open_output(&core, &handle, None));
            match opened {
                Ok(info) => {
                    settings.out_channels = info.channels;
                    if settings.switch_device(&info.name) {
                        write_json(&core.config_dir.join("settings.json"), &settings);
                    }
                }
                Err(e) => eprintln!("No audio output: {e}"),
            }
            let midi = settings.midi.as_deref().and_then(|n| start_midi(&core, &handle, n).ok());
            {
                let core = core.clone();
                let h = handle.clone();
                std::thread::Builder::new().name("midi-hold".into()).spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(10));
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let ev = core.map.lock().unwrap_or_else(|e| e.into_inner()).tick(core.now_ms());
                        if let Some(ev) = ev {
                            dispatch(&core, &h, ev);
                        }
                    }));
                })?;
            }
            app.manage(AppState {
                core,
                song: Mutex::new(None),
                settings: Mutex::new(settings),
                midi: Mutex::new(midi),
                pad_on: Mutex::new(false),
                pad_key: Mutex::new(None),
                next: Mutex::new(NextSong::default()),
                seen_segues: AtomicU64::new(0),
                pad_auto: AtomicBool::new(false),
            pad_hold: AtomicBool::new(false),
            jump_to: Mutex::new(None),
            after_done: AtomicBool::new(true),
            pad_start: std::sync::atomic::AtomicU8::new(0),
            master_seen: std::sync::atomic::AtomicU32::new(0),
                pad_choice: Mutex::new(None),
                resume: Mutex::new(None),
                session: Mutex::new(Session::default()),
                recovered: Mutex::new(recovered),
                resumed: Mutex::new(None),
                lights: Mutex::new(None),
                drum_kit: Mutex::new(None),
                drum_loading: AtomicBool::new(false),
                drum_taps: Mutex::new(vec![]),
                mod_semis: std::sync::atomic::AtomicI32::new(0),
                save_song_due: AtomicBool::new(false),
                save_settings_due: AtomicBool::new(false),
            });
            drum_kit_install(app.handle());
            {
                let st = app.state::<AppState>();
                let n = st.settings.lock().unwrap_or_else(|e| e.into_inner()).midi.clone();
                if st.midi.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                    open_lights(&st, n.as_deref());
                }
            }
            {
                let h = app.handle().clone();
                std::thread::Builder::new().name("reconnect".into()).spawn(move || watch(h))?;
                let h = app.handle().clone();
                std::thread::Builder::new().name("renders".into()).spawn(move || warm_renders(h))?;
                let h = app.handle().clone();
                std::thread::Builder::new().name("saver".into()).spawn(move || saver(h))?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_state,
            status,
            choose_output,
            choose_midi,
            add_songs,
            remove_song,
            move_song,
            select_song,
            cmd,
            update_song,
            set_arrangement,
            set_transition,
            set_api_key,
            ask_arrangement,
            pad_key,
            free_click,
            song_mix,
            song_peaks,
            analyze_song,
            check_update,
            set_key_tempo,
            choose_pads_folder,
            pad_sound,
            set_keep_pitch,
            cut_to_song,
            pad_set,
            bus_edit,
            pad_mix,
            create_click_song,
            install_update,
            app_version,
            midi_preset,
            set_band,
            check_set,
            sets_list,
            set_open,
            set_new,
            set_rename,
            set_delete,
            drummer,
            drum_download,
            midi_learn,
            midi_cancel,
            midi_unbind
        ])
        .build(tauri::generate_context!())
        .expect("error while running Playback Rig")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                mark_clean(app);
            }
        });
}

/// The app is quitting normally: nothing to pick back up next time.
fn mark_clean(app: &AppHandle) {
    if let Some(st) = app.try_state::<AppState>() {
        flush_saves(&st);
        let mut s = st.session.lock().unwrap_or_else(|e| e.into_inner()).clone();
        s.clean = true;
        s.playing = false;
        write_json(&st.core.config_dir.join("session.json"), &s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn time_load() {
        let f = std::env::var("RIG_SONG").unwrap();
        let _ = RENDERS.set(std::env::temp_dir().join("rig-renders-timing"));
        for sr in [48000, 48000] {
            let t = std::time::Instant::now();
            let l = load(std::path::Path::new(&f), sr, 10).unwrap();
            eprintln!("TOTAL sr {sr}: {:?} ({} stems)", t.elapsed(), l.stems.len());
        }
    }

    /// Renders a modulation demo: RIG_SONG=<song folder> RIG_OUT=<folder> RIG_AT=<block name>.
    #[test]
    #[ignore]
    fn render_modulation_demo() {
        let folder = std::path::PathBuf::from(std::env::var("RIG_SONG").unwrap());
        let out = std::env::var("RIG_OUT").unwrap();
        let at = std::env::var("RIG_AT").unwrap();
        let sr = 48_000;
        let base = load(&folder, sr, 2).unwrap();
        let only = std::env::var("RIG_ONLY").ok();
        for (name, semis, lift) in [("up a half step, lift 2 beats", 1, 2.0), ("up a half step, no lift", 1, 0.0), ("up a whole step, lift 2 beats", 2, 2.0), ("no change", 0, 0.0)] {
            if only.as_deref().is_some_and(|o| !name.contains(o)) {
                continue;
            }
            let mut file = base.file.clone();
            let k = file.arrangement.iter().position(|b| b.section == at).expect("block");
            for b in file.arrangement[k..].iter_mut() {
                b.semis = semis;
            }
            file.arrangement[k].lift = lift;
            let (song, arr) = file.build(sr, base.length).unwrap();
            let t = std::time::Instant::now();
            let layers = render_layers(&file, &folder, &base.stems, &song, &arr, sr, &[]);
            eprintln!("{name}: rendered the new key in {:?}", t.elapsed());
            let l = Loaded { folder: folder.clone(), file: file.clone(), song: song.clone(), arr: arr.clone(), stems: base.stems.clone(), sample_rate: sr, length: base.length, peaks: vec![], layers };
            let mut e = make_engine(&Settings::default(), &l, 2).unwrap();
            for (i, st) in file.stems.iter().enumerate() {
                if songfile::is_click(&st.name) || songfile::is_guide(&st.name) {
                    e.handle(Command::SetStemMute(i, true));
                }
            }
            e.handle(Command::SetClick(false));
            e.handle(Command::SetCountIn(false));
            // From two blocks before the change to 8 bars after it.
            e.handle(Command::Locate(k.saturating_sub(2)));
            e.handle(Command::Play);
            let bar = song.frames_per_bar() as usize;
            let before: usize = (k.saturating_sub(2)..k).map(|i| song.sections[arr.items[i].section].len() as usize).sum();
            let total = before + 8 * bar;
            let mut buf = vec![0f32; total * 2];
            for c in buf.chunks_mut(512 * 2) {
                e.process(c);
            }
            let peak = buf.iter().fold(0f32, |m, x| m.max(x.abs()));
            let g = 0.89 / peak.max(1e-6);
            let spec = hound::WavSpec { channels: 2, sample_rate: sr, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
            let mut w = hound::WavWriter::create(format!("{out}/{name}.wav"), spec).unwrap();
            for x in buf {
                w.write_sample((x * g * 32767.0) as i16).unwrap();
            }
            w.finalize().unwrap();
            eprintln!("{name}: change at {:.1} s", before as f64 / sr as f64);
        }
    }

    /// Sets up a real song and prints its sections against its Ableton set: RIG_SONG=<folder>.
    #[test]
    fn a_five_beat_bar_moves_every_later_bar_line_onto_the_sections() {
        use rig_engine::Section;
        // O Come All Ye Faithful: Chorus 1 ends with a bar of 5 (a 6/8 and a 9/8 in the
        // Ableton set), so the Turnaround and everything after start a beat past the
        // regular grid. The bar lines must follow, not stay on the regular grid.
        let mut song = Song { name: "T".into(), sample_rate: 1000, bpm: 60.0, beats_per_bar: 4, offset: 0, length: 20000, sections: vec![], stems: vec![], guide_stem: None, calls: vec![], beat_frames: vec![], bar_shifts: vec![] };
        song.sections.push(Section { name: "Chorus".into(), start: 0, end: 9000 });
        song.sections.push(Section { name: "Turnaround".into(), start: 9000, end: 20000 });
        song.bar_shifts = vec![0.0, 1.0];
        assert_eq!(song_downbeats(&song, song.length, 1000.0), vec![0.0, 4.0, 9.0, 13.0, 17.0], "a bar of 5, then bars from the Turnaround");
        // A song with one meter and tempo leaves the bar lines to the screen.
        song.bar_shifts = vec![0.0, 0.0];
        assert!(song_downbeats(&song, song.length, 1000.0).is_empty());
    }

    #[test]
    #[ignore]
    fn print_song_setup() {
        let folder = std::path::PathBuf::from(std::env::var("RIG_SONG").unwrap());
        let sr = 48_000;
        let l = load(&folder, sr, 2).unwrap();
        let info = als::find(&folder).and_then(|p| als::read(&p).ok());
        eprintln!("meter {}/{} bpm {} (felt {}), grid beats {}, from {:?}", l.file.beats_per_bar, l.file.meter_den, l.file.bpm, l.file.bpm / l.file.felt_per_beat(), l.file.beat_times.len(), l.file.markers_from);
        if let Some(c) = l.file.stems.iter().find(|s| songfile::is_click(&s.name)) {
            let x = guide::to_mono(&decode::decode(&folder.join(&c.file), sr).unwrap());
            eprintln!("click vs grid after load (app's decoder): {:?} ms", guide::click_drift(&x, sr, &guide::Grid::of(&l.file)).map(|d| (d * 10000.0).round() / 10.0));
        }
        let locs: Vec<(String, f64)> = info.map(|i| i.locators.iter().map(|(b, n)| (n.clone(), i.audio_sec(*b))).collect()).unwrap_or_default();
        for (k, sec) in l.song.sections.iter().enumerate() {
            let t = sec.start as f64 / sr as f64;
            let near = locs.iter().min_by(|a, b| (a.1 - t).abs().partial_cmp(&(b.1 - t).abs()).unwrap());
            eprintln!("{:>2} {:<14} {:>8.3}s shift {:>4}  ableton {:?}", k, sec.name, t, l.song.bar_shift(k), near.map(|(n, s)| (n.clone(), (s * 1000.0).round() / 1000.0)));
            if let Some(Some((cs, ce))) = l.song.calls.get(k) {
                eprintln!("      guide call {:.2}s..{:.2}s", *cs as f64 / l.sample_rate as f64, *ce as f64 / l.sample_rate as f64);
            }
            let db = song_downbeats(&l.song, l.length, l.sample_rate as f64);
            if !db.is_empty() {
                let on = db.iter().any(|d| (d - t).abs() < 0.002);
                eprintln!("      bar line at the section start: {on}");
            }
        }
    }

    #[test]
    fn a_crash_mid_song_comes_back_but_a_normal_quit_does_not() {
        let mid = Session { song: Some("/set/Worthy".into()), item: 4, playing: true, clean: false };
        assert_eq!(mid.recovered(), Some(("/set/Worthy".into(), 4)));
        assert_eq!(Session { clean: true, ..mid.clone() }.recovered(), None, "quit normally");
        assert_eq!(Session { playing: false, ..mid.clone() }.recovered(), None, "was stopped: the song comes back on its own");
        assert_eq!(Session::default().recovered(), None);
    }

    #[test]
    fn a_modulation_renders_only_the_part_it_needs() {
        use rig_engine::{ArrItem, Section};
        let mut song = Song { name: "T".into(), sample_rate: 1000, bpm: 60.0, beats_per_bar: 4, offset: 0, length: 40000, sections: vec![], stems: vec![], guide_stem: None, calls: vec![], beat_frames: vec![], bar_shifts: vec![] };
        for (i, n) in ["Verse", "Bridge", "Chorus", "Tag"].iter().enumerate() {
            song.sections.push(Section { name: n.to_string(), start: i as u64 * 10000, end: (i as u64 + 1) * 10000 });
        }
        let mut arr = Arrangement { items: (0..4).map(ArrItem::new).collect() };
        assert!(layer_spec(&song, &arr).is_empty(), "no modulation, nothing to render");
        arr.items[2].semis = 1;
        arr.items[2].lift = 2000;
        arr.items[3].semis = 1;
        // Chorus and Tag up a half step, plus the bridge's last 2000 frames for the lift.
        assert_eq!(layer_spec(&song, &arr), vec![(1, 18000, 40000)]);
        let layer = |start, len| rig_engine::KeyLayer { semis: 1, start, stems: vec![Some(StemAudio::mono(vec![0.0; len])), None] };
        assert!(layers_cover(&[layer(18000, 22000)], &layer_spec(&song, &arr)));
        assert!(!layers_cover(&[layer(20000, 20000)], &layer_spec(&song, &arr)), "the lift isn't there");
        arr.items[3].semis = 3; // a second modulation later
        assert_eq!(layer_spec(&song, &arr), vec![(1, 18000, 30000), (3, 30000, 40000)]);
    }

    #[test]
    fn the_midimix_is_recognised_by_its_port_name() {
        assert!(is_midimix("MIDI Mix"));
        assert!(is_midimix("Akai MIDImix"));
        assert!(!is_midimix("APC mini"));
    }

    fn state() -> AppState {
        let dir = std::env::temp_dir().join(format!("rig-state-{}", std::process::id()));
        AppState {
            core: Arc::new(Core {
                output: Mutex::new(None),
                status: Arc::new(Mutex::new(None)),
                segues: Arc::new(AtomicU64::new(0)),
                metro_on: Arc::new(AtomicBool::new(false)),
                audio_failed: Arc::new(AtomicBool::new(false)),
                levels: Arc::new(Mutex::new([0.0; 64])),
                master: Arc::new(std::sync::atomic::AtomicU32::new(1f32.to_bits())),
                audio_lost: AtomicBool::new(false),
                midi_lost: AtomicBool::new(false),
                map: Mutex::new(MidiMap::default()),
                pickup: Default::default(),
                drum: Default::default(),
                midi_last: Mutex::new(None),
                config_dir: dir.clone(),
                data_dir: dir,
                start: Instant::now(),
            }),
            song: Mutex::new(None),
            settings: Mutex::new(Settings::default()),
            midi: Mutex::new(None),
            pad_on: Mutex::new(false),
            pad_key: Mutex::new(None),
            next: Mutex::new(NextSong::default()),
            seen_segues: AtomicU64::new(0),
            pad_auto: AtomicBool::new(false),
            pad_hold: AtomicBool::new(false),
            jump_to: Mutex::new(None),
            after_done: AtomicBool::new(true),
            pad_start: std::sync::atomic::AtomicU8::new(0),
            master_seen: std::sync::atomic::AtomicU32::new(0),
            pad_choice: Mutex::new(None),
            resume: Mutex::new(None),
            session: Mutex::new(Session::default()),
            recovered: Mutex::new(None),
            resumed: Mutex::new(None),
            lights: Mutex::new(None),
            drum_kit: Mutex::new(None),
            drum_loading: AtomicBool::new(false),
            drum_taps: Mutex::new(vec![]),
            mod_semis: std::sync::atomic::AtomicI32::new(0),
            save_song_due: AtomicBool::new(false),
            save_settings_due: AtomicBool::new(false),
        }
    }

    /// Runs `f` on another thread and fails if it doesn't finish (a deadlock).
    fn finishes<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(10)).expect("timed out: deadlock")
    }

    fn write_wav(path: &Path, x: &[f32], sr: u32) {
        let spec = hound::WavSpec { channels: 1, sample_rate: sr, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for v in x {
            w.write_sample((v.clamp(-1.0, 1.0) * 32767.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }

    /// A MultiTracks-style download: stems in MultiTracks/, an Ableton set running at
    /// double time (155 for a 77.5 song) with a "Build" cue locator, an eighth-note
    /// click that starts on the very first sample (bar 1), folder name with key and tempo.
    fn multitracks_folder(root: &Path) -> PathBuf {
        let sr = 44_100u32;
        let folder = root.join("See a Victory-At Midnight-A-77.50bpm");
        let mt = folder.join("MultiTracks");
        std::fs::create_dir_all(&mt).unwrap();
        let eighth = 60.0 / 155.0;
        let len = (sr as f64 * 60.0) as usize;
        let mut click = vec![0f32; len];
        let mut k = 0;
        loop {
            let t = k as f64 * eighth;
            let s0 = (t * sr as f64) as usize;
            if s0 + 2000 >= len { break; }
            let (f, a) = if k % 4 == 0 { (1760.0, 0.9) } else { (1175.0, 0.55) };
            for i in 0..1500 {
                let tt = i as f32 / sr as f32;
                click[s0 + i] += (std::f32::consts::TAU * f * tt).sin() * a * (-tt * 80.0).exp();
            }
            k += 1;
        }
        write_wav(&mt.join("Click Track.wav"), &click, sr);
        let tone = |hz: f32, amp: f32| -> Vec<f32> { (0..len).map(|i| (i as f32 / sr as f32 * hz * std::f32::consts::TAU).sin() * amp).collect() };
        // Guide: "1 . 2 . | 1 2 3 4" count-in over bars 1-2, then a call in the bar
        // before each section (Verse in bar 6, Chorus in bars 10 and 14).
        let beat = 60.0 / 77.5;
        let at = |b: u32, bt: f64| ((b - 1) as f64 * 4.0 + bt) * beat;
        let mut guide = vec![0f32; len];
        let mut say = |t: f64, l: f64| {
            for i in (t * sr as f64) as usize..((t + l) * sr as f64) as usize {
                guide[i] = (i as f32 * 0.21).sin() * 0.4;
            }
        };
        for (b, bt) in [(1, 0.0), (1, 2.0), (2, 0.0), (2, 1.0), (2, 2.0), (2, 3.0)] {
            say(at(b, bt), 0.3);
        }
        for b in [6, 10, 14] {
            say(at(b, 0.0), 0.6);
            say(at(b, 2.0), 0.3);
            say(at(b, 3.0), 0.3);
        }
        write_wav(&mt.join("Guide.wav"), &guide, sr);
        write_wav(&mt.join("BGV.wav"), &tone(330.0, 0.2), sr);
        write_wav(&mt.join("Bass.wav"), &tone(55.0, 0.3), sr);
        write_wav(&mt.join("Drums (Live).wav"), &tone(80.0, 0.3), sr);
        write_wav(&mt.join("EG 2.wav"), &tone(220.0, 0.2), sr);
        write_wav(&mt.join("EG 1.wav"), &tone(220.0, 0.2), sr);
        // Live beats at 155: the set says beat 0 is 0.28 s into the audio (a reading
        // that left the grid late, as the user saw), 155 beats per 60 s.
        let als = format!(r#"<Ableton><LiveSet><Tracks><AudioTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="120" /></Tempo></Mixer>
            <AudioClip Id="1" Time="0"><LoopStart Value="0" /><StartRelative Value="0" /><IsWarped Value="true" />
            <WarpMarkers><WarpMarker Id="0" SecTime="{s0}" BeatTime="0" /><WarpMarker Id="1" SecTime="{s1}" BeatTime="155" /></WarpMarkers></AudioClip>
            </DeviceChain></AudioTrack></Tracks>
            <Locators><Locators>
              <Locator Id="0"><Time Value="16" /><Name Value="Intro" /></Locator>
              <Locator Id="1"><Time Value="48" /><Name Value="Verse 1" /></Locator>
              <Locator Id="2"><Time Value="64" /><Name Value="Build" /></Locator>
              <Locator Id="3"><Time Value="80" /><Name Value="Chorus" /></Locator>
              <Locator Id="4"><Time Value="104" /><Name Value="Chorus" /></Locator>
            </Locators></Locators>
            <MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="155" /></Tempo>
            <TimeSignature><LomId Value="0" /><Manual Value="201" /></TimeSignature></Mixer></DeviceChain></MasterTrack></LiveSet></Ableton>"#,
            s0 = 0.28, s1 = 0.28 + 60.0);
        std::fs::write(folder.join("MultiTrack.als"), als).unwrap();
        folder
    }

    #[test]
    fn a_multitracks_song_loads_onto_the_click_grid_with_buses_and_key_change() {
        let root = std::env::temp_dir().join(format!("rig-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = multitracks_folder(&root);
        let sr = 48_000;
        let l = load(&folder, sr, 10).unwrap();
        let f = &l.file;
        // folder name and Ableton set
        assert_eq!((f.name.as_str(), f.key.as_str(), f.bpm, f.beats_per_bar), ("See a Victory", "A", 77.5, 4));
        assert_eq!(f.markers_from.as_deref(), Some("ableton"));
        // band cue dropped, repeated name numbered, sections on real bars; the second
        // Chorus sat on its cue (bar 14) in the Ableton set and moves a bar later
        let m: Vec<(&str, u32)> = f.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
        assert_eq!(m, [("Intro", 3), ("Verse 1", 7), ("Chorus 1", 11), ("Chorus 2", 15)]);
        assert_eq!(l.song.sections[0].name, "Count-in", "the two bars before Intro");
        // The guide is cut by section: each called section knows its call, which ends
        // where it starts and sits within the bar or two before it.
        assert_eq!(l.song.guide_stem, Some(1));
        assert_eq!(l.song.calls.len(), l.song.sections.len());
        let bar = l.song.frames_per_bar();
        for (i, name) in [(2, "Verse 1"), (3, "Chorus 1"), (4, "Chorus 2")] {
            assert_eq!(l.song.sections[i].name, name);
            let (cs, ce) = l.song.calls[i].unwrap_or_else(|| panic!("{name} has no call"));
            assert_eq!(ce, l.song.sections[i].start);
            assert!(ce - cs > (bar * 0.5) as u64 && ce - cs <= (bar * 2.1) as u64, "{name}: {cs}..{ce}");
        }
        assert_eq!(l.song.calls[0], None, "nothing calls the count-in");
        // bar 1 is the first click, at the very start of the file
        assert_eq!(f.grid_version, songfile::GRID_VERSION);
        assert_eq!(f.offset_ms, 0.0, "bar 1 is the first click");
        assert!(f.beat_times.is_empty(), "a steady song keeps its simple grid");
        // every section between the first and last is whole bars
        let bar = l.song.frames_per_bar();
        for s in &l.song.sections[1..l.song.sections.len() - 1] {
            let b = s.len() as f64 / bar;
            assert!((b - b.round()).abs() * bar < 2.0, "{} = {b} bars", s.name);
        }
        // band order: click & guide, drums, bass, guitars (EG 1 before EG 2), vocals
        let names: Vec<&str> = f.stems.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Click Track", "Guide", "Drums (Live)", "Bass", "EG 1", "EG 2", "BGV"]);
        // the setup was saved, and loading again doesn't redo or move it
        let again = load(&folder, sr, 10).unwrap();
        assert_eq!(again.file.offset_ms, f.offset_ms);
        assert_eq!(again.file.markers, f.markers);

        // buses: the Guitars bus to Out 5-6 at half level, muted
        let mut st = Settings::default();
        {
            let g = st.bus_mut("guitars").unwrap();
            g.route = Some(Route::Pair(4));
            g.gain = 0.5;
            g.muted = true;
        }
        let eg = &f.stems[4];
        assert_eq!(effective(&st, f, eg), (0.5, true, Route::Pair(4)));
        assert_eq!(effective(&st, f, &f.stems[3]), (1.0, false, f.stems[3].route), "bass bus untouched");
        // this song's own mix: guitars back up and unmuted for this song only
        let mut own = f.clone();
        own.bus_mix.insert("guitars".into(), songfile::BusLevel { gain: 0.8, muted: false });
        assert_eq!(effective(&st, &own, eg), (0.8, false, Route::Pair(4)), "the song's mix wins, the output stays the bus's");
        assert_eq!(effective(&st, f, eg).0, 0.5, "other songs keep the default mix");
        // 0.21.7: a bus never goes above 0 dB, so an older mix saved boosted plays at 0 dB
        own.bus_mix.insert("guitars".into(), songfile::BusLevel { gain: 1.8, muted: false });
        assert_eq!(effective(&st, &own, eg).0, 1.0, "a boosted bus plays at 0 dB");
        own.bus_mix.insert("guitars".into(), songfile::BusLevel { gain: 0.8, muted: false });
        // Band tonight: drums and bass played live go quiet in every song, own mix or not
        st.band = vec!["drums".into(), "bass".into()];
        assert!(effective(&st, f, &f.stems[2]).1, "drums quiet");
        assert!(effective(&st, &own, &f.stems[3]).1, "bass quiet");
        assert!(!effective(&st, f, &f.stems[0]).1, "click untouched");
        assert_eq!(effective(&st, f, &f.stems[3]).0, 1.0, "the level is kept for when the part comes back");
        st.band.clear();
        assert!(!effective(&st, f, &f.stems[2]).1);

        // Routing is by bus only, one master setting for every song, remembered per interface.
        let mut st = Settings::default();
        st.out_channels = 10;
        let click = f.stems.iter().find(|s| s.name == "Click Track").unwrap().clone();
        let bgv = f.stems.iter().find(|s| s.name == "BGV").unwrap().clone();
        assert_eq!(effective(&st, f, &click).2, Route::Pair(2), "Click & guide bus: in-ears on 3-4 by default");
        assert_eq!(effective(&st, f, &bgv).2, Route::Pair(0), "every other bus: 1-2 by default");
        assert!(!st.switch_device("UMC1820"), "the first interface keeps the routing set up so far");
        st.click_route = Some(Route::Pair(2));
        st.bus_mut("vocals").unwrap().route = Some(Route::Pair(8));
        assert_eq!(effective(&st, f, &bgv).2, Route::Pair(8), "BGV goes where the Vocals bus goes");
        let mut other = f.clone();
        other.stems.iter_mut().for_each(|s| s.route = Route::Pair(4)); // a track's own output doesn't matter
        assert_eq!(effective(&st, &other, &bgv).2, Route::Pair(8), "same in every song");
        assert!(st.switch_device("MacBook Air Speakers"));
        st.out_channels = 2;
        assert_eq!((st.click_route, st.bus_for("BGV").route), (None, None), "a new interface starts from its defaults");
        assert_eq!(effective(&st, f, &click).2, Route::Pair(0), "2 outputs: everything on 1-2");
        st.click_route = Some(Route::Pair(0));
        assert!(st.switch_device("UMC1820"));
        st.out_channels = 10;
        assert_eq!((st.click_route, st.bus_for("BGV").route), (Some(Route::Pair(2)), Some(Route::Pair(8))), "the Behringer's routing comes back");
        assert!(st.switch_device("MacBook Air Speakers"));
        assert_eq!(st.click_route, Some(Route::Pair(0)), "and the laptop's");

        // key change: up a tone, click and guide unchanged, same length, grid unchanged
        let mut f2 = f.clone();
        f2.transpose = 2;
        f2.save(&folder).unwrap();
        let k = load(&folder, sr, 10).unwrap();
        assert_eq!(k.file.transpose, 2);
        assert_eq!(k.length, l.length);
        assert_eq!(k.song.sections[1].start, l.song.sections[1].start);
        assert_eq!(song_key_pc(&k.file), Some(11), "A + 2 = B");
        // tempo change: 10% faster, sections move earlier in proportion
        let mut f3 = k.file.clone();
        f3.target_bpm = Some(85.25);
        f3.save(&folder).unwrap();
        let t = load(&folder, sr, 10).unwrap();
        let ratio = t.song.sections[2].start as f64 / l.song.sections[2].start as f64;
        assert!((ratio - 77.5 / 85.25).abs() < 0.002, "ratio {ratio}");
        assert_eq!(t.file.grid_version, songfile::GRID_VERSION, "a tempo change doesn't redo the grid");

        // the app state works with this song loaded (no deadlock, pads report the key)
        let state = Arc::new(state());
        *state.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
        let s2 = state.clone();
        let v = finishes(move || view(&s2));
        assert_eq!(v.pads.song_key.as_deref(), Some("B"));
        let cats: Vec<&str> = v.buses.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(cats, ["Click", "Guide", "Drums & percussion", "Bass", "Guitars", "Vocals"], "the click track has its own fader");
        assert_eq!(v.buses[4].stems, vec![4, 5]);
        // The click and guide tracks come out at the same peak, whatever the files were.

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn settings_from_0_5_0_keep_the_set_and_carry_bus_settings_over() {
        let old = r#"{"output":"UMC1820","setlist":["/songs/See a Victory"],"current":0,"quantize":"Bar","count_in":false,
            "click_gain":0.8,"version":1,"pad_level":0.6,
            "buses":[{"gain":1.0,"muted":false,"route":{"Pair":2}},{"gain":0.7,"muted":false,"route":{"Pair":4}}]}"#;
        let mut s: Settings = serde_json::from_str(old).expect("0.5.0 settings must still load");
        s.ensure_buses();
        assert_eq!(s.setlist, vec![PathBuf::from("/songs/See a Victory")]);
        assert_eq!(s.output.as_deref(), Some("UMC1820"));
        let d = s.bus_list.iter().find(|b| b.id == "drums").unwrap();
        assert_eq!((d.gain, d.route), (0.7, Some(Route::Pair(4))), "old Drums bus settings carried over");
        assert_eq!(s.bus_list.len(), DEFAULT_BUSES.len());
        // the old field is never written back
        assert!(!serde_json::to_string(&s).unwrap().contains("\"buses\""));
    }

    #[test]
    fn tracks_go_to_their_group_bus_unless_moved_and_come_back_when_a_bus_is_deleted() {
        let mut s = Settings::default();
        assert_eq!(s.bus_id_for("Perc Loop"), "drums", "percussion shares the drums bus");
        assert_eq!(s.bus_id_for("Tambourine"), "drums");
        assert_eq!(s.bus_id_for("Synth Bass"), "bass");
        s.bus_list.push(Bus { id: "bus-1".into(), name: "Pads".into(), custom: true, ..Default::default() });
        s.bus_of_track.insert("pad".into(), "bus-1".into());
        assert_eq!(s.bus_id_for("Pad"), "bus-1", "moved by name, any song");
        assert_eq!(s.bus_id_for("Keys 1"), "keys");
        s.bus_list.retain(|b| b.id != "bus-1");
        assert_eq!(s.bus_id_for("Pad"), "keys", "deleted bus: back to its default");
    }

    #[test]
    fn dropped_tracks_join_the_song_without_overwriting() {
        let root = std::env::temp_dir().join(format!("rig-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = multitracks_folder(&root);
        let ext = root.join("exports");
        std::fs::create_dir_all(&ext).unwrap();
        write_wav(&ext.join("New Synth.wav"), &vec![0.1; 44_100], 44_100);
        write_wav(&ext.join("Bass.wav"), &vec![0.1; 44_100], 44_100); // same name as an existing stem
        let names = copy_tracks(&folder, Some("MultiTracks/Click Track.wav"), &[ext.join("New Synth.wav"), ext.join("Bass.wav")]).unwrap();
        assert_eq!(names, ["New Synth", "Bass 2"]);
        let l = load(&folder, 48_000, 10).unwrap();
        let tracks: Vec<&str> = l.file.stems.iter().map(|s| s.name.as_str()).collect();
        assert!(tracks.contains(&"New Synth") && tracks.contains(&"Bass 2") && tracks.contains(&"Bass"), "{tracks:?}");
        assert_eq!(l.file.stems.iter().find(|s| s.name == "Bass 2").unwrap().file, "MultiTracks/Bass 2.wav");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_click_song_loads_like_any_other_song() {
        let root = std::env::temp_dir().join(format!("rig-click-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let spec = clicksong::Spec { name: "Goodness".into(), bpm: 63.0, beats_per_bar: 4, key: "Ab".into(), sections: vec![("Verse".into(), 8), ("Chorus".into(), 8)], guide: true };
        let voice = |_: &str| Some(vec![0.2f32; 4000]);
        let (folder, _) = clicksong::create(&root, &spec, &voice).unwrap();
        let l = load(&folder, 48_000, 2).unwrap();
        assert_eq!(l.file.markers_from.as_deref(), Some("manual"));
        assert_eq!(l.file.grid_version, 0, "hand-made grids are never moved");
        assert_eq!(l.song.sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Count", "Verse", "Chorus"]);
        assert_eq!(song_key_pc(&l.file), Some(8));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_song_with_a_tempo_change_gets_a_grid_that_follows_it() {
        let root = std::env::temp_dir().join(format!("rig-tempo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sr = 44_100u32;
        let folder = root.join("Tempo Song-A-70bpm");
        std::fs::create_dir_all(&folder).unwrap();
        // 8 bars at 70, then 12 bars at 84.
        let bt: Vec<f64> = (0..=80).scan(0.0, |t, k| { let v = *t; *t += 60.0 / if k < 32 { 70.0 } else { 84.0 }; Some(v) }).collect();
        let len = ((bt[80] + 2.0) * sr as f64) as usize;
        let mut click = vec![0f32; len];
        for (k, &t0) in bt.iter().enumerate() {
            let s0 = (t0 * sr as f64) as usize;
            let (f, a) = if k % 4 == 0 { (1760.0, 0.9) } else { (1175.0, 0.55) };
            for i in 0..1500 {
                let tt = i as f32 / sr as f32;
                click[s0 + i] += (std::f32::consts::TAU * f * tt).sin() * a * (-tt * 80.0).exp();
            }
        }
        write_wav(&folder.join("Click Track.wav"), &click, sr);
        let mut guide = vec![0f32; len];
        let bar = |b: usize| bt[(b - 1) * 4];
        let beat_t = |b: usize, k: usize| bt[(b - 1) * 4 + k];
        let mut say = |t: f64, l: f64| for i in (t * sr as f64) as usize..((t + l) * sr as f64) as usize { guide[i] = (i as f32 * 0.21).sin() * 0.4; };
        for b in [4, 8, 12] {
            say(bar(b), 0.5);
            say(beat_t(b, 2), 0.25);
            say(beat_t(b, 3), 0.25);
        }
        write_wav(&folder.join("Guide.wav"), &guide, sr);
        write_wav(&folder.join("Keys.wav"), &(0..len).map(|i| (i as f32 * 0.03).sin() * 0.2).collect::<Vec<_>>(), sr);
        let als = format!(r#"<Ableton><LiveSet><Tracks><AudioTrack><DeviceChain>
            <AudioClip Id="1" Time="0"><LoopStart Value="0" /><StartRelative Value="0" /><IsWarped Value="true" />
            <WarpMarkers><WarpMarker Id="0" SecTime="0" BeatTime="0" /><WarpMarker Id="1" SecTime="{a}" BeatTime="32" /><WarpMarker Id="2" SecTime="{b}" BeatTime="80" /></WarpMarkers></AudioClip>
            </DeviceChain></AudioTrack></Tracks>
            <Locators><Locators>
              <Locator Id="0"><Time Value="16" /><Name Value="Verse" /></Locator>
              <Locator Id="1"><Time Value="32" /><Name Value="Chorus" /></Locator>
              <Locator Id="2"><Time Value="48" /><Name Value="Bridge" /></Locator>
            </Locators></Locators>
            <MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="70" /><AutomationTarget Id="8"><LockEnvelope Value="0" /></AutomationTarget></Tempo>
            <TimeSignature><LomId Value="0" /><Manual Value="201" /></TimeSignature></Mixer></DeviceChain>
            <AutomationEnvelopes><Envelopes><AutomationEnvelope Id="0"><EnvelopeTarget><PointeeId Value="8" /></EnvelopeTarget><Automation><Events>
              <FloatEvent Id="1" Time="-63072000" Value="70" /><FloatEvent Id="2" Time="32" Value="70" /><FloatEvent Id="3" Time="32" Value="84" />
            </Events></Automation></AutomationEnvelope></Envelopes></AutomationEnvelopes></MasterTrack></LiveSet></Ableton>"#, a = bt[32], b = bt[80]);
        std::fs::write(folder.join("MultiTrack.als"), als).unwrap();

        let l = load(&folder, 48_000, 2).unwrap();
        let f = &l.file;
        assert!(!f.beat_times.is_empty(), "the tempo change was found");
        let m: Vec<(&str, u32)> = f.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
        assert_eq!(m, [("Verse", 5), ("Chorus", 9), ("Bridge", 13)]);
        assert_eq!(f.tempo_changes(), vec![(1, 70.0), (9, 84.0)]);
        // Sections start on the real downbeats, in the second tempo too.
        for (i, b) in [(1, 5), (2, 9), (3, 13)] {
            let want = bar(b) * 48_000.0;
            let got = l.song.sections[i].start as f64;
            assert!((got - want).abs() < 48.0 * 3.0, "{} at {got}, want {want}", l.song.sections[i].name);
        }
        assert_eq!(l.song.sections[0].name, "Count-in");
        // The view shows the bar lines where they are, and the tempo changes.
        let v = SongView::from(&l);
        assert!((v.downbeats[12] - bar(13)).abs() < 0.003, "bar 13 line at {}", v.downbeats[12]);
        assert_eq!(v.tempo_changes, vec![(1, 70.0), (9, 84.0)]);
        // The engine's click and bar numbers follow it: bar 13 at its real start.
        let s = &l.song;
        let pos = s.beat_pos(bar(13) * 48_000.0 + 10.0);
        assert_eq!((pos / 4.0).floor() as i64 + 1, 13);
        assert!((s.bpm_at(bar(13) * 48_000.0) - 84.0).abs() < 0.5);
        // The guide calls are found on the new grid: every section has its call.
        assert!(l.song.calls[1..].iter().all(|c| c.is_some()), "{:?}", l.song.calls);
        // Saved and loaded again: same grid, nothing moves.
        let again = load(&folder, 48_000, 2).unwrap();
        assert_eq!(again.file.markers, f.markers);
        assert_eq!(again.file.beat_times.len(), f.beat_times.len());
        assert!(again.file.beat_times.iter().zip(&f.beat_times).all(|(a, b)| (a - b).abs() < 1e-9), "saved and read back (to the last decimal)");
        // A song set up before the app could read this set's tempo changes: one steady
        // tempo, grid already "done". The next load reads the tempo changes from the set.
        let mut old = again.file.clone();
        old.tempo_from_set = false;
        old.beat_times.clear();
        old.grid_version = songfile::GRID_VERSION;
        old.save(&folder).unwrap();
        let fixed = load(&folder, 48_000, 2).unwrap();
        assert_eq!(fixed.file.tempo_changes(), vec![(1, 70.0), (9, 84.0)], "old song picks up the tempo change");
        assert_eq!(fixed.file.markers, f.markers, "sections keep their bars");
        assert!(fixed.file.tempo_from_set);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_bar_lines_land_on_the_click_you_hear_even_when_the_set_says_otherwise() {
        // Mary Did You Know: a Live 8 set, clips not warped, 90 then slowing at the end;
        // the click as the app hears it starts 60 ms after the set's time 0 (an .m4a's lead-in).
        let root = std::env::temp_dir().join(format!("rig-drift-{}", std::process::id()));
        let folder = root.join("Mary-Em-90.00bpm");
        std::fs::create_dir_all(&folder).unwrap();
        let sr = 48_000u32;
        let tempo = |b: usize| if b < 48 { 90.0 } else { 90.0 - (b - 48) as f64 * 5.0 };
        let bt: Vec<f64> = (0..=60).scan(0.0, |t, k| { let v = *t; *t += 60.0 / tempo(k); Some(v) }).collect();
        let lead = 0.06;
        let len = ((bt[60] + 2.0) * sr as f64) as usize;
        let mut click = vec![0f32; len];
        for (k, &t0) in bt.iter().enumerate().take(60) {
            let s0 = ((t0 + lead) * sr as f64) as usize;
            let a = if k % 4 == 0 { 0.9 } else { 0.55 };
            for i in 0..1500 { let tt = i as f32 / sr as f32; click[s0 + i] += (std::f32::consts::TAU * 1500.0 * tt).sin() * a * (-tt * 80.0).exp(); }
        }
        write_wav(&folder.join("Click Track.wav"), &click, sr);
        write_wav(&folder.join("Keys.wav"), &(0..len).map(|i| (i as f32 * 0.03).sin() * 0.2).collect::<Vec<_>>(), sr);
        let mut ev = String::from(r#"<FloatEvent Time="-63072000" Value="90" />"#);
        for b in 48..60 { ev += &format!(r#"<FloatEvent Time="{b}" Value="{}" /><FloatEvent Time="{b}" Value="{}" />"#, tempo(b - 1), tempo(b)); }
        let als = format!(r#"<Ableton><LiveSet><Tracks><AudioTrack><DeviceChain>
            <AudioClip Time="0"><LoopStart Value="0" /><StartRelative Value="0" /><IsWarped Value="false" />
            <WarpMarkers><WarpMarker SecTime="0" BeatTime="0" /><WarpMarker SecTime="0.02976190476190476" BeatTime="0.03125" /></WarpMarkers></AudioClip>
            </DeviceChain></AudioTrack></Tracks>
            <Locators><Locators><Locator><Time Value="0" /><Name Value="Intro" /></Locator><Locator><Time Value="16" /><Name Value="Verse" /></Locator><Locator><Time Value="48" /><Name Value="Ending" /></Locator></Locators></Locators>
            <MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><ArrangerAutomation><Events>{ev}</Events></ArrangerAutomation></Tempo>
            <TimeSignature><LomId Value="0" /><ArrangerAutomation><Events><EnumEvent Time="-63072000" Value="201" /></Events></ArrangerAutomation></TimeSignature></Mixer></DeviceChain></MasterTrack></LiveSet></Ableton>"#);
        std::fs::write(folder.join("MultiTrack.als"), als).unwrap();

        let l = load(&folder, sr, 2).unwrap();
        let f = &l.file;
        assert!(f.tempo_from_set && !f.beat_times.is_empty(), "the slowdown is read from the set");
        for k in 1..58 {
            let e = (f.beat_times[k] - (bt[k] + lead)).abs();
            assert!(e < 0.002, "beat {k} is {:.1} ms off the click", e * 1000.0);
        }
        let m: Vec<(&str, u32)> = f.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
        assert_eq!(m, [("Intro", 1), ("Verse", 5), ("Ending", 13)]);
        // Loaded again: already on the click, nothing moves.
        let again = load(&folder, sr, 2).unwrap();
        assert!((again.file.offset_ms - f.offset_ms).abs() < 0.01);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_six_eight_song_is_set_up_in_six_eight() {
        let root = std::env::temp_dir().join(format!("rig-68-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sr = 44_100u32;
        // 6/8 at a dotted quarter of 60 (the folder's number): eighths at 180, bars of 2 s.
        let folder = root.join("Six Song-A-60bpm");
        std::fs::create_dir_all(&folder).unwrap();
        let len = (sr as f64 * 26.0) as usize;
        let mut click = vec![0f32; len];
        for k in 0..72 {
            let s0 = (k as f64 / 3.0 * sr as f64) as usize;
            let (f, a) = match k % 6 { 0 => (1760.0, 0.9), 3 => (1400.0, 0.7), _ => (1175.0, 0.5) };
            for i in 0..1500 {
                let tt = i as f32 / sr as f32;
                click[s0 + i] += (std::f32::consts::TAU * f * tt).sin() * a * (-tt * 80.0).exp();
            }
        }
        write_wav(&folder.join("Click.wav"), &click, sr);
        // guide calls in bars 4 and 8 for sections in bars 5 and 9
        let mut guide = vec![0f32; len];
        for b in [4.0, 8.0] {
            let t0 = (b - 1.0) * 2.0;
            for i in (t0 * sr as f64) as usize..((t0 + 0.5) * sr as f64) as usize {
                guide[i] = (i as f32 * 0.21).sin() * 0.4;
            }
        }
        write_wav(&folder.join("Guide.wav"), &guide, sr);
        write_wav(&folder.join("Keys.wav"), &(0..len).map(|i| (i as f32 * 0.03).sin() * 0.2).collect::<Vec<_>>(), sr);
        // Live at 90 quarters; the song's 6/8 is a signature marker (master left at 4/4).
        // Bar n starts at quarter beat 3(n-1): Verse bar 5 = 12, Chorus bar 9 = 24.
        let als = r#"<Ableton><LiveSet><Tracks><AudioTrack><DeviceChain>
            <AudioClip Id="1" Time="0"><LoopStart Value="0" /><StartRelative Value="0" /><IsWarped Value="true" />
            <WarpMarkers><WarpMarker Id="0" SecTime="0" BeatTime="0" /><WarpMarker Id="1" SecTime="60" BeatTime="90" /></WarpMarkers></AudioClip>
            </DeviceChain></AudioTrack></Tracks>
            <Locators><Locators>
              <Locator Id="0"><Time Value="12" /><Name Value="Verse" /></Locator>
              <Locator Id="1"><Time Value="24" /><Name Value="Chorus" /></Locator>
            </Locators></Locators>
            <MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="90" /></Tempo>
            <TimeSignature><LomId Value="0" /><Manual Value="201" /><AutomationTarget Id="9"><LockEnvelope Value="0" /></AutomationTarget></TimeSignature></Mixer></DeviceChain>
            <AutomationEnvelopes><Envelopes><AutomationEnvelope Id="0"><EnvelopeTarget><PointeeId Value="9" /></EnvelopeTarget><Automation><Events>
              <EnumEvent Id="1" Time="-63072000" Value="302" />
            </Events></Automation></AutomationEnvelope></Envelopes></AutomationEnvelopes></MasterTrack></LiveSet></Ableton>"#;
        std::fs::write(folder.join("MultiTrack.als"), als).unwrap();

        let check = |l: &Loaded| {
            let f = &l.file;
            assert_eq!((f.beats_per_bar, f.meter_den), (6, 8));
            assert!((f.bpm - 180.0).abs() < 0.01, "grid tempo {}", f.bpm);
            let m: Vec<(&str, u32)> = f.markers.iter().map(|m| (m.name.as_str(), m.bar)).collect();
            assert_eq!(m, [("Verse", 5), ("Chorus", 9)]);
            for (i, t) in [(1, 8.0), (2, 16.0)] {
                let got = l.song.sections[i].start as f64 / 48_000.0;
                assert!((got - t).abs() < 0.01, "{} at {got} s, want {t}", l.song.sections[i].name);
            }
            let v = SongView::from(l);
            assert_eq!((v.beats_per_bar, v.meter_den, v.felt_per_beat), (6, 8, 3.0), "shows 6/8 at 60");
            assert!(f.beat_times.is_empty(), "a steady 6/8 song has no tempo map");
        };
        let l = load(&folder, 48_000, 2).unwrap();
        check(&l);

        // A song an older version set up as 4/4 is set up again in 6/8 when it loads.
        let mut old = l.file.clone();
        old.beats_per_bar = 4;
        old.meter_den = 4;
        old.bpm = 60.0;
        old.save(&folder).unwrap();
        let again = load(&folder, 48_000, 2).unwrap();
        check(&again);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A 6/8 click in a song whose Ableton set was left on 4/4: the click decides, and
    /// that holds on every later load (the set's 4/4 doesn't set it up again and wipe the
    /// arrangement each time).
    #[test]
    fn a_click_meter_over_a_four_four_set_holds_and_keeps_the_arrangement() {
        let root = std::env::temp_dir().join(format!("rig-68b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sr = 44_100u32;
        let folder = root.join("Six Song-A-60bpm");
        std::fs::create_dir_all(&folder).unwrap();
        let len = (sr as f64 * 26.0) as usize;
        let mut click = vec![0f32; len];
        for k in 0..72 {
            let s0 = (k as f64 / 3.0 * sr as f64) as usize;
            let (f, a) = match k % 6 { 0 => (1760.0, 0.9), 3 => (1400.0, 0.7), _ => (1175.0, 0.5) };
            for i in 0..1500 {
                let tt = i as f32 / sr as f32;
                click[s0 + i] += (std::f32::consts::TAU * f * tt).sin() * a * (-tt * 80.0).exp();
            }
        }
        write_wav(&folder.join("Click.wav"), &click, sr);
        write_wav(&folder.join("Keys.wav"), &(0..len).map(|i| (i as f32 * 0.03).sin() * 0.2).collect::<Vec<_>>(), sr);
        let als = r#"<Ableton><LiveSet><Locators><Locators>
              <Locator Id="0"><Time Value="12" /><Name Value="Verse" /></Locator>
              <Locator Id="1"><Time Value="24" /><Name Value="Chorus" /></Locator>
            </Locators></Locators>
            <MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="90" /></Tempo>
            <TimeSignature><LomId Value="0" /><Manual Value="201" /></TimeSignature></Mixer></DeviceChain></MasterTrack></LiveSet></Ableton>"#;
        std::fs::write(folder.join("MultiTrack.als"), als).unwrap();
        let l = load(&folder, 48_000, 2).unwrap();
        assert_eq!((l.file.beats_per_bar, l.file.meter_den), (6, 8), "the click's accents say 6/8");
        let mut f = l.file.clone();
        let b = |n: &str| songfile::Block { section: n.into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] };
        f.arrangement = vec![b("Chorus"), b("Verse"), b("Chorus")];
        f.save(&folder).unwrap();
        let again = load(&folder, 48_000, 2).unwrap();
        assert_eq!((again.file.beats_per_bar, again.file.meter_den), (6, 8));
        assert_eq!(again.file.arrangement, f.arrangement, "the arrangement survives the next load");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Read guide on a song that has an Ableton set: the guide's sections (and the
    /// arrangement built on them) stay on later loads. Songs set up from the guide before
    /// Live 8 sets could be read are still set up again from the set.
    #[test]
    fn sections_from_read_guide_are_kept_over_the_ableton_set() {
        let root = std::env::temp_dir().join(format!("rig-guideread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sr = 48_000u32;
        let folder = root.join("Song-A-60bpm");
        std::fs::create_dir_all(&folder).unwrap();
        write_wav(&folder.join("Keys.wav"), &(0..sr as usize * 40).map(|i| (i as f32 * 0.03).sin() * 0.2).collect::<Vec<_>>(), sr);
        std::fs::write(folder.join("MultiTrack.als"), r#"<Ableton><LiveSet><Locators><Locators>
            <Locator Id="0"><Time Value="0" /><Name Value="Intro" /></Locator>
            <Locator Id="1"><Time Value="16" /><Name Value="Verse" /></Locator>
            </Locators></Locators><MasterTrack><DeviceChain><Mixer><Tempo><LomId Value="0" /><Manual Value="60" /></Tempo></Mixer></DeviceChain></MasterTrack></LiveSet></Ableton>"#).unwrap();
        let l = load(&folder, sr, 2).unwrap();
        let mk = |n: &str, bar: u32| songfile::Marker { name: n.into(), bar, at: None };
        let b = |n: &str| songfile::Block { section: n.into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] };
        let mut f = l.file.clone();
        f.markers = vec![mk("Count", 1), mk("Verse", 2), mk("Chorus", 6)];
        f.markers_from = Some("guide".into());
        f.arrangement = vec![b("Verse"), b("Chorus"), b("Chorus")];
        f.guide_read = true; // as analyze_song sets it
        f.save(&folder).unwrap();
        let again = load(&folder, sr, 2).unwrap();
        assert_eq!(again.file.markers_from.as_deref(), Some("guide"));
        assert_eq!(again.file.markers, f.markers);
        assert_eq!(again.file.arrangement, f.arrangement, "the arrangement survives");
        // set up from the guide by an older version (no flag): set up from the set
        f.guide_read = false;
        f.save(&folder).unwrap();
        let old = load(&folder, sr, 2).unwrap();
        assert_eq!(old.file.markers_from.as_deref(), Some("ableton"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_segue_makes_the_next_song_current() {
        let root = std::env::temp_dir().join(format!("rig-segue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let spec = |n: &str| clicksong::Spec { name: n.into(), bpm: 70.0, beats_per_bar: 4, key: "G".into(), sections: vec![("Verse".into(), 4)], guide: false };
        let voice = |_: &str| Some(vec![0.2f32; 4000]);
        let (a, _) = clicksong::create(&root, &spec("First"), &voice).unwrap();
        let (b, _) = clicksong::create(&root, &spec("Second"), &voice).unwrap();
        let st = Arc::new(state());
        {
            let mut s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
            s.setlist = vec![a.clone(), b.clone()];
            s.current = Some(0);
        }
        *st.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(load(&a, 48_000, 2).unwrap());
        st.next.lock().unwrap_or_else(|e| e.into_inner()).loaded = Some(load(&b, 48_000, 2).unwrap());
        *st.jump_to.lock().unwrap_or_else(|e| e.into_inner()) = Some(1); // as if cut to mid-song
        assert!(!take_segue(&st), "nothing happened yet");
        st.core.segues.fetch_add(1, Ordering::Release); // the audio thread handed over
        let s2 = st.clone();
        assert!(finishes(move || take_segue(&s2)));
        assert_eq!(st.song.lock().unwrap_or_else(|e| e.into_inner()).as_ref().unwrap().folder, b);
        assert_eq!(st.settings.lock().unwrap_or_else(|e| e.into_inner()).current, Some(1));
        assert!(st.next.lock().unwrap_or_else(|e| e.into_inner()).loaded.is_none());
        assert!(st.jump_to.lock().unwrap_or_else(|e| e.into_inner()).is_none(), "the cut is done");
        assert!(!take_segue(&st), "applied once");
        let s3 = st.clone();
        let v = finishes(move || view(&s3));
        assert_eq!(v.song.unwrap().name, "Second");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn app_state_never_deadlocks() {
        let st = Arc::new(state());
        // with and without a song, pad on and off
        for on in [false, true] {
            *st.pad_on.lock().unwrap_or_else(|e| e.into_inner()) = on;
            let s2 = st.clone();
            let v = finishes(move || view(&s2));
            assert!(v.song.is_none());
            let s3 = st.clone();
            finishes(move || pad_update(&s3).ok());
        }
        // with a song loaded
        let folder = std::env::temp_dir().join(format!("rig-state-song-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut f = SongFile { name: "S".into(), bpm: 120.0, beats_per_bar: 4, key: "A".into(), markers: vec![songfile::Marker { name: "Top".into(), bar: 1, at: None }], ..Default::default() };
        f.stems = vec![];
        let (song, arr) = f.build(48_000, 48_000 * 10).unwrap();
        *st.song.lock().unwrap_or_else(|e| e.into_inner()) = Some(Loaded { folder, file: f, song, arr, stems: vec![], sample_rate: 48_000, length: 48_000 * 10, peaks: vec![], layers: vec![] });
        let s4 = st.clone();
        let v = finishes(move || view(&s4));
        assert_eq!(v.pads.song_key.as_deref(), Some("A"));
        assert!(v.song.is_some());
    }

    #[test]
    fn the_intro_is_the_opening_run_of_intro_blocks() {
        assert_eq!(intro_last(&["Count-in", "Intro", "Verse 1", "Chorus"]), 1);
        assert_eq!(intro_last(&["Top", "Intro", "Intro", "Verse 1"]), 2);
        assert_eq!(intro_last(&["Verse 1", "Chorus"]), 0, "no intro: the first block counts as one");
        assert_eq!(intro_last(&["Intro"]), 0);
        assert_eq!(intro_last(&[]), 0);
    }

    #[test]
    fn the_pad_start_follows_the_song() {
        // Through the intro: in when play starts, out when the verse starts, not back.
        let mut st = 0;
        assert_eq!(pad_start_step(PadStart::Intro, true, 0, 1, &mut st), Some(true));
        assert_eq!(pad_start_step(PadStart::Intro, true, 1, 1, &mut st), None);
        assert_eq!(pad_start_step(PadStart::Intro, true, 2, 1, &mut st), Some(false));
        assert_eq!(pad_start_step(PadStart::Intro, true, 3, 1, &mut st), None);
        assert_eq!(pad_start_step(PadStart::Intro, true, 0, 1, &mut st), None, "a jump back to the intro doesn't bring it back");
        // Stopping resets it for the next play.
        assert_eq!(pad_start_step(PadStart::Intro, false, 0, 1, &mut st), None);
        assert_eq!(st, 0);
        // Stopped during the intro (pad still up): it goes out, so a restart from the verse is clean.
        let mut st = 0;
        assert_eq!(pad_start_step(PadStart::Intro, true, 0, 1, &mut st), Some(true));
        assert_eq!(pad_start_step(PadStart::Intro, false, 0, 1, &mut st), Some(false));
        assert_eq!(pad_start_step(PadStart::Intro, true, 2, 1, &mut st), None);
        // Whole-song pad: stopping leaves it (it carries the ending).
        let mut st = 0;
        assert_eq!(pad_start_step(PadStart::Song, true, 0, 1, &mut st), Some(true));
        assert_eq!(pad_start_step(PadStart::Song, false, 3, 1, &mut st), None);
        let mut st = 0;
        // Starting from the bridge: the intro pad isn't wanted.
        assert_eq!(pad_start_step(PadStart::Intro, true, 4, 1, &mut st), None);
        assert_eq!(pad_start_step(PadStart::Intro, true, 5, 1, &mut st), None);
        // Whole song: in at the start, never taken out.
        let mut st = 0;
        assert_eq!(pad_start_step(PadStart::Song, true, 2, 1, &mut st), Some(true));
        assert_eq!(pad_start_step(PadStart::Song, true, 6, 1, &mut st), None);
        // No pad: nothing, ever.
        let mut st = 0;
        assert_eq!(pad_start_step(PadStart::Off, true, 0, 1, &mut st), None);
    }

    #[test]
    fn medley_points_map_onto_the_arrangement_and_blend_lengths_follow_the_tempo() {
        let root = std::env::temp_dir().join(format!("rig-medley-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let spec = clicksong::Spec { name: "M".into(), bpm: 60.0, beats_per_bar: 4, key: "E".into(), sections: vec![("Intro".into(), 2), ("Verse".into(), 2), ("Chorus".into(), 2)], guide: false };
        let (a, _) = clicksong::create(&root, &spec, &|_: &str| Some(vec![0.2f32; 4000])).unwrap();
        let mut l = load(&a, 48_000, 2).unwrap();
        let blk = |n: &str| Block { section: n.into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] };
        l.file.arrangement = vec![blk("Intro"), blk("Verse"), blk("Chorus")];
        assert!(l.song.sections.iter().any(|s| s.name == "Verse"), "sections: {:?}", l.song.sections.iter().map(|s| &s.name).collect::<Vec<_>>());
        assert_eq!(arr_index(&l, 1), Some(1));
        // Stop: no medley, whatever is set.
        l.file.transition.leave_after = Some(1);
        assert_eq!(medley_exit(&l), None);
        // Segue: leaves after the second block.
        l.file.transition.mode = songfile::TransitionMode::Segue;
        assert_eq!(medley_exit(&l), arr_index(&l, 1));
        // A block naming a section the song doesn't have is skipped by the engine.
        l.file.arrangement.insert(0, Block { section: "Nope".into(), muted: vec![], trims: vec![], note: String::new(), semis: 0, lift: 0.0, cut: [0.0; 2], guide: None, pieces: vec![] });
        assert_eq!(arr_index(&l, 0), None);
        assert_eq!(arr_index(&l, 2), Some(1));
        // Blend lengths at 60 BPM, 48 kHz.
        assert_eq!(blend_frames(Blend::Cut, &l), 0);
        assert_eq!(blend_frames(Blend::Short, &l), 14_400);
        assert_eq!(blend_frames(Blend::Beat, &l), 48_000);
        assert_eq!(blend_frames(Blend::Bar, &l), 192_000);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_smooth_transition_is_prepared_from_both_songs() {
        let root = std::env::temp_dir().join(format!("rig-smooth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |n: &str, bpm: f64| clicksong::Spec { name: n.into(), bpm, beats_per_bar: 4, key: "E".into(), sections: vec![("Verse".into(), 4), ("Chorus".into(), 4)], guide: false };
        let voice = |_: &str| Some(vec![0.2f32; 4000]);
        let (a, _) = clicksong::create(&root, &mk("We Want Revival", 75.0), &voice).unwrap();
        let (b, _) = clicksong::create(&root, &mk("Worthy", 67.5), &voice).unwrap();
        let sr = 48_000;
        let la = load(&a, sr, 2).unwrap();
        let lb = load(&b, sr, 2).unwrap();
        let settings = Settings::default();
        // A count-in or pickup block is skipped: it comes in at the first real block.
        let entry = entry_item(&lb, None);
        assert!(!lead_in(&lb.song.sections[lb.arr.items[entry].section].name));
        let exit = exit_src(&la).unwrap();
        let p = prepare("t".into(), side(&settings, &la), Some(exit), 75.0, side(&settings, &lb), entry, "Worthy".into(), false, Route::Pair(2), sr, root.join("voice"));
        let pre = p.prelude.as_ref().expect("different tempos: a glide entry");
        assert_eq!(pre.item, entry);
        assert_eq!(pre.stems.len(), lb.stems.len());
        // Held at 75 first: 8 beats of 67.5 BPM source in 8 beats at 75.
        let beat_src = sr as f64 * 60.0 / 67.5;
        assert!((pre.map[1].1 as f64 - 8.0 * beat_src).abs() < 2.0, "{:?}", &pre.map[..2]);
        assert!((pre.map[1].0 as f64 - 8.0 * sr as f64 * 60.0 / 75.0).abs() < 2.0);
        let sec = &lb.song.sections[lb.arr.items[entry].section];
        assert!(pre.map.last().unwrap().1 < sec.len(), "stays inside the entry block");
        assert!(p.wash.is_some(), "the wash over the seam");
        assert_eq!(p.ring, (sr as f64 * 60.0 / 75.0).round() as u64 * 2, "two beats of ring-out");
        assert!(p.cue.is_none(), "announcing was off");
        // And the engine takes the entry.
        let mut e = make_engine(&settings, &lb, 2).unwrap();
        e.set_prelude(pre.clone());
        e.handle(Command::Locate(entry));
        e.handle(Command::SetCountIn(false));
        e.handle(Command::Play);
        let mut buf = vec![0f32; 4800 * 2];
        e.process(&mut buf);
        assert!(e.snapshot().frame_in_section > 0);
        // A cut (no known exit) has no settle or wash, just the glide and the ring-out.
        let p = prepare("c".into(), side(&settings, &la), None, 75.0, side(&settings, &lb), entry, "Worthy".into(), false, Route::Pair(2), sr, root.join("voice"));
        assert!(p.wash.is_none() && p.settle == (0, 1.0) && p.prelude.is_some());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_click_gets_its_own_fader_and_keeps_your_routing() {
        let mut s = Settings::default();
        // As saved by 0.13: one "Click & guide" bus, set to the in-ears at +1.6 dB.
        s.bus_list.retain(|b| b.id != "guide");
        let c = s.bus_list.iter_mut().find(|b| b.id == "cues").unwrap();
        c.name = "Click & guide".into();
        c.gain = 1.2;
        c.route = Some(Route::Pair(2));
        s.ensure_buses();
        let click = s.bus_list.iter().find(|b| b.id == "cues").unwrap();
        let guide = s.bus_list.iter().find(|b| b.id == "guide").unwrap();
        assert_eq!(click.name, "Click");
        assert_eq!((guide.name.as_str(), guide.gain, guide.route), ("Guide", 1.2, Some(Route::Pair(2))), "the guide starts where the shared bus was");
        assert_eq!(s.bus_list.iter().position(|b| b.id == "guide"), s.bus_list.iter().position(|b| b.id == "cues").map(|p| p + 1));
        assert_eq!(s.bus_id_for("Click Track"), "cues");
        assert_eq!(s.bus_id_for("Guide"), "guide");
        assert_eq!(s.bus_id_for("Cues"), "guide");
        // A guide with no output of its own follows the click's.
        s.bus_mut("guide").unwrap().route = None;
        assert_eq!(s.bus_route("guide"), Route::Pair(2));
        // Running it again changes nothing.
        let before = s.bus_list.len();
        s.ensure_buses();
        assert_eq!(s.bus_list.len(), before);
        // Quiet and loud click files come out at the same peak.
        let quiet = StemAudio::mono(vec![0.1, -0.2, 0.05]);
        let loud = StemAudio::mono(vec![0.9, -1.0, 0.3]);
        assert!((even_peak(&quiet, CUE_PEAK).data[1] + CUE_PEAK).abs() < 1e-6);
        assert!((even_peak(&loud, CUE_PEAK).data[1] + CUE_PEAK).abs() < 1e-6);
        assert_eq!(even_peak(&StemAudio::mono(vec![0.0; 4]), CUE_PEAK).data[0], 0.0, "silence stays silence");
    }
}
