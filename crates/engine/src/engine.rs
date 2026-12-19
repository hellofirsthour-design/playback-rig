//! The playback engine. `process` runs on the audio thread: it never allocates,
//! locks or blocks. Commands come in through `handle`, which the host calls from
//! the audio thread after draining a lock-free queue.

use crate::model::{Arrangement, ClickMix, GuideCall, KeyLayer, Route, Song, StemAudio, StemInfo};
use serde::{Deserialize, Serialize};

/// When a queued jump happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quantize {
    /// As soon as a short fade allows (about 5 ms).
    Now,
    /// On the next downbeat.
    Bar,
    /// When the current block finishes.
    SectionEnd,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Play,
    /// Fades out and stops. When already stopped, returns to the top.
    Stop,
    /// While stopped: move the playhead to the start of a block.
    Locate(usize),
    /// Move the playhead to a frame inside a block (scrubbing). While playing it
    /// jumps there immediately, with the usual short fades.
    Seek(usize, u64),
    /// Queue the next block. Pressing again while a jump is queued moves the target one further.
    Next,
    /// Play the current block again after it ends.
    RepeatCurrent,
    /// Queue a specific block.
    Goto(usize),
    CancelJump,
    /// Loop the current block until turned off.
    ToggleVamp,
    SetQuantize(Quantize),
    SetStemGain(usize, f32),
    SetStemMute(usize, bool),
    SetStemRoute(usize, Route),
    SetClick(bool),
    SetClickGain(f32),
    SetClickRoute(Route),
    SetCountIn(bool),
    /// Fades the whole song out over this many frames, then stops (song transitions).
    FadeOut(u64),
    /// Starts playing after this many frames of silence, with no count-in (a segue
    /// that has to land on an exact frame).
    PlayAfter(u64),
    /// "Fade out now" on stage: fades the tracks and the guide out over this many frames
    /// but keeps playing, so the click (click stems and the built-in click) carries on
    /// until you stop.
    FadeTracks(u64),
    /// Length (frames) of the ring-out at a jump: where the arrangement skips ahead, the
    /// music from where it left keeps sounding briefly and fades away under the new block.
    /// 0 = a straight cut.
    SetJoinTail(u64),
    /// A medley's way out: the song ends after this block (when it gets there in order),
    /// so the next song can take over. None = play to the end.
    SetEndAfter(Option<usize>),
    /// Like FadeOut, but the fade starts this many frames from now (a cut to another
    /// song lands on a bar line partway through an audio buffer).
    FadeOutAt(u64, u64),
    /// When the song ends (its end or a medley's exit), its sustained parts (keys, pads,
    /// guitars, strings) ring on for this many frames, fading, while the next song starts;
    /// vocals, rhythm, click and guide stop cleanly on the beat. 0 = everything stops.
    SetExitRing(u64),
    /// Over the last this-many frames before the song ends, the music (not click or guide)
    /// eases down to this gain, like the band bringing it down before a transition.
    /// (0, _) = off.
    SetSettle(u64, f32),
    /// A cut to another song: this many frames from now the song stops on the line, its
    /// sustained parts ringing on for the second number of frames (like a song's end with
    /// SetExitRing).
    RingOutAt(u64, u64),
    /// The built-in click's subdivision: clicks per beat (1 = quarters, 2 = eighths,
    /// 3 = triplets, 4 = sixteenths). The in-between clicks are softer and lower.
    SetClickDiv(u8),
    /// The click's levels by where each click falls (accent, beats, 8ths, 16ths, half-time).
    SetClickMix(ClickMix),
}

/// Second-order high-pass (RBJ, Q 0.707): [b0, b1, b2, a1, a2], normalized.
fn highpass(hz: f32, sr: f32) -> [f32; 5] {
    let w = std::f32::consts::TAU * hz / sr;
    let (sn, cs) = w.sin_cos();
    let a = sn / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + a;
    [(1.0 + cs) / 2.0 / a0, -(1.0 + cs) / a0, (1.0 + cs) / 2.0 / a0, -2.0 * cs / a0, (1.0 - a) / a0]
}

/// What the screen needs to draw, read after each `process` call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub playing: bool,
    pub counting_in: bool,
    pub finished: bool,
    pub item: usize,
    pub section: usize,
    pub frame_in_section: u64,
    pub section_frames: u64,
    pub bar: i64,
    pub beat: u32,
    pub pending: Option<usize>,
    pub frames_to_jump: Option<u64>,
    pub vamp: bool,
    /// Bars until this block ends (follows tempo changes).
    pub bars_left: f64,
    /// Tempo at the playhead.
    pub bpm: f64,
    /// The tracks are fading or faded out ("Fade out now"); the click carries on.
    pub tracks_out: bool,
    /// The key the tracks are playing in now, in semitones from the song's key (modulation).
    pub semis: i32,
}

struct Pending {
    target: usize,
    at: u64,
    /// Frame inside the target block to start from (0 = its start).
    from: u64,
    /// When the jump was asked for (absolute frame).
    queued: u64,
}

#[derive(Default)]
struct ClickVoice {
    phase: f32,
    step: f32,
    amp: f32,
    decay: f32,
    left: u32,
}

/// Frames a key change crossfades over (about 5 ms at 48 kHz).
const KEY_XF: u32 = 240;

pub struct Engine {
    song: Song,
    arr: Arrangement,
    stems: Vec<StemAudio>,
    /// The song in other keys, for modulated blocks; the key sounding now and the ring-out's.
    layers: Vec<KeyLayer>,
    cur_semis: i32,
    tail_semis: i32,
    /// A key change crossfades over a few ms: the key it came from and frames left.
    xf_semis: i32,
    xf_left: u32,
    mix: Vec<StemInfo>,
    channels: usize,
    sr: f32,
    fade: u64,
    smooth_k: f32,
    gains: Vec<f32>,
    /// Loudest sample each stem sent out during the last `process` call (for meters).
    peaks: Vec<f32>,
    quant: Quantize,
    click_on: bool,
    click_gain: f32,
    click_route: Route,
    count_in: bool,
    playing: bool,
    /// (frames left, fade length) of a fade-out that ends in a stop.
    stopping: Option<(u64, u64)>,
    count_left: u64,
    count_total: u64,
    /// Silent frames before playback starts (PlayAfter).
    wait: u64,
    item: usize,
    fpos: u64,
    abs: u64,
    pending: Option<Pending>,
    vamp: bool,
    last_jump: Option<u64>,
    last_beat: Option<i64>,
    click: ClickVoice,
    finished: bool,
    /// Stems that are a click track (kept by FadeTracks, left out of ring-outs).
    is_click: Vec<bool>,
    /// (frames left, length) of a tracks-only fade; stays at (0, n) once faded.
    track_fade: Option<(u64, u64)>,
    /// Ring-out at jumps: configured length, and the one sounding now.
    tail_frames: u64,
    tail_src: u64,
    tail_left: u64,
    tail_len: u64,
    /// Each stem's level when the ring-out started.
    tail_gains: Vec<f32>,
    /// Medley exit: the song ends after this block.
    end_after: Option<usize>,
    /// Frames before a scheduled stop fade begins (FadeOutAt).
    stop_delay: u64,
    /// Stems that ring on at a jump or exit (sustained parts; see `Role`).
    ring_ok: Vec<bool>,
    /// High-pass (about 180 Hz) for the ring-out, so it never muddies the low end:
    /// biquad coefficients and each stem's filter state (x1 x2 y1 y2, left and right).
    hp_k: [f32; 5],
    hp: Vec<[f32; 8]>,
    exit_ring: u64,
    /// Finished, but the exit ring is still sounding.
    draining: bool,
    /// The tempo-glide entry (see `Prelude`), whether it's playing, and where.
    prelude: Option<Box<crate::model::Prelude>>,
    pre_on: bool,
    pre_pos: u64,
    pre_seg: usize,
    settle_len: u64,
    settle_gain: f32,
    ring_at: Option<(u64, u64)>,
    click_div: u32,
    click_mix: ClickMix,
}

impl Engine {
    /// `channels` is the number of outputs on the interface (e.g. 10).
    pub fn new(song: Song, arr: Arrangement, stems: Vec<StemAudio>, channels: usize) -> Result<Self, String> {
        song.validate()?;
        arr.validate(&song)?;
        if arr.items.is_empty() {
            return Err("the arrangement has no blocks".into());
        }
        if stems.len() != song.stems.len() {
            return Err(format!("song lists {} stems but {} were loaded", song.stems.len(), stems.len()));
        }
        if channels < 2 {
            return Err("the engine needs at least 2 output channels".into());
        }
        let sr = song.sample_rate as f32;
        let mix = song.stems.clone();
        let mut e = Engine {
            fade: (song.sample_rate as u64 / 200).max(1),
            smooth_k: 1.0 - (-1.0 / (0.005 * sr)).exp(),
            gains: vec![0.0; mix.len()],
            peaks: vec![0.0; mix.len()],
            is_click: mix.iter().map(|m| m.name.to_lowercase().contains("click")).collect(),
            track_fade: None,
            tail_frames: 0,
            tail_src: 0,
            tail_left: 0,
            tail_len: 0,
            tail_gains: vec![0.0; mix.len()],
            end_after: None,
            stop_delay: 0,
            ring_ok: mix.iter().map(|m| crate::model::stem_role(&m.name) == crate::model::Role::Sustain).collect(),
            hp_k: highpass(180.0, sr),
            hp: vec![[0.0; 8]; mix.len()],
            exit_ring: 0,
            draining: false,
            prelude: None,
            pre_on: false,
            pre_pos: 0,
            pre_seg: 0,
            settle_len: 0,
            settle_gain: 1.0,
            ring_at: None,
            click_div: 1,
            click_mix: ClickMix::default(),
            song,
            arr,
            stems,
            layers: vec![],
            cur_semis: 0,
            tail_semis: 0,
            xf_semis: 0,
            xf_left: 0,
            mix,
            channels,
            sr,
            quant: Quantize::Bar,
            click_on: true,
            click_gain: 0.8,
            click_route: if channels >= 4 { Route::Pair(2) } else { Route::Pair(0) },
            count_in: true,
            playing: false,
            stopping: None,
            count_left: 0,
            count_total: 0,
            wait: 0,
            item: 0,
            fpos: 0,
            abs: 0,
            pending: None,
            vamp: false,
            last_jump: None,
            last_beat: None,
            click: ClickVoice::default(),
            finished: false,
        };
        e.snap_gains();
        Ok(e)
    }

    pub fn song(&self) -> &Song {
        &self.song
    }
    pub fn arrangement(&self) -> &Arrangement {
        &self.arr
    }
    pub fn mix(&self) -> &[StemInfo] {
        &self.mix
    }
    pub fn is_playing(&self) -> bool {
        self.playing
    }
    /// Each stem's loudest output sample during the last `process` call, after its level,
    /// mutes and fades (0 when silent). For level meters; doesn't allocate.
    pub fn peaks(&self) -> &[f32] {
        &self.peaks
    }

    /// Replaces the arrangement. Only allowed while stopped; returns false otherwise.
    pub fn set_arrangement(&mut self, arr: Arrangement) -> Result<(), String> {
        if self.playing {
            return Err("stop playback before changing the arrangement".into());
        }
        arr.validate(&self.song)?;
        if arr.items.is_empty() {
            return Err("the arrangement has no blocks".into());
        }
        self.arr = arr;
        self.item = self.item.min(self.arr.items.len() - 1);
        self.fpos = 0;
        Ok(())
    }

    /// Swaps in a new arrangement while playing, without allocating or freeing:
    /// `new` receives the old arrangement, so the caller frees it off the audio thread.
    /// `keep` is the index, in the new arrangement, of the block that is playing now.
    /// The caller must validate `new` against the song first (`Arrangement::validate`).
    /// If the block at `keep` is a different section, playback moves to its start.
    pub fn swap_arrangement(&mut self, new: &mut Arrangement, keep: usize) {
        if new.items.is_empty() {
            return;
        }
        let old_section = self.arr.items.get(self.item).map(|it| it.section);
        std::mem::swap(&mut self.arr, new);
        self.item = keep.min(self.arr.items.len() - 1);
        self.pending = None;
        // A medley exit or a tempo-glide entry made for the old arrangement doesn't apply to
        // the new one (an exit past the end would read past the arrangement).
        self.end_after = self.end_after.filter(|e| *e < self.arr.items.len());
        self.pre_on = false;
        if Some(self.arr.items[self.item].section) != old_section {
            self.fpos = 0;
            if self.playing {
                self.last_jump = Some(self.abs);
                self.last_beat = None;
            }
        }
        self.finished = false;
    }

    pub fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Play => self.play(),
            Command::Stop => self.stop(),
            Command::Locate(i) => {
                if !self.playing && i < self.arr.items.len() {
                    self.item = i;
                    self.fpos = 0;
                    self.finished = false;
                }
            }
            Command::Seek(i, frame) => {
                if i < self.arr.items.len() {
                    let frame = frame.min(self.block_len(i).saturating_sub(1));
                    if self.playing && self.count_left == 0 {
                        self.pending = Some(Pending { target: i, at: self.abs + self.fade, from: frame, queued: self.abs });
                    } else if !self.playing {
                        self.item = i;
                        self.fpos = frame;
                        self.finished = false;
                    }
                }
            }
            Command::Next => {
                let base = self.pending.as_ref().map(|p| p.target).unwrap_or(self.item);
                self.queue(base + 1, self.quant);
            }
            Command::RepeatCurrent => self.queue(self.item, Quantize::SectionEnd),
            Command::Goto(i) => self.queue(i, self.quant),
            Command::CancelJump => self.pending = None,
            Command::ToggleVamp => self.vamp = !self.vamp,
            Command::SetQuantize(q) => self.quant = q,
            Command::SetStemGain(i, g) => {
                if let Some(m) = self.mix.get_mut(i) {
                    m.gain = g.clamp(0.0, 4.0);
                }
            }
            Command::SetStemMute(i, v) => {
                if let Some(m) = self.mix.get_mut(i) {
                    m.muted = v;
                }
            }
            Command::SetStemRoute(i, r) => {
                if let Some(m) = self.mix.get_mut(i) {
                    m.route = r;
                }
            }
            Command::SetClick(v) => self.click_on = v,
            Command::SetClickGain(g) => self.click_gain = g.clamp(0.0, 2.0),
            Command::SetClickRoute(r) => self.click_route = r,
            Command::SetCountIn(v) => self.count_in = v,
            Command::PlayAfter(n) => {
                if !self.playing {
                    let count_in = self.count_in;
                    self.count_in = false;
                    self.play();
                    self.count_in = count_in;
                    self.wait = n;
                }
            }
            Command::FadeTracks(n) => {
                if self.playing && self.track_fade.is_none() {
                    let n = n.max(1);
                    self.track_fade = Some((n, n));
                }
            }
            Command::SetJoinTail(n) => self.tail_frames = n,
            Command::SetExitRing(n) => self.exit_ring = n,
            Command::SetClickDiv(d) => self.click_div = d.clamp(1, 4) as u32,
            Command::SetClickMix(m) => self.click_mix = m,
            Command::SetSettle(n, g) => {
                self.settle_len = n;
                self.settle_gain = if g.is_finite() { g.clamp(0.0, 1.0) } else { 1.0 };
            }
            Command::RingOutAt(delay, len) => {
                if self.playing && self.count_left == 0 {
                    self.pending = None;
                    self.ring_at = Some((delay, len.max(1)));
                }
            }
            Command::FadeOutAt(delay, n) => {
                if self.playing && self.count_left == 0 {
                    self.pending = None;
                    let n = n.max(1);
                    self.stop_delay = delay;
                    self.stopping = Some((n, n));
                }
            }
            Command::SetEndAfter(e) => self.end_after = e.filter(|i| *i < self.arr.items.len()),
            Command::FadeOut(n) => {
                if self.playing {
                    self.pending = None;
                    if self.count_left > 0 {
                        self.stop();
                    } else {
                        let n = n.max(1);
                        let left = self.stopping.map_or(n, |(l, _)| l.min(n));
                        self.stopping = Some((left, n.max(left)));
                    }
                }
            }
        }
    }

    fn play(&mut self) {
        if self.playing {
            self.stopping = None;
            return;
        }
        if self.finished {
            self.item = 0;
            self.fpos = 0;
            self.finished = false;
        }
        self.playing = true;
        self.stopping = None;
        self.stop_delay = 0;
        self.pending = None;
        self.track_fade = None;
        self.tail_left = 0;
        self.draining = false;
        self.ring_at = None;
        self.pre_on = self.prelude.as_ref().is_some_and(|p| p.item == self.item && self.fpos == 0 && p.map.len() > 1);
        self.pre_pos = 0;
        self.pre_seg = 0;
        self.last_beat = None;
        self.snap_gains();
        if self.count_in {
            // One bar at the tempo where playback starts.
            let s = self.start_of(self.item) as f64 + self.fpos as f64;
            let fpb = self.song.sample_rate as f64 * 60.0 / self.song.bpm_at(s);
            self.count_total = (fpb * self.song.beats_per_bar as f64).round() as u64;
            self.count_left = self.count_total;
        } else {
            self.count_left = 0;
            self.last_jump = Some(self.abs);
        }
    }

    fn stop(&mut self) {
        if !self.playing {
            self.track_fade = None;
            self.item = 0;
            self.fpos = 0;
            self.pending = None;
            self.finished = false;
            return;
        }
        self.pending = None;
        self.stop_delay = 0;
        if self.count_left > 0 || self.wait > 0 {
            self.count_left = 0;
            self.wait = 0;
            self.playing = false;
            self.click.left = 0;
        } else {
            self.stopping = Some((self.fade, self.fade));
        }
    }

    fn queue(&mut self, target: usize, q: Quantize) {
        if target >= self.arr.items.len() {
            return;
        }
        if !self.playing {
            self.item = target;
            self.fpos = 0;
            return;
        }
        let at = self.boundary(q);
        self.pending = Some(Pending { target, at, from: 0, queued: self.abs });
    }

    /// The block's first source frame (its section's start, after any cut).
    fn start_of(&self, item: usize) -> u64 {
        self.arr.items[item].span(&self.song).0
    }

    /// The song in the other keys its blocks modulate to (made off the audio thread).
    /// Returns the old ones, to be dropped elsewhere.
    pub fn set_layers(&mut self, layers: Vec<KeyLayer>) -> Vec<KeyLayer> {
        std::mem::replace(&mut self.layers, layers)
    }

    /// The key the tracks play in at this point: the block's own, or the next block's
    /// during its lift (only when it comes next as planned).
    fn semis_now(&self) -> i32 {
        let it = &self.arr.items[self.item];
        let next = self.item + 1;
        if self.pending.is_none() && !self.vamp && next < self.arr.items.len() {
            let n = &self.arr.items[next];
            if n.lift > 0 && n.semis != it.semis && self.fpos + n.lift >= self.block_len(self.item) {
                return n.semis;
            }
        }
        it.semis
    }

    /// One frame of a stem in a key: from its layer, or as recorded (the song's key, a stem
    /// that keeps its pitch, or past the layer's end).
    #[inline]
    fn stem_frame(&self, i: usize, src: u64, semis: i32) -> (f32, f32) {
        if semis != 0 {
            for l in self.layers.iter() {
                if l.semis == semis && src >= l.start {
                    if let Some(Some(a)) = l.stems.get(i) {
                        if src - l.start < a.frames() {
                            return a.frame(src - l.start);
                        }
                    }
                }
            }
        }
        self.stems[i].frame(src)
    }

    /// How long a block plays: its section, or less if it fades out early.
    fn block_len(&self, item: usize) -> u64 {
        let len = self.arr.items[item].span(&self.song).1;
        match self.arr.items[item].fade_out {
            Some((s, l)) => len.min(s + l).max(1),
            None => len,
        }
    }

    /// Frames until the song ends by itself, if nothing else is pressed. None while
    /// vamping or stopping (a stop is never a cue for the next song).
    pub fn frames_left(&self) -> Option<u64> {
        if !self.playing || self.vamp || self.stopping.is_some() {
            return None;
        }
        let (from_cur, next) = match &self.pending {
            Some(p) => (p.at.saturating_sub(self.abs) + self.block_len(p.target).saturating_sub(p.from), p.target + 1),
            None => (self.block_len(self.item).saturating_sub(self.fpos), self.item + 1),
        };
        let last = self.last_item(next.saturating_sub(1));
        let rest: u64 = (next..=last).map(|i| self.block_len(i)).sum();
        Some(self.wait + self.count_left + from_cur + rest)
    }

    /// The song's last block from `item` on: the medley exit if it's still ahead, else the end.
    fn last_item(&self, item: usize) -> usize {
        match self.end_after {
            Some(e) if item <= e => e.min(self.arr.items.len() - 1),
            _ => self.arr.items.len() - 1,
        }
    }

    /// Frames to the next bar line (for a song that takes over on the bar). None when
    /// not playing music yet (count-in, waiting).
    /// Where the song is in its bar (beats, fractional) and its tempo there, while it plays
    /// past any count-in. The Drummer locks to this.
    pub fn bar_phase(&self) -> Option<(f64, f64)> {
        if !self.playing || self.count_left > 0 || self.wait > 0 || self.stopping.is_some() {
            return None;
        }
        let s = (self.start_of(self.item) + self.fpos) as f64;
        let bpb = self.song.beats_per_bar.max(1) as f64;
        Some(((self.song.beat_pos(s) - self.shift()).rem_euclid(bpb), self.song.bpm_at(s)))
    }

    /// How far the bar lines are moved in the block playing (after bars of another meter).
    fn shift(&self) -> f64 {
        self.arr.items.get(self.item).map_or(0.0, |it| self.song.bar_shift(it.section))
    }

    pub fn frames_to_bar(&self) -> Option<u64> {
        (self.playing && self.count_left == 0 && self.wait == 0 && self.stopping.is_none()).then(|| self.boundary(Quantize::Bar).saturating_sub(self.abs))
    }

    /// Absolute frame of the next allowed jump point.
    fn boundary(&self, q: Quantize) -> u64 {
        let start = self.start_of(self.item);
        let rem = self.block_len(self.item).saturating_sub(self.fpos);
        let d = match q {
            Quantize::Now => self.fade,
            Quantize::SectionEnd => rem,
            Quantize::Bar => {
                let s = (start + self.fpos) as f64;
                let bpb = self.song.beats_per_bar as f64;
                let sh = self.shift();
                let mut nb = ((self.song.beat_pos(s) - sh) / bpb).ceil() * bpb + sh;
                let mut b = self.song.beat_frame(nb);
                if b - s < self.fade as f64 {
                    nb += bpb;
                    b = self.song.beat_frame(nb);
                }
                ((b - s).round() as u64).max(self.fade)
            }
        };
        self.abs + d.min(rem)
    }

    fn natural_next(&self) -> Option<usize> {
        if self.vamp {
            Some(self.item)
        } else if self.end_after == Some(self.item) {
            None // the medley leaves here
        } else if self.item + 1 < self.arr.items.len() {
            Some(self.item + 1)
        } else {
            None
        }
    }

    fn contiguous(&self, a: usize, b: usize) -> bool {
        let (sa, la) = self.arr.items[a].span(&self.song);
        self.block_len(a) == la && sa + la == self.start_of(b)
    }

    fn start_tail(&mut self, len: u64) {
        self.tail_src = self.start_of(self.item) + self.fpos;
        self.tail_semis = self.cur_semis;
        self.tail_len = len;
        self.tail_left = len;
        self.tail_gains.copy_from_slice(&self.gains);
        self.hp.iter_mut().for_each(|s| *s = [0.0; 8]);
    }

    /// One frame of ring-out: the sustained parts carry on from where the music left,
    /// high-passed, fading away along a smoothstep.
    fn tail_frame(&mut self, out: &mut [f32], base: usize, gain: f32) {
        if self.tail_left == 0 {
            return;
        }
        let k = self.tail_left as f32 / self.tail_len.max(1) as f32;
        let w = k * k * (3.0 - 2.0 * k) * gain;
        let [b0, b1, b2, a1, a2] = self.hp_k;
        for i in 0..self.stems.len() {
            if !self.ring_ok[i] {
                continue;
            }
            let g = self.tail_gains[i] * w;
            if g == 0.0 {
                continue;
            }
            let (l, r) = self.stem_frame(i, self.tail_src, self.tail_semis);
            let s = &mut self.hp[i];
            let yl = b0 * l + b1 * s[0] + b2 * s[1] - a1 * s[2] - a2 * s[3];
            let yr = b0 * r + b1 * s[4] + b2 * s[5] - a1 * s[6] - a2 * s[7];
            *s = [l, s[0], yl, s[2], r, s[4], yr, s[6]];
            Self::write(out, base, self.channels, self.mix[i].route, yl * g, yr * g);
        }
        self.tail_src += 1;
        self.tail_left -= 1;
        if self.tail_left == 0 {
            self.draining = false;
        }
    }

    /// Still making sound: playing, or a song that ended with its parts ringing on.
    pub fn is_sounding(&self) -> bool {
        self.playing || (self.draining && self.tail_left > 0)
    }

    /// The tempo-glide entry for when this song starts (set before it's handed to the
    /// audio thread). Ignored unless it has a stem for every stem and stays in its block.
    pub fn set_prelude(&mut self, p: crate::model::Prelude) {
        let ok = p.stems.len() == self.stems.len()
            && p.item < self.arr.items.len()
            && p.map.len() > 1
            && p.map.windows(2).all(|w| w[1].0 > w[0].0 && w[1].1 >= w[0].1)
            && p.map.last().is_some_and(|l| l.1 < self.block_len(p.item))
            && p.stems.iter().all(|s| s.frames() >= p.map.last().unwrap().0);
        self.prelude = ok.then(|| Box::new(p));
    }

    /// Frames until the next point where the audio cuts to somewhere else.
    fn frames_to_cut(&self) -> Option<u64> {
        if let Some((d, _)) = self.ring_at {
            return Some(d);
        }
        let rem = self.block_len(self.item).saturating_sub(self.fpos);
        if let Some(p) = &self.pending {
            let d = p.at.saturating_sub(self.abs);
            if d == rem && self.contiguous(self.item, p.target) {
                return None;
            }
            return Some(d);
        }
        match self.natural_next() {
            Some(n) if !self.contiguous(self.item, n) => Some(rem),
            None if self.exit_ring > 0 => Some(rem), // the song stops mid-music (a medley's exit)
            _ => None,
        }
    }

    fn enter(&mut self, item: usize, cut: bool) {
        if cut && self.tail_frames > 0 && self.count_left == 0 {
            // Ring-out: carry on from where the old block left, fading, under the new one.
            self.start_tail(self.tail_frames);
        }
        self.pre_on = false;
        self.item = item;
        self.fpos = 0;
        if cut {
            self.last_jump = Some(self.abs);
            self.last_beat = None;
        }
    }

    /// Where the guide stem reads from at source frame `src` (None = silence). In the
    /// last stretch of a block it plays the call for the block that's actually coming
    /// next (planned, queued, repeated or vamped); the call the recording had there for
    /// a different section is silenced.
    fn guide_src(&self, src: u64) -> Option<u64> {
        let it = &self.arr.items[self.item];
        let sec_end = self.song.sections[it.section].end;
        let start = self.start_of(self.item);
        let (next, d, queued) = match &self.pending {
            Some(p) => (Some(p.target), p.at.saturating_sub(self.abs), Some(p.queued)),
            None => (self.natural_next(), self.block_len(self.item).saturating_sub(self.fpos), None),
        };
        // The call for what's coming: its own section's, or the one chosen for that block.
        let call_of = |n: usize| match self.arr.items[n].call {
            GuideCall::Own => Some(self.arr.items[n].section),
            GuideCall::From(k) => Some(k),
            GuideCall::Off => None,
        };
        if let Some(ns) = next.and_then(call_of) {
            if let Some(Some((cs, ce))) = self.song.calls.get(ns) {
                let l = ce.saturating_sub(*cs);
                if d > 0 && d <= l {
                    // A jump asked for with less time left than its call takes: say the
                    // call from the start, from the moment it was asked for, so the band
                    // hears the name ("Bridge…") rather than only the end of the count.
                    if let Some(q) = queued {
                        let window = d + self.abs.saturating_sub(q);
                        if window < l {
                            let gs = cs + self.abs.saturating_sub(q);
                            return (gs < *ce).then_some(gs);
                        }
                    }
                    return Some(ce - d);
                }
            }
        }
        // The recording's own call before where this block ends, or before where its
        // section ends when the block's end is cut off (that call is for a section that
        // isn't coming at that moment).
        let end = start + self.block_len(self.item);
        let cut_end = it.cut.1 > 0;
        let silenced = self.song.calls.iter().flatten().any(|(cs, ce)| (*ce == end || (cut_end && *ce == sec_end)) && src >= *cs && src < *ce);
        if silenced {
            None
        } else {
            Some(src)
        }
    }

    fn target_gain(&self, i: usize) -> f32 {
        let m = &self.mix[i];
        let it = &self.arr.items[self.item];
        if m.muted || it.muted_stems.contains(&i) {
            return 0.0;
        }
        let mut g = m.gain;
        for t in &it.trims {
            if t.stem == i {
                g *= t.gain(self.fpos);
            }
        }
        // A silenced piece (the gain glides, so it fades in 5 ms); a pasted piece over it wins.
        let f = self.fpos;
        if it.pieces.iter().any(|p| p.stem == i && p.src.is_none() && f >= p.start && f < p.end)
            && !it.pieces.iter().any(|p| p.stem == i && p.src.is_some() && f >= p.start && f < p.end)
        {
            return 0.0;
        }
        g
    }

    /// A piece pasted on this track here: where it reads from, and how much of it is heard
    /// (it crossfades in and out over 5 ms so its edges never click).
    #[inline]
    fn pasted(&self, i: usize) -> Option<(u64, f32)> {
        let f = self.fpos;
        let p = self.arr.items[self.item].pieces.iter().find(|p| p.stem == i && p.src.is_some() && f >= p.start && f < p.end)?;
        let (pos, len) = (f - p.start, p.end - p.start);
        let fade = ((0.005 * self.sr) as u64).min(len / 2).max(1);
        let w = (pos as f32 / fade as f32).min((len - pos) as f32 / fade as f32).min(1.0);
        Some((p.src.unwrap_or(0) + pos, w))
    }

    fn snap_gains(&mut self) {
        for i in 0..self.gains.len() {
            self.gains[i] = self.target_gain(i);
        }
    }

    /// 2 = the bar's downbeat, 1 = a beat, 0 = a subdivision between beats.
    fn trigger_click(&mut self, level: u8) {
        self.trigger_click_at(level, 1.0);
    }

    fn trigger_click_at(&mut self, level: u8, gain: f32) {
        let (f, amp) = match level {
            2 => (1760.0, 0.9),
            1 => (1175.0, 0.9),
            _ => (880.0, 0.45),
        };
        let amp = amp * gain;
        self.click = ClickVoice {
            phase: 0.0,
            step: std::f32::consts::TAU * f / self.sr,
            amp,
            decay: (-90.0 / self.sr).exp(),
            left: (0.05 * self.sr) as u32,
        };
    }

    fn click_sample(&mut self) -> f32 {
        if self.click.left == 0 {
            return 0.0;
        }
        let v = self.click.phase.sin() * self.click.amp;
        self.click.phase += self.click.step;
        self.click.amp *= self.click.decay;
        self.click.left -= 1;
        v
    }

    #[inline]
    /// Output channels this engine renders.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Adds a stereo frame to the outputs a route names (shared with the audio thread's extras).
    pub fn write(out: &mut [f32], base: usize, ch: usize, route: Route, l: f32, r: f32) {
        match route {
            Route::Pair(c) => {
                let c = c as usize;
                if c + 1 < ch {
                    out[base + c] += l;
                    out[base + c + 1] += r;
                } else {
                    out[base] += l;
                    out[base + 1] += r;
                }
            }
            Route::Mono(c) => {
                let c = c as usize;
                let v = (l + r) * 0.5;
                out[base + if c < ch { c } else { 0 }] += v;
            }
        }
    }

    /// Fills `out` (interleaved, `channels` wide) with the next block of audio.
    pub fn process(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        self.peaks.iter_mut().for_each(|p| *p = 0.0);
        let ch = self.channels;
        let frames = out.len() / ch;
        let fade = self.fade as f32;
        let bpb = self.song.beats_per_bar as i64;
        // Where a finished song's ring-out takes over in this buffer (see `draining`).
        let mut drained_from = frames;
        let mut settle_rem = if self.settle_len > 0 && self.playing && self.count_left == 0 { self.frames_left().unwrap_or(u64::MAX) } else { u64::MAX };
        for f in 0..frames {
            if !self.playing {
                drained_from = f;
                break;
            }
            let base = f * ch;
            if self.wait > 0 {
                self.wait -= 1;
                self.abs += 1;
                if self.wait == 0 {
                    self.last_jump = Some(self.abs);
                }
                continue;
            }

            // Count-in: one bar of click before the audio starts.
            if self.count_left > 0 {
                let fpb = self.count_total as f64 / bpb.max(1) as f64;
                let done = (self.count_total - self.count_left) as f64;
                let beat = (done / fpb).floor() as i64;
                if done - beat as f64 * fpb < 1.0 {
                    self.trigger_click(if beat % bpb == 0 { 2 } else { 1 });
                }
                let c = self.click_sample() * self.click_gain;
                Self::write(out, base, ch, self.click_route, c, c);
                self.count_left -= 1;
                self.abs += 1;
                if self.count_left == 0 {
                    self.last_jump = Some(self.abs);
                    self.last_beat = None;
                }
                continue;
            }

            // A cut to another song, on its frame: stop here, sustained parts ringing on.
            if let Some((d, len)) = self.ring_at {
                if d == 0 {
                    self.ring_at = None;
                    self.start_tail(len);
                    self.draining = true;
                    self.playing = false;
                    self.finished = true;
                    self.pre_on = false;
                    drained_from = f;
                    break;
                }
                self.ring_at = Some((d - 1, len));
            }
            // Settle: the music eases down over the song's last stretch (see SetSettle).
            let settle = if settle_rem <= self.settle_len {
                let k = 1.0 - settle_rem as f32 / self.settle_len.max(1) as f32;
                1.0 + (self.settle_gain - 1.0) * k * k * (3.0 - 2.0 * k)
            } else {
                1.0
            };
            settle_rem = settle_rem.saturating_sub(1);

            // Jumps and block changes.
            let due = self.pending.as_ref().filter(|p| self.abs >= p.at).map(|p| (p.target, p.from));
            if let Some((t, from)) = due {
                let cut = from > 0 || !(self.fpos == self.block_len(self.item) && self.contiguous(self.item, t));
                self.pending = None;
                self.enter(t, cut);
                self.fpos = from.min(self.block_len(t).saturating_sub(1));
            }
            if self.fpos >= self.block_len(self.item) {
                match self.natural_next() {
                    Some(n) => {
                        let cut = !self.contiguous(self.item, n);
                        self.enter(n, cut);
                    }
                    None => {
                        if self.exit_ring > 0 {
                            self.start_tail(self.exit_ring);
                            self.draining = true;
                        }
                        self.playing = false;
                        self.finished = true;
                        self.pre_on = false;
                        drained_from = f;
                        break;
                    }
                }
            }

            // Envelopes: stop fade, fade out before a cut, fade in after one.
            let mut master = 1.0f32;
            if self.stop_delay > 0 {
                self.stop_delay -= 1; // a scheduled fade hasn't started yet
            } else if let Some((left, total)) = self.stopping {
                if left == 0 {
                    self.playing = false;
                    self.stopping = None;
                    self.track_fade = None;
                    break;
                }
                master = left as f32 / total as f32;
                self.stopping = Some((left - 1, total));
            }
            // A block that fades out (e.g. an ending cut short) takes the click with it.
            if let Some((s, l)) = self.arr.items[self.item].fade_out {
                if self.fpos >= s {
                    master *= 1.0 - ((self.fpos - s) as f32 / l as f32).min(1.0);
                }
            }
            let mut env = master;
            // Fade before a cut. Parts that ring on through it (a ring-out) carry straight
            // on instead, so they skip this fade.
            let mut cut_env = 1.0f32;
            if let Some(d) = self.frames_to_cut() {
                if (d as f32) < fade {
                    cut_env = d as f32 / fade;
                }
            }
            let rings = self.tail_frames > 0 || self.ring_at.is_some() || (self.exit_ring > 0 && self.natural_next().is_none());
            if let Some(lj) = self.last_jump {
                let since = (self.abs - lj) as f32;
                if since < fade {
                    env *= (since + 1.0) / (fade + 1.0);
                }
            }

            // "Fade out now": tracks and guide fade, click stems don't.
            let mut tracks = 1.0f32;
            if let Some((left, total)) = self.track_fade {
                tracks = left as f32 / total as f32;
                if left > 0 {
                    self.track_fade = Some((left - 1, total));
                }
            }

            // The tempo-glide entry: the block position follows its key frames.
            if self.pre_on {
                if let Some(p) = self.prelude.as_ref() {
                    while self.pre_seg + 2 < p.map.len() && p.map[self.pre_seg + 1].0 <= self.pre_pos {
                        self.pre_seg += 1;
                    }
                    let (o0, s0) = p.map[self.pre_seg];
                    let (o1, s1) = p.map[self.pre_seg + 1];
                    let t = (self.pre_pos.saturating_sub(o0)) as f64 / (o1 - o0).max(1) as f64;
                    self.fpos = s0 + ((s1 - s0) as f64 * t.min(1.0)).round() as u64;
                }
            }
            let pre_len = self.prelude.as_ref().map_or(0, |p| p.map.last().unwrap().0);
            // Last 1024 frames of the entry: crossfade into the song's own audio.
            let pre_x = if self.pre_on { ((self.pre_pos + 1024).saturating_sub(pre_len)) as f32 / 1024.0 } else { 1.0 };

            // The key: on a modulation the old key's ring-out stops quickly so it can't clash.
            let semis = self.semis_now();
            if semis != self.cur_semis {
                self.xf_semis = self.cur_semis;
                self.xf_left = KEY_XF;
                self.cur_semis = semis;
                let short = (0.03 * self.sr) as u64;
                if self.tail_left > short {
                    self.tail_len = self.tail_len * short / self.tail_left.max(1);
                    self.tail_left = short;
                }
            }
            // Stems.
            let src = self.start_of(self.item) + self.fpos;
            // The click track's level here: each recorded click by where it lands (its window
            // opens 10 ms before the grid point, so the whole click gets one level).
            let click_track = if self.click_mix.is_plain() {
                1.0
            } else {
                let early = (0.01 * self.sr) as f64;
                let k = ((self.song.beat_pos(src as f64 + early) - self.shift()) * 4.0).floor() as i64;
                self.click_mix.gain(k, bpb)
            };
            for i in 0..self.stems.len() {
                let t = self.target_gain(i);
                let g = &mut self.gains[i];
                *g += (t - *g) * self.smooth_k;
                if t == 0.0 && *g < 1e-5 {
                    *g = 0.0;
                    continue;
                }
                let ce = if self.ring_ok[i] && rings { 1.0 } else { cut_env };
                let cue = self.is_click[i] || Some(i) == self.song.guide_stem;
                let gg = *g * env * ce * if self.is_click[i] { click_track } else { tracks } * if cue { 1.0 } else { settle };
                if gg == 0.0 {
                    continue;
                }
                let (mut l, mut r) = if Some(i) == self.song.guide_stem && !self.song.calls.is_empty() && !self.pre_on {
                    match self.guide_src(src) {
                        Some(gs) => self.stems[i].frame(gs),
                        None => (0.0, 0.0),
                    }
                } else if self.xf_left > 0 {
                    let k = self.xf_left as f32 / KEY_XF as f32;
                    let (al, ar) = self.stem_frame(i, src, self.xf_semis);
                    let (bl, br) = self.stem_frame(i, src, semis);
                    (al * k + bl * (1.0 - k), ar * k + br * (1.0 - k))
                } else {
                    self.stem_frame(i, src, semis)
                };
                if self.pre_on {
                    if let Some(p) = self.prelude.as_ref() {
                        let (pl, pr) = p.stems[i].frame(self.pre_pos);
                        l = pl * (1.0 - pre_x) + l * pre_x;
                        r = pr * (1.0 - pre_x) + r * pre_x;
                    }
                }
                if let Some((ps, w)) = self.pasted(i) {
                    let (pl, pr) = if Some(i) == self.song.guide_stem { self.stems[i].frame(ps) } else { self.stem_frame(i, ps, semis) };
                    l = l * (1.0 - w) + pl * w;
                    r = r * (1.0 - w) + pr * w;
                }
                let (ol, or) = (l * gg, r * gg);
                let pk = ol.abs().max(or.abs());
                if pk > self.peaks[i] {
                    self.peaks[i] = pk;
                }
                Self::write(out, base, ch, self.mix[i].route, ol, or);
            }

            if self.xf_left > 0 {
                self.xf_left -= 1;
            }
            // Ring-out from a jump: the sustained parts carry on from where they left.
            self.tail_frame(out, base, master * tracks * settle);

            // Click, locked to the song's own bar grid (and its subdivision).
            let div = self.click_div.max(1) as i64;
            let pos = self.song.beat_pos(src as f64) * div as f64;
            let sub = pos.floor() as i64;
            if self.click_on && pos >= 0.0 && self.last_beat != Some(sub) && src as f64 - self.song.beat_frame(sub as f64 / div as f64) < 1.0 {
                // (bar lines moved by whole beats in a section after bars of another meter)
                let sh = (self.shift() * div as f64).round() as i64;
                let level = if (sub - sh).rem_euclid(bpb * div) == 0 { 2 } else if sub.rem_euclid(div) == 0 { 1 } else { 0 };
                // Where it falls on the 16th grid (triplets count as 8ths), for the click mix.
                let k16 = (sub - sh).div_euclid(div) * 4 + match (div, sub.rem_euclid(div)) {
                    (_, 0) => 0,
                    (2, _) | (3, _) => 2,
                    (_, r) => r,
                };
                let g = self.click_mix.gain(k16, bpb);
                if g > 0.0 {
                    self.trigger_click_at(level, g);
                }
            }
            self.last_beat = Some(sub);
            let c = self.click_sample() * self.click_gain * master;
            if c != 0.0 {
                Self::write(out, base, ch, self.click_route, c, c);
            }

            self.fpos += 1;
            self.abs += 1;
            if self.pre_on {
                self.pre_pos += 1;
                if self.pre_pos >= pre_len {
                    // The entry hands back: the song carries on from exactly where it got to.
                    self.pre_on = false;
                    self.fpos = self.prelude.as_ref().map_or(self.fpos, |p| p.map.last().unwrap().1);
                }
            }
        }
        if self.draining {
            let g = if self.settle_len > 0 { self.settle_gain } else { 1.0 };
            for f in drained_from..frames {
                self.tail_frame(out, f * ch, g);
                if !self.draining {
                    break;
                }
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let it = self.item.min(self.arr.items.len() - 1);
        let start = self.start_of(it);
        let src = (start + self.fpos) as f64;
        let pos = self.song.beat_pos(src);
        let beat = pos.floor() as i64;
        let bpb = self.song.beats_per_bar as i64;
        let end = self.song.beat_pos((start + self.block_len(it)) as f64);
        Snapshot {
            playing: self.playing,
            counting_in: self.count_left > 0,
            finished: self.finished,
            item: it,
            section: self.arr.items[it].section,
            frame_in_section: self.fpos,
            section_frames: self.block_len(it),
            bar: (beat - self.song.bar_shift(self.arr.items[it].section).round() as i64).div_euclid(bpb) + 1,
            beat: (beat - self.song.bar_shift(self.arr.items[it].section).round() as i64).rem_euclid(bpb) as u32 + 1,
            pending: self.pending.as_ref().map(|p| p.target),
            frames_to_jump: self.pending.as_ref().map(|p| p.at.saturating_sub(self.abs)),
            vamp: self.vamp,
            bars_left: ((end - pos) / bpb.max(1) as f64).max(0.0),
            bpm: self.song.bpm_at(src),
            tracks_out: self.track_fade.is_some(),
            semis: self.cur_semis,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    const SR: u32 = 1000; // 60 BPM -> 1000 frames per beat, 4000 per bar
    const CH: usize = 4;

    /// Three 2-bar sections A, B, C. One mono stem whose sample value is its frame index,
    /// so the output tells us exactly which source frame was played.
    fn rig(arr: Option<&[&str]>) -> Engine {
        let song = Song {
            name: "Test".into(),
            sample_rate: SR,
            bpm: 60.0,
            beats_per_bar: 4,
            offset: 0,
            length: 24000,
            sections: vec![
                Section { name: "A".into(), start: 0, end: 8000 },
                Section { name: "B".into(), start: 8000, end: 16000 },
                Section { name: "C".into(), start: 16000, end: 24000 },
            ],
            stems: vec![StemInfo { name: "Ramp".into(), route: Route::Mono(0), gain: 1.0, muted: false }],
            guide_stem: None,
            calls: vec![],
            beat_frames: vec![],
            bar_shifts: vec![],
        };
        let arrangement = match arr {
            Some(names) => Arrangement::from_names(&song, names).unwrap(),
            None => Arrangement::linear(&song),
        };
        let audio = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let mut e = Engine::new(song, arrangement, vec![audio], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(false));
        e
    }

    /// Renders `frames` frames and returns every channel, de-interleaved.
    fn run(e: &mut Engine, frames: usize) -> Vec<Vec<f32>> {
        let mut chans = vec![Vec::with_capacity(frames); CH];
        let mut buf = vec![0.0; 256 * CH];
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(256);
            e.process(&mut buf[..n * CH]);
            for f in 0..n {
                for c in 0..CH {
                    chans[c].push(buf[f * CH + c]);
                }
            }
            done += n;
        }
        chans
    }

    #[test]
    fn plays_linear_song_and_finishes() {
        let mut e = rig(None);
        e.handle(Command::Play);
        let out = run(&mut e, 24100);
        assert_eq!(out[0][7999], 7999.0);
        assert_eq!(out[0][8000], 8000.0, "contiguous sections must not fade");
        assert_eq!(out[0][23999], 23999.0);
        assert_eq!(out[0][24050], 0.0);
        let s = e.snapshot();
        assert!(!s.playing && s.finished);
    }

    #[test]
    fn a_cut_block_plays_only_what_is_left_and_the_next_follows_with_no_gap() {
        // Cut A's last beat (1000 frames) and B's first half beat (500): A plays 0..7000,
        // then B straight on from 8500, then C as recorded. 22500 frames in all.
        let mut e = rig(None);
        let mut arr = e.arrangement().clone();
        arr.items[0].cut = (0, 1000);
        arr.items[1].cut = (500, 0);
        e.swap_arrangement(&mut arr, 0);
        e.handle(Command::Play);
        assert_eq!(e.snapshot().section_frames, 7000);
        let out = run(&mut e, 22600);
        assert_eq!(out[0][6900], 6900.0, "A as recorded");
        assert!(out[0][6999].abs() <= 6999.0, "never louder at the seam");
        assert_eq!(out[0][7050], 8550.0, "B right after A's cut, from its own cut");
        assert_eq!(out[0][14499], 15999.0, "B to its end");
        assert_eq!(out[0][14500], 16000.0, "B into C, which follows on as recorded");
        assert_eq!(out[0][22499], 23999.0);
        assert_eq!(out[0][22550], 0.0, "and the song ends 1500 frames sooner");
        assert!(e.snapshot().finished);
    }

    #[test]
    fn pieces_of_a_track_can_be_silenced_or_play_audio_from_elsewhere() {
        // Block A (0..8000): 1000..2000 silenced; 3000..4000 plays C's audio from 16000 (a
        // piece pasted there); 5000..6000 silenced with 5000..5500 pasted over it from 20000.
        use crate::model::Piece;
        let mut e = rig(None);
        let mut arr = e.arrangement().clone();
        arr.items[0].pieces = vec![
            Piece { stem: 0, start: 1000, end: 2000, src: None, muted: false },
            Piece { stem: 0, start: 3000, end: 4000, src: Some(16000), muted: false },
            Piece { stem: 0, start: 5000, end: 6000, src: None, muted: false },
            Piece { stem: 0, start: 5000, end: 5500, src: Some(20000), muted: false },
        ];
        e.swap_arrangement(&mut arr, 0);
        e.handle(Command::Play);
        let out = run(&mut e, 8000);
        assert_eq!(out[0][900], 900.0, "before the piece: as recorded");
        assert!(out[0][1500].abs() < 0.01, "silenced piece: {}", out[0][1500]);
        assert!((out[0][2500] - 2500.0).abs() < 0.01, "back after it: {}", out[0][2500]);
        assert!((out[0][3500] - 16500.0).abs() < 0.01, "the pasted piece plays its own source: {}", out[0][3500]);
        assert!(out[0][3001] < 3001.0 + (16001.0 - 3001.0) * 0.5, "it fades in, no jump");
        assert!((out[0][4100] - 4100.0).abs() < 0.01, "and the track carries on after it");
        assert!((out[0][5200] - 20200.0).abs() < 0.01, "a pasted piece wins over a silenced one: {}", out[0][5200]);
        assert!(out[0][5800].abs() < 0.01, "the rest stays silent: {}", out[0][5800]);
        // A piece on a track that doesn't exist is refused.
        let mut bad = e.arrangement().clone();
        bad.items[0].pieces = vec![Piece { stem: 5, start: 0, end: 10, src: None, muted: false }];
        assert!(bad.validate(e.song()).is_err());
    }

    #[test]
    fn a_cut_never_leaves_a_block_with_nothing_to_play() {
        let e = rig(None);
        let mut it = e.arrangement().items[0].clone();
        it.cut = (9000, 9000);
        assert_eq!(it.span(e.song()), (7999, 1));
        it.cut = (2000, 3000);
        assert_eq!(it.span(e.song()), (2000, 3000));
    }

    #[test]
    fn reordered_arrangement_plays_in_new_order() {
        let mut e = rig(Some(&["C", "A", "A"]));
        e.handle(Command::Play);
        let out = run(&mut e, 24000);
        assert_eq!(out[0][100], 16100.0);
        assert_eq!(out[0][8100], 100.0);
        assert_eq!(out[0][16100], 100.0, "repeated block starts over");
        // Fade around a cut: just before it is attenuated, never louder than the source.
        assert!(out[0][7998].abs() < 23998.0);
    }

    #[test]
    fn jump_on_next_bar_lands_on_the_downbeat() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 1500);
        e.handle(Command::Goto(2));
        assert_eq!(e.snapshot().pending, Some(2));
        let out = run(&mut e, 4000);
        // Absolute frames: 1500 + i. The next bar is at 4000.
        assert_eq!(out[0][3990 - 1500], 3990.0, "untouched until the fade");
        assert_eq!(out[0][4010 - 1500], 16010.0, "now playing C from its start");
        assert_eq!(e.snapshot().pending, None);
    }

    #[test]
    fn next_twice_skips_a_block() {
        let mut e = rig(None);
        e.handle(Command::SetQuantize(Quantize::SectionEnd));
        e.handle(Command::Play);
        run(&mut e, 100);
        e.handle(Command::Next);
        e.handle(Command::Next);
        assert_eq!(e.snapshot().pending, Some(2));
        let out = run(&mut e, 8000);
        assert_eq!(out[0][8000 - 100 + 20], 16020.0);
    }

    #[test]
    fn vamp_loops_the_current_block() {
        let mut e = rig(None);
        e.handle(Command::Play);
        e.handle(Command::ToggleVamp);
        let out = run(&mut e, 16100);
        assert_eq!(out[0][8020], 20.0);
        assert_eq!(out[0][16020], 20.0);
        e.handle(Command::ToggleVamp);
        let out = run(&mut e, 8000);
        // Vamp off: after this pass of A, B follows.
        assert!(out[0].iter().any(|&v| v >= 8000.0));
    }

    #[test]
    fn repeat_plays_the_block_again() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 2000);
        e.handle(Command::RepeatCurrent);
        let out = run(&mut e, 6100);
        assert_eq!(out[0][6000 + 50], 50.0);
    }

    #[test]
    fn per_block_stem_mute_fades_the_stem_out() {
        let mut e = rig(None);
        let mut arr = e.arrangement().clone();
        arr.items[1].muted_stems = vec![0];
        e.set_arrangement(arr).unwrap();
        e.handle(Command::Play);
        let out = run(&mut e, 16000);
        assert_eq!(out[0][7000], 7000.0);
        assert!(out[0][8200].abs() < 1e-3, "muted in block B");
        assert_eq!(out[0].len(), 16000);
    }

    #[test]
    fn routes_to_the_chosen_outputs() {
        let mut e = rig(None);
        e.handle(Command::SetStemRoute(0, Route::Pair(2)));
        e.handle(Command::Play);
        let out = run(&mut e, 500);
        assert_eq!(out[0][300], 0.0);
        assert_eq!(out[2][300], 300.0);
        assert_eq!(out[3][300], 300.0);
    }

    #[test]
    fn click_hits_every_beat_on_its_own_output() {
        let mut e = rig(None);
        e.handle(Command::SetStemMute(0, true));
        e.handle(Command::SetClick(true));
        e.handle(Command::SetClickRoute(Route::Mono(3)));
        e.handle(Command::Play);
        let out = run(&mut e, 2000);
        let peak = |a: usize, b: usize| out[3][a..b].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak(0, 50) > 0.1, "click on beat 1");
        assert_eq!(peak(600, 1000), 0.0, "silent between beats");
        assert!(peak(1000, 1050) > 0.1, "click on beat 2");
        assert_eq!(peak(0, 2000) > 0.0 && out[0][500] == 0.0, true);
    }

    #[test]
    fn count_in_is_one_bar_before_the_audio() {
        let mut e = rig(None);
        e.handle(Command::SetCountIn(true));
        e.handle(Command::Play);
        assert!(e.snapshot().counting_in);
        let out = run(&mut e, 4100);
        assert!(out[0][..4000].iter().all(|&v| v == 0.0));
        assert_eq!(out[0][4050], 50.0);
        assert!(out[2][..4000].iter().any(|&v| v != 0.0), "count-in click on the in-ears");
    }

    #[test]
    fn stop_fades_then_stop_again_returns_to_top() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 9000);
        e.handle(Command::Stop);
        let out = run(&mut e, 100);
        assert!(out[0][50] == 0.0);
        assert!(!e.is_playing());
        assert_eq!(e.snapshot().item, 1, "stop keeps the position");
        e.handle(Command::Stop);
        assert_eq!(e.snapshot().item, 0);
        assert_eq!(e.snapshot().frame_in_section, 0);
    }

    #[test]
    fn seek_moves_the_playhead_inside_a_block() {
        let mut e = rig(None);
        e.handle(Command::Seek(1, 2500)); // stopped: B at 2500
        assert_eq!((e.snapshot().item, e.snapshot().frame_in_section), (1, 2500));
        e.handle(Command::Play);
        let out = run(&mut e, 100);
        assert_eq!(out[0][50], 8000.0 + 2500.0 + 50.0, "plays from the seek point");
        e.handle(Command::Seek(2, 4000)); // playing: C at 4000, after a 5 ms fade
        let out = run(&mut e, 100);
        assert_eq!(out[0][50], 16000.0 + 4000.0 + 45.0);
    }

    /// The ramp stem as a guide: B's call is the last 2000 frames of A, C's the last 2000
    /// of B (the guide says the next section in the bar before it).
    fn guide_rig(arr: &[&str]) -> Engine {
        let mut e = rig(Some(arr));
        e.handle(Command::Stop);
        let mut song = e.song().clone();
        song.guide_stem = Some(0);
        song.calls = vec![None, Some((6000, 8000)), Some((14000, 16000))];
        let arrangement = Arrangement::from_names(&song, arr).unwrap();
        let audio = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let mut e = Engine::new(song, arrangement, vec![audio], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(false));
        e
    }

    #[test]
    fn guide_calls_the_section_that_actually_comes_next() {
        // A then C: the end of A must call C (source 14000..16000), not B.
        let mut e = guide_rig(&["A", "C"]);
        e.handle(Command::Play);
        let out = run(&mut e, 8100);
        assert_eq!(out[0][5000], 5000.0, "before the call: A as recorded");
        assert_eq!(out[0][7000], 15000.0, "C's call in the last stretch of A");
        // A then A (repeat): the end of A calls A, which has no call -> B's call silenced
        let mut e = guide_rig(&["A", "A"]);
        e.handle(Command::Play);
        let out = run(&mut e, 8100);
        assert_eq!(out[0][7000], 0.0, "B's call isn't heard when B isn't next");
        // A then B as recorded: unchanged
        let mut e = guide_rig(&["A", "B"]);
        e.handle(Command::Play);
        let out = run(&mut e, 8100);
        assert_eq!(out[0][7000], 7000.0);
        // C then C (duplicated): the end of the first C calls C again
        let mut e = guide_rig(&["B", "C", "C"]);
        e.handle(Command::Play);
        let out = run(&mut e, 24100);
        assert_eq!(out[0][8000 + 7000], 15000.0, "second C announced at the end of the first");
    }

    #[test]
    fn a_block_can_take_another_sections_call_or_none() {
        // A then C, with C played as the "intro": its block takes B's call (6000..8000),
        // so the end of A says B's call (the count), not C's name.
        let mut e = guide_rig(&["A", "C"]);
        let mut arr = e.arrangement().clone();
        arr.items[1].call = GuideCall::From(1);
        e.swap_arrangement(&mut arr, 0);
        e.handle(Command::Play);
        let out = run(&mut e, 8100);
        assert_eq!(out[0][5000], 5000.0, "before the call: A as recorded");
        assert_eq!(out[0][7000], 7000.0, "B's call before the C block");
        // No call: the end of A is silent on the guide (C's and B's calls both out).
        let mut e = guide_rig(&["A", "C"]);
        let mut arr = e.arrangement().clone();
        arr.items[1].call = GuideCall::Off;
        e.swap_arrangement(&mut arr, 0);
        e.handle(Command::Play);
        let out = run(&mut e, 8100);
        assert_eq!(out[0][7000], 0.0, "no call");
        assert_eq!(out[0][5000], 5000.0);
    }

    #[test]
    fn a_late_jump_says_the_name_of_where_it_goes() {
        // Playing A (calls: B 6000..8000, C 14000..16000). At frame 7000 the MD asks for C on
        // the next bar (8000): 1000 frames left, C's call takes 2000. The guide says C's
        // call from its start (the name) straight away, not the last half of it.
        let mut e = guide_rig(&["A", "B", "C"]);
        e.handle(Command::SetQuantize(Quantize::Bar));
        e.handle(Command::Play);
        let before = run(&mut e, 7000);
        assert_eq!(before[0][6500], 6500.0, "B's call while B is next");
        e.handle(Command::Goto(2));
        let out = run(&mut e, 1500);
        assert_eq!(out[0][100], 14100.0, "C's call from the start, 100 frames after asking");
        assert_eq!(out[0][900], 14900.0);
        // A jump asked for in good time still lines the call up to end on the downbeat.
        let mut e = guide_rig(&["A", "B", "C"]);
        e.handle(Command::SetQuantize(Quantize::SectionEnd));
        e.handle(Command::Play);
        run(&mut e, 3000);
        e.handle(Command::Goto(2));
        let out = run(&mut e, 5000);
        assert_eq!(out[0][4000], 15000.0, "frame 7000: C's call ends on the jump at 8000");
    }

    #[test]
    fn vamping_calls_the_same_section_again() {
        let mut e = guide_rig(&["B", "C"]);
        e.handle(Command::Play);
        e.handle(Command::ToggleVamp); // loop B
        let out = run(&mut e, 8000);
        // B has a call (6000..8000); the end of B now calls B again, not C
        assert_eq!(out[0][7000], 7000.0);
    }

    /// An engine for arrangement A, B, C with `edit` applied to its blocks.
    fn rig_with(edit: impl FnOnce(&mut Arrangement)) -> Engine {
        let e = rig(None);
        let song = e.song().clone();
        let mut arr = Arrangement::linear(&song);
        edit(&mut arr);
        let audio = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let mut e = Engine::new(song, arr, vec![audio], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(false));
        e
    }

    #[test]
    fn a_trimmed_clip_plays_only_inside_its_trim() {
        // Block B: the stem plays from 2000 to 6000 of the block, fading in over 1000.
        let mut e = rig_with(|a| a.items[1].trims.push(Trim { stem: 0, start: 2000, end: 6000, fade_in: 1000, fade_out: 0 }));
        e.handle(Command::Play);
        let out = run(&mut e, 24000);
        assert_eq!(out[0][7000], 7000.0, "A is untouched");
        assert_eq!(out[0][8000 + 1500], 0.0, "B before the trim is silent");
        let mid = out[0][8000 + 2500] / (8000.0 + 2500.0);
        assert!((mid - 0.5).abs() < 0.02, "halfway through the fade-in: {mid}");
        assert!((out[0][8000 + 4000] - 12000.0).abs() < 1.0, "fully in after the fade");
        assert_eq!(out[0][8000 + 6500], 0.0, "silent after the trim ends");
        assert!((out[0][16500] - 16500.0).abs() < 0.01, "C is untouched: {}", out[0][16500]);
    }

    #[test]
    fn a_block_fade_out_ends_the_song_early() {
        // The last block (C) fades out from 2000 over 4000 frames, then the song ends.
        let mut e = rig_with(|a| a.items[2].fade_out = Some((2000, 4000)));
        e.handle(Command::Play);
        assert_eq!(e.frames_left(), Some(16000 + 6000));
        let out = run(&mut e, 24000);
        assert_eq!(out[0][16000 + 1000], 17000.0, "before the fade");
        let half = out[0][16000 + 4000] / 20000.0;
        assert!((half - 0.5).abs() < 0.01, "halfway down: {half}");
        assert_eq!(out[0][16000 + 6000], 0.0);
        assert!(!e.is_playing() && e.snapshot().finished, "the song ends when the fade does");
    }

    #[test]
    fn a_faded_block_in_the_middle_moves_on_to_the_next() {
        let mut e = rig_with(|a| a.items[0].fade_out = Some((4000, 2000)));
        e.handle(Command::Play);
        let out = run(&mut e, 7000);
        assert!(out[0][5999] < 10.0, "A is faded out by 6000");
        // B starts at frame 6000 of the output, with the usual short fade-in.
        assert!((out[0][6000 + 100] - 8100.0).abs() < 1.0, "B follows straight after: {}", out[0][6100]);
    }

    #[test]
    fn fade_out_command_fades_the_song_and_stops() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 1000);
        e.handle(Command::FadeOut(2000));
        assert_eq!(e.frames_left(), None, "a fade-out is a stop, not the song ending");
        let out = run(&mut e, 3000);
        let half = out[0][1000] / 2000.0;
        assert!((half - 0.5).abs() < 0.01, "{half}");
        assert!(!e.is_playing());
    }

    #[test]
    fn play_after_starts_on_the_exact_frame() {
        let mut e = rig(None);
        e.handle(Command::SetCountIn(true)); // ignored: a segue never counts in
        e.handle(Command::PlayAfter(300));
        assert_eq!(e.frames_left(), Some(300 + 24000));
        let out = run(&mut e, 1000);
        assert_eq!(out[0][299], 0.0);
        assert!(out[0][300 + 100] == 100.0, "starts at frame 300 from the top: {}", out[0][400]);
        assert!(e.is_playing());
    }

    #[test]
    fn click_bars_and_jumps_follow_a_tempo_change() {
        // 60 BPM for two bars (1000 frames a beat), then 120 BPM (500 a beat).
        let mut e = rig(None);
        let mut song = e.song().clone();
        song.beat_frames = (0..=8).map(|k| k as f64 * 1000.0).chain((1..=32).map(|k| 8000.0 + k as f64 * 500.0)).collect();
        let arr = Arrangement::linear(&song);
        let audio = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        e = Engine::new(song, arr, vec![audio], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(true));
        e.handle(Command::SetClickRoute(Route::Mono(3)));
        e.handle(Command::Play);
        let out = run(&mut e, 12000);
        // A click is a sine starting at phase 0: its first non-zero sample is one after it starts.
        let on: Vec<usize> = (1..12000).filter(|&i| out[3][i - 1] == 0.0 && out[3][i] != 0.0).map(|i| i - 1).collect();
        assert_eq!(on, [0, 1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000, 8500, 9000, 9500, 10000, 10500, 11000, 11500], "the click speeds up at bar 3");
        let s = e.snapshot();
        assert_eq!((s.bar, s.beat), (5, 1), "frame 12000: two bars at 60, then two at 120");
        assert!((s.bpm - 120.0).abs() < 1e-9);
        // "Next bar" lands on the next downbeat at the new tempo: bar 6, at frame 14000.
        e.handle(Command::SetQuantize(Quantize::Bar));
        run(&mut e, 300);
        e.handle(Command::Next);
        assert_eq!(e.snapshot().frames_to_jump, Some(14000 - 12300));
        // B starts at 8000 and ends at 16000: (16000 - 12300) / 2000 frames a bar.
        assert!((e.snapshot().bars_left - 1.85).abs() < 1e-9, "{}", e.snapshot().bars_left);
    }

    #[test]
    fn peaks_follow_what_each_stem_sends_out() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 1000);
        assert!((e.peaks()[0] - 999.0).abs() < 1.0, "the ramp's loudest sample this block: {}", e.peaks()[0]);
        e.handle(Command::SetStemGain(0, 0.5));
        run(&mut e, 1000);
        assert!((e.peaks()[0] - 999.5).abs() < 1.0, "half level: {}", e.peaks()[0]);
        e.handle(Command::SetStemMute(0, true));
        run(&mut e, 2000);
        assert_eq!(e.peaks()[0], 0.0, "muted: nothing out");
    }

    #[test]
    fn frames_left_follows_jumps_and_vamps() {
        let mut e = rig(None);
        e.handle(Command::Play);
        run(&mut e, 1000);
        assert_eq!(e.frames_left(), Some(23000));
        e.handle(Command::SetQuantize(Quantize::SectionEnd));
        e.handle(Command::Goto(0)); // A again after A: one more block
        assert_eq!(e.frames_left(), Some(7000 + 24000));
        e.handle(Command::ToggleVamp);
        assert_eq!(e.frames_left(), None);
    }

    #[test]
    fn arrangement_cannot_be_rebuilt_while_playing() {
        let mut e = rig(None);
        e.handle(Command::Play);
        let arr = e.arrangement().clone();
        assert!(e.set_arrangement(arr).is_err());
    }

    #[test]
    fn live_swap_keeps_the_current_block_playing_and_uses_the_new_order() {
        let mut e = rig(None); // A B C
        e.handle(Command::Play);
        run(&mut e, 3000); // in A
        let song = e.song().clone();
        let mut new = Arrangement::from_names(&song, &["C", "A", "C"]).unwrap();
        e.swap_arrangement(&mut new, 1); // A is now block 2
        assert_eq!(new.items.len(), 3, "old arrangement handed back to be freed");
        assert_eq!(e.snapshot().item, 1);
        let out = run(&mut e, 5100);
        assert_eq!(out[0][1000], 4000.0, "A keeps playing where it was");
        assert_eq!(out[0][5050], 16050.0, "then the new next block (C)");
    }

    /// A two-stem rig: stem 0 "Ramp" (value = frame index) on output 0, stem 1
    /// "Click Track" (always 1.0) on output 1.
    fn rig_with_click() -> Engine {
        let song = Song {
            name: "Test".into(),
            sample_rate: SR,
            bpm: 60.0,
            beats_per_bar: 4,
            offset: 0,
            length: 24000,
            sections: vec![
                Section { name: "A".into(), start: 0, end: 8000 },
                Section { name: "B".into(), start: 8000, end: 16000 },
                Section { name: "C".into(), start: 16000, end: 24000 },
            ],
            stems: vec![
                StemInfo { name: "Ramp".into(), route: Route::Mono(0), gain: 1.0, muted: false },
                StemInfo { name: "Click Track".into(), route: Route::Mono(1), gain: 1.0, muted: false },
            ],
            guide_stem: None,
            calls: vec![],
            beat_frames: vec![],
            bar_shifts: vec![],
        };
        let arr = Arrangement::linear(&song);
        let ramp = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let click = StemAudio::mono(vec![1.0; 24000]);
        let mut e = Engine::new(song, arr, vec![ramp, click], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(false));
        e
    }

    #[test]
    fn fade_out_now_fades_the_tracks_and_keeps_the_click() {
        let mut e = rig_with_click();
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf); // frames 0..999 (past the start fade-in)
        e.handle(Command::FadeTracks(1000));
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf); // frames 1000..1999: the fade
        // Halfway through the fade the ramp is at half level; the click is untouched.
        let half = buf[500 * CH];
        assert!((half - 1500.0 * 0.5).abs() < 2.0, "ramp at half level, got {half}");
        assert_eq!(buf[500 * CH + 1], 1.0);
        assert!(e.snapshot().tracks_out);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf); // frames 2000..2999: faded
        assert!(buf.iter().step_by(CH).all(|v| *v == 0.0), "the tracks are silent");
        assert!(buf.iter().skip(1).step_by(CH).all(|v| *v == 1.0), "the click carries on");
        assert!(e.snapshot().playing, "still playing until you stop");
        // Stop, then play again: everything is back.
        e.handle(Command::Stop);
        let mut buf = vec![0.0f32; 100 * CH];
        e.process(&mut buf);
        assert!(!e.snapshot().playing);
        assert!(!e.snapshot().tracks_out);
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 500 * CH];
        e.process(&mut buf);
        assert!(buf[400 * CH] > 0.0, "tracks back after play");
    }

    /// Two stems: "Keys" (a 250 Hz tone at SR 1000, period 4 frames: 0, 1, 0, -1) on
    /// output 0, and "Drums" (value = frame index) on output 1. Sections A, B, C of 8000.
    fn rig_roles(arr: &[&str]) -> Engine {
        let song = Song {
            name: "Roles".into(),
            sample_rate: SR,
            bpm: 60.0,
            beats_per_bar: 4,
            offset: 0,
            length: 24000,
            sections: vec![
                Section { name: "A".into(), start: 0, end: 8000 },
                Section { name: "B".into(), start: 8000, end: 16000 },
                Section { name: "C".into(), start: 16000, end: 24000 },
            ],
            stems: vec![
                StemInfo { name: "Keys".into(), route: Route::Mono(0), gain: 1.0, muted: false },
                StemInfo { name: "Drums".into(), route: Route::Mono(1), gain: 1.0, muted: false },
            ],
            guide_stem: None,
            calls: vec![],
            beat_frames: vec![],
            bar_shifts: vec![],
        };
        let a = Arrangement::from_names(&song, arr).unwrap();
        let tone = StemAudio::mono((0..24000).map(|i| [0.0, 1.0, 0.0, -1.0][i % 4]).collect());
        let ramp = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let mut e = Engine::new(song, a, vec![tone, ramp], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(false));
        e
    }

    fn tone(i: u64) -> f32 {
        [0.0, 1.0, 0.0, -1.0][(i % 4) as usize]
    }

    #[test]
    fn at_a_jump_sustained_parts_ring_out_and_rhythm_cuts_clean() {
        // A then C: B is skipped.
        let tail = 300u64;
        let mut e = rig_roles(&["A", "C"]);
        e.handle(Command::SetJoinTail(tail));
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 8000 * CH];
        e.process(&mut buf);
        // Before the jump: the keys play on at full level (they ring through it), the drums
        // fade over the last 5 frames so the cut doesn't click.
        assert_eq!(buf[7997 * CH], tone(7997));
        assert!((buf[7999 * CH + 1] - 7999.0 / 5.0).abs() < 1.0, "drums fading: {}", buf[7999 * CH + 1]);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        // After the jump (past the 5-frame fade-in): drums are exactly C, no ring-out.
        for k in [10u64, 100, 250, 600] {
            assert_eq!(buf[k as usize * CH + 1], (16000 + k) as f32, "drums at {k}");
        }
        // Keys are C's tone plus B's opening ringing on (high-passed), then just C.
        let extra: f32 = (10..250).map(|k| (buf[k * CH] - tone(16000 + k as u64)).abs()).sum();
        assert!(extra > 20.0, "the keys ring on: {extra}");
        for k in [tail + 1, 600] {
            assert!((buf[k as usize * CH] - tone(16000 + k)).abs() < 1e-6, "only C after the ring-out ({k})");
        }
        // No ring-out set: the old straight cut for everything.
        let mut e = rig_roles(&["A", "C"]);
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 8100 * CH];
        e.process(&mut buf);
        assert_eq!(buf[8050 * CH + 1], 16050.0);
        assert_eq!(buf[8050 * CH], tone(16050));
    }

    #[test]
    fn a_medley_exit_rings_the_sustained_parts_after_the_song_ends() {
        let mut e = rig_roles(&["A", "B", "C"]);
        e.handle(Command::SetEndAfter(Some(0)));
        e.handle(Command::SetExitRing(400));
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 8200 * CH];
        e.process(&mut buf);
        assert!(!e.snapshot().playing, "the song itself has ended");
        // The drums stop on the line (5-frame fade before it), nothing after.
        assert!((buf[7999 * CH + 1] - 7999.0 / 5.0).abs() < 1.0);
        assert!(buf[8000 * CH + 1..].iter().step_by(CH).all(|v| *v == 0.0), "drums silent after the end");
        // The keys carry on into what came next (B's tone), fading.
        let ring: f32 = (8010..8200).map(|k| buf[k * CH].abs()).sum();
        assert!(ring > 20.0, "keys ring on: {ring}");
        assert!(e.is_sounding());
        let mut buf = vec![0.0f32; 400 * CH];
        e.process(&mut buf);
        assert!(!e.is_sounding(), "quiet once the ring-out is done");
        assert!(buf[300 * CH..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn a_tempo_glide_entry_plays_then_hands_back_on_the_exact_frame() {
        // Entry for block 1 (B): 2000 output frames covering 1500 frames of B (faster at
        // first), as pre-rendered audio of value -5; then B carries on from frame 1500.
        let mut e = rig(None);
        e.set_prelude(crate::model::Prelude {
            item: 1,
            stems: vec![StemAudio::mono(vec![-5.0; 3000])],
            map: vec![(0, 0), (1000, 900), (2000, 1500)],
        });
        e.handle(Command::Locate(1));
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 500 * CH];
        e.process(&mut buf);
        assert_eq!(buf[100 * CH], -5.0, "the entry's own audio");
        // Halfway through the first key frame span: 0.9 source frames per output frame.
        assert_eq!(e.snapshot().frame_in_section, 450);
        let mut buf = vec![0.0f32; 1500 * CH];
        e.process(&mut buf); // output frames 500..1999: ends with a 1024-frame crossfade
        assert!(buf[1499 * CH] > 8000.0 + 1400.0 && buf[1499 * CH] < 8000.0 + 1500.0, "nearly all B by the end: {}", buf[1499 * CH]);
        assert_eq!(e.snapshot().frame_in_section, 1500, "hands back on the exact frame");
        let mut buf = vec![0.0f32; 100 * CH];
        e.process(&mut buf);
        assert_eq!(buf[10 * CH], 8000.0 + 1510.0, "then B itself");
        // An entry that doesn't fit the song is ignored.
        let mut e = rig(None);
        e.set_prelude(crate::model::Prelude { item: 1, stems: vec![], map: vec![(0, 0), (10, 10)] });
        e.handle(Command::Locate(1));
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 100 * CH];
        e.process(&mut buf);
        assert_eq!(buf[50 * CH], 8050.0);
    }

    #[test]
    fn a_medley_leaves_after_its_exit_block() {
        let mut e = rig(None); // A B C, 8000 frames each
        e.handle(Command::SetEndAfter(Some(1)));
        e.handle(Command::Play);
        assert_eq!(e.frames_left(), Some(16000), "A and B, then out");
        let mut buf = vec![0.0f32; 15990 * CH];
        e.process(&mut buf);
        assert_eq!(buf[12000 * CH], 12000.0, "B plays");
        let mut buf = vec![0.0f32; 100 * CH];
        e.process(&mut buf);
        assert!(!e.snapshot().playing && e.snapshot().finished, "ended after B");
        assert_eq!(buf[50 * CH], 0.0, "C never plays");
        // Jumping past the exit plays on to the real end.
        let mut e = rig(None);
        e.handle(Command::SetEndAfter(Some(0)));
        e.handle(Command::SetQuantize(Quantize::Now));
        e.handle(Command::Play);
        e.handle(Command::Goto(2));
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        assert_eq!(e.snapshot().item, 2);
        assert!(e.frames_left().unwrap() <= 8000);
        // Bar lines: at frame 1000 of a 4000-frame bar, 3000 to go.
        let mut e = rig(None);
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        assert_eq!(e.frames_to_bar(), Some(3000));
    }

    #[test]
    fn a_scheduled_fade_starts_exactly_where_asked() {
        let mut e = rig(None);
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        e.handle(Command::FadeOutAt(300, 400)); // full until frame 1300, silent at 1700
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        assert_eq!(buf[299 * CH], 1299.0, "full level up to the start");
        assert!((buf[500 * CH] - 1500.0 * 0.5).abs() < 3.0, "halfway down: {}", buf[500 * CH]);
        assert!(!e.snapshot().playing, "stopped once faded");
    }

    #[test]
    fn settle_eases_the_music_down_but_never_the_click() {
        let mut e = rig_with_click(); // A B C, 24000 frames; ramp on 0, click stem (1.0) on 1
        e.handle(Command::SetSettle(4000, 0.25));
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 24000 * CH];
        e.process(&mut buf);
        assert_eq!(buf[19000 * CH], 19000.0, "full level before the last 4000 frames");
        let mid = buf[22000 * CH] / 22000.0;
        assert!((mid - 0.625).abs() < 0.01, "halfway down the smoothstep: {mid}");
        assert!((buf[23990 * CH] / 23990.0 - 0.25).abs() < 0.01, "down to the settle level at the end");
        assert!(buf.iter().skip(1).step_by(CH).take(24000).skip(10).all(|v| *v == 1.0), "the click never moves (after the 5-frame start)");
    }

    #[test]
    fn a_ring_out_cut_stops_rhythm_on_the_frame_and_rings_the_keys() {
        let mut e = rig_roles(&["A", "B", "C"]);
        e.handle(Command::Play);
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        e.handle(Command::RingOutAt(500, 300)); // at frame 1500
        let mut buf = vec![0.0f32; 1000 * CH];
        e.process(&mut buf);
        assert_eq!(buf[400 * CH + 1], 1400.0, "drums up to the line");
        assert!(buf[500 * CH + 1..].iter().step_by(CH).all(|v| *v == 0.0), "drums stop on the line");
        let ring: f32 = (510..700).map(|k| buf[k * CH].abs()).sum();
        assert!(ring > 20.0, "keys ring on: {ring}");
        assert!(!e.snapshot().playing, "the song has stopped");
        assert!(!e.is_sounding(), "and the 300-frame ring-out is over by the end of this buffer");
        assert!(buf[810 * CH..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn roles_come_from_track_names() {
        use crate::model::{stem_role, Role::*};
        for (n, r) in [("Click Track", Click), ("Guide", Guide), ("BGVS", Vocal), ("Lead Vox", Vocal), ("Drums (Live)", Rhythm), ("Perc (Live)", Rhythm),
            ("Loop", Rhythm), ("Bass", Rhythm), ("Synth Bass", Rhythm), ("AG", Rhythm), ("Keys 1", Sustain), ("Pad", Sustain), ("EG 2", Sustain), ("Strings", Sustain), ("Organ", Sustain), ("FX", Sustain), ("Piano", Sustain)] {
            assert_eq!(stem_role(n), r, "{n}");
        }
    }

    #[test]
    fn a_shorter_arrangement_mid_song_forgets_a_medley_exit_past_its_end() {
        // Leave after block 3 (C), then the arrangement is edited down to A, B while playing:
        // the exit can't point past the end (that read past the arrangement and crashed).
        let mut e = rig(Some(&["A", "B", "C"]));
        e.handle(Command::SetEndAfter(Some(2)));
        e.handle(Command::Play);
        let _ = run(&mut e, 1000);
        let mut short = Arrangement::from_names(e.song(), &["A", "B"]).unwrap();
        e.swap_arrangement(&mut short, 0);
        assert!(e.frames_left().is_some_and(|f| f > 0 && f <= 16000));
        let _ = run(&mut e, 20000);
    }

    #[test]
    fn after_bars_of_another_meter_the_bar_lines_follow_the_section() {
        // 60 BPM at SR 1000, 4/4. Section C starts 2 beats off the regular grid (after a
        // 2/4 bar): its bar lines are at 16000 + 4000k, not on the song's grid (16000 is
        // grid beat 16, but say the bars there start at beat 18 = frame 18000).
        let e0 = rig(None);
        let mut song = e0.song().clone();
        song.sections[2].start = 18000;
        song.sections[1].end = 18000;
        song.bar_shifts = vec![0.0, 0.0, 2.0];
        let arr = Arrangement::linear(&song);
        let audio = StemAudio::mono((0..24000).map(|i| i as f32).collect());
        let mut e = Engine::new(song, arr, vec![audio], CH).unwrap();
        e.handle(Command::SetCountIn(false));
        e.handle(Command::SetClick(true));
        e.handle(Command::SetClickRoute(Route::Mono(1)));
        e.handle(Command::Locate(2));
        e.handle(Command::Play);
        let _ = run(&mut e, 500);
        let s = e.snapshot();
        assert_eq!((s.bar, s.beat), (5, 1), "C begins its own bar 5");
        assert_eq!(e.frames_to_bar(), Some(3500), "the next bar line is 22000, not 20000");
        let (beat, _) = e.bar_phase().unwrap();
        assert!((beat - 0.5).abs() < 0.01, "{beat}");
        // The accent (the higher 1760 Hz click) is at 22000; 20000 is an ordinary beat.
        let out = run(&mut e, 3600);
        let zc = |from: usize| out[1][from..from + 40].windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!(zc(3500 - 1) > zc(1500 - 1), "accent on the section's bar line");
    }

    #[test]
    fn the_click_track_is_turned_up_or_down_by_where_each_click_falls() {
        // 60 BPM at SR 1000: beats every 1000 frames, 8ths at +500, 16ths at +250. The click
        // track is a constant 1.0 on output 1, so every frame shows the level it got.
        let mut e = rig_with_click();
        e.handle(Command::SetClickMix(ClickMix { accent: 1.0, beat: 0.5, eighth: 0.0, sixteenth: 0.25, half: false }));
        e.handle(Command::Play);
        let out = run(&mut e, 8000);
        let at = |f: usize| out[1][f];
        assert!((at(100) - 1.0).abs() < 0.02, "beat 1: accent {}", at(100));
        assert!((at(1100) - 0.5).abs() < 0.02, "beat 2: {}", at(1100));
        assert!(at(1600).abs() < 0.02, "the 8th after beat 2 is off: {}", at(1600));
        assert!((at(1300) - 0.25).abs() < 0.02, "a 16th: {}", at(1300));
        assert!((at(995) - 0.5).abs() < 0.02, "a click's window opens just before its beat: {}", at(995));
        assert!((at(4100) - 1.0).abs() < 0.02, "bar 2's downbeat: {}", at(4100));
    }

    #[test]
    fn half_time_keeps_beats_one_and_three() {
        let mut e = rig_with_click();
        e.handle(Command::SetClickMix(ClickMix { half: true, ..ClickMix::default() }));
        e.handle(Command::Play);
        let out = run(&mut e, 4000);
        assert!(out[1][100] > 0.9 && out[1][2100] > 0.9, "1 and 3 stay");
        assert!(out[1][1100] < 0.02 && out[1][3100] < 0.02, "2 and 4 go");
    }

    #[test]
    fn the_built_in_click_follows_the_click_mix() {
        // Built-in click in 8ths with the 8ths off: only the four beats sound.
        let mut e = rig(None);
        e.handle(Command::SetStemMute(0, true));
        e.handle(Command::SetClick(true));
        e.handle(Command::SetClickRoute(Route::Mono(1)));
        e.handle(Command::SetClickDiv(2));
        e.handle(Command::SetClickMix(ClickMix { eighth: 0.0, ..ClickMix::default() }));
        e.handle(Command::Play);
        let out = run(&mut e, 4000);
        let ch1 = &out[1];
        let mut onsets = vec![];
        let mut quiet = 1000;
        for (i, v) in ch1.iter().enumerate() {
            if v.abs() > 0.01 && quiet > 20 {
                onsets.push(i);
            }
            quiet = if v.abs() > 0.001 { 0 } else { quiet + 1 };
        }
        assert_eq!(onsets.len(), 4, "{onsets:?}");
    }

    #[test]
    fn a_modulated_block_plays_its_key_with_the_lift_before_it() {
        // A, then B up 2 with a 1000-frame lift, then C back home. The +2 layer is the ramp
        // made negative, so every frame shows which key it came from.
        let mut e = rig_with(|a| {
            a.items[1].semis = 2;
            a.items[1].lift = 1000;
        });
        let up: Vec<f32> = (0..24000).map(|i| -(i as f32)).collect();
        e.set_layers(vec![KeyLayer { semis: 2, start: 0, stems: vec![Some(StemAudio::mono(up))] }]);
        e.handle(Command::Play);
        let out = run(&mut e, 24000);
        assert_eq!(out[0][6500], 6500.0, "A in the song's key");
        assert_eq!(out[0][7500], -7500.0, "the lift: A's last 1000 frames already up");
        assert_eq!(out[0][12000], -12000.0, "B up");
        assert_eq!(out[0][17000], 17000.0, "C back in the song's key");
    }

    #[test]
    fn a_stem_that_keeps_its_pitch_plays_as_recorded_in_a_modulated_block() {
        let mut e = rig_with(|a| a.items[1].semis = 1);
        e.set_layers(vec![KeyLayer { semis: 1, start: 8000, stems: vec![None] }]);
        e.handle(Command::Play);
        let out = run(&mut e, 12000);
        assert_eq!(out[0][10000], 10000.0);
        assert_eq!(e.snapshot().semis, 1, "the screen is told the key changed");
    }

    #[test]
    fn a_drummer_locked_to_the_song_hits_on_its_bars() {
        // 60 BPM at SR 1000, 4/4: bars every 4000 frames. Start the drummer 1500 frames in;
        // its first hit is the song's next bar (4000), and the one after is on 8000.
        use crate::drummer::{DrumCmd, Drummer, Hit, Kit, Piece};
        let mut e = rig(None);
        e.handle(Command::Play);
        let mut d = Drummer::new(SR);
        let click: Vec<f32> = (0..40).flat_map(|i| { let x = if i < 2 { 0.9 } else { 0.0 }; [x, x] }).collect();
        let pieces = (0..16).map(|_| Piece { hits: vec![Hit { data: click.clone().into(), rms: 0.5 }] }).collect();
        d.set_kit(Box::new(Kit { pieces }));
        d.handle(DrumCmd::Intensity(0.9));
        let mut drum = vec![];
        let mut synced = false;
        for b in 0..90 {
            if b == 15 && !synced {
                d.handle(DrumCmd::StartSynced);
                synced = true;
            }
            // Where the song is at the start of this block, then both play the block.
            if let Some((beat, bpm)) = e.bar_phase() {
                d.follow(beat, bpm);
            }
            let mut buf = vec![0.0f32; 100 * CH];
            e.process(&mut buf);
            let mut db = vec![0.0f32; 100 * 2];
            d.process(&mut db, 2);
            drum.extend(db.iter().step_by(2).copied());
        }
        let first = drum.iter().position(|v| v.abs() > 0.1).unwrap();
        assert!((first as i64 - 4000).abs() <= 8, "first hit {first}");
        assert!(drum[7990..8010].iter().any(|v| v.abs() > 0.1), "on the next bar too");
    }

    #[test]
    fn the_click_can_play_eighths_triplets_and_sixteenths() {
        // 60 BPM at SR 1000: a beat every 1000 frames. Count click onsets in 4 beats.
        for (div, want) in [(1u8, 4usize), (2, 8), (3, 12), (4, 16)] {
            let mut e = rig(None);
            e.handle(Command::SetStemMute(0, true));
            e.handle(Command::SetClick(true));
            e.handle(Command::SetClickRoute(Route::Mono(1)));
            e.handle(Command::SetClickDiv(div));
            e.handle(Command::Play);
            let mut buf = vec![0.0f32; 4000 * CH];
            e.process(&mut buf);
            let ch1: Vec<f32> = buf.iter().skip(1).step_by(CH).copied().collect();
            let mut onsets = vec![];
            let mut quiet = 1000;
            for (i, v) in ch1.iter().enumerate() {
                if v.abs() > 0.01 && quiet > 20 {
                    onsets.push(i);
                }
                quiet = if v.abs() > 0.001 { 0 } else { quiet + 1 };
            }
            assert_eq!(onsets.len(), want, "div {div}: {onsets:?}");
            if div == 2 {
                assert!((onsets[1] as i64 - 500).abs() <= 2, "the eighth lands halfway: {}", onsets[1]);
                let peak = |a: usize| ch1[a..a + 40].iter().fold(0f32, |m, v| m.max(v.abs()));
                assert!(peak(onsets[1]) < peak(onsets[2]) * 0.7, "in-between clicks are softer");
            }
        }
    }
}
