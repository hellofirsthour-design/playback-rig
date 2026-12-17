//! Reads a MultiTracks-style song folder to set it up automatically:
//! - tempo and first downbeat from the Click stem (onset grid fit, accent = downbeat),
//! - section markers from the Guide stem: find each spoken cue, recognise it with an
//!   offline Whisper model, and place the marker on the downbeat after the cue.

use crate::songfile::Marker;
use rig_engine::StemAudio;
use std::path::Path;

pub fn to_mono(a: &StemAudio) -> Vec<f32> {
    (0..a.frames()).map(|i| { let (l, r) = a.frame(i); (l + r) * 0.5 }).collect()
}

/* ---------------- tempo from the click ---------------- */

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tempo {
    pub bpm: f64,
    /// Time of the first downbeat, in seconds.
    pub offset: f64,
}

struct Onset {
    t: f64,
    amp: f32,
    zcr: f32,
}

fn onsets(x: &[f32], sr: u32) -> Vec<Onset> {
    let hop = (sr as usize / 200).max(1); // 5 ms
    let env: Vec<f32> = x.chunks(hop).map(|c| c.iter().fold(0.0f32, |m, v| m.max(v.abs()))).collect();
    let peak = env.iter().cloned().fold(0.0f32, f32::max);
    if peak < 1e-4 {
        return vec![];
    }
    let thr = peak * 0.3;
    let refractory = (0.1 * 200.0) as usize; // 100 ms in hops
    let mut out = vec![];
    let mut last: Option<usize> = None;
    // Before the file starts counts as silence: a click right at sample 0 (as in
    // MultiTracks stems) is a click, not something to skip.
    for i in 0..env.len() {
        let prev = if i == 0 { 0.0 } else { env[i - 1] };
        if env[i] >= thr && prev < thr * 0.6 && last.map_or(true, |l| i - l > refractory) {
            last = Some(i);
            // refine to the first sample over the threshold
            let s0 = i * hop;
            let s1 = ((i + 1) * hop).min(x.len());
            let first = (s0..s1).find(|&s| x[s].abs() >= thr).unwrap_or(s0);
            let w = &x[first..(first + sr as usize / 50).min(x.len())]; // 20 ms
            let amp = w.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let zc = w.windows(2).filter(|p| (p[0] >= 0.0) != (p[1] >= 0.0)).count() as f32 / w.len().max(1) as f32;
            out.push(Onset { t: first as f64 / sr as f64, amp, zcr: zc });
        }
    }
    out
}

pub fn tempo_from_click(x: &[f32], sr: u32, bpb: u32) -> Option<Tempo> {
    let on = onsets(x, sr);
    if on.len() < 8 {
        return None;
    }
    let mut iv: Vec<f64> = on.windows(2).map(|w| w[1].t - w[0].t).filter(|d| (0.2..=2.0).contains(d)).collect();
    if iv.len() < 6 {
        return None;
    }
    iv.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut period = iv[iv.len() / 2];
    // Beat index of each onset, walking forward so gaps in the click don't drift.
    let mut k = vec![0i64; on.len()];
    for i in 1..on.len() {
        k[i] = k[i - 1] + ((on[i].t - on[i - 1].t) / period).round().max(1.0) as i64;
    }
    // Least-squares fit t = t0 + k * period.
    let n = on.len() as f64;
    let (sk, st) = (k.iter().map(|&v| v as f64).sum::<f64>(), on.iter().map(|o| o.t).sum::<f64>());
    let skk: f64 = k.iter().map(|&v| (v * v) as f64).sum();
    let skt: f64 = k.iter().zip(&on).map(|(&v, o)| v as f64 * o.t).sum();
    let den = n * skk - sk * sk;
    if den.abs() < 1e-9 {
        return None;
    }
    period = (n * skt - sk * st) / den;
    let t0 = (st - period * sk) / n;
    let mut bpm = 60.0 / period;
    if (bpm - bpm.round()).abs() < 0.08 {
        bpm = bpm.round();
    } else {
        bpm = (bpm * 10.0).round() / 10.0;
    }
    // Downbeat: the beat position in the bar whose clicks are louder or higher.
    let bpb = bpb.max(1) as i64;
    let mut amp = vec![(0.0f64, 0u32); bpb as usize];
    let mut zcr = vec![0.0f64; bpb as usize];
    for (o, &kk) in on.iter().zip(&k) {
        let p = kk.rem_euclid(bpb) as usize;
        amp[p].0 += o.amp as f64;
        amp[p].1 += 1;
        zcr[p] += o.zcr as f64;
    }
    let mean = |v: f64, c: u32| if c == 0 { 0.0 } else { v / c as f64 };
    let am: Vec<f64> = (0..bpb as usize).map(|p| mean(amp[p].0, amp[p].1)).collect();
    let zm: Vec<f64> = (0..bpb as usize).map(|p| mean(zcr[p], amp[p].1)).collect();
    let pick = |v: &[f64]| -> Option<usize> {
        let (i, &best) = v.iter().enumerate().max_by(|a, b| a.1.partial_cmp(b.1).unwrap())?;
        let rest: Vec<f64> = v.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, &x)| x).collect();
        let other = rest.iter().cloned().fold(0.0, f64::max);
        (best > other * 1.08).then_some(i)
    };
    let phase = pick(&am).or_else(|| pick(&zm)).unwrap_or(0) as f64;
    let beat = 60.0 / bpm;
    let mut offset = t0 + phase * period;
    let bar = beat * bpb as f64;
    while offset - bar >= -0.001 {
        offset -= bar;
    }
    Some(Tempo { bpm, offset: offset.max(0.0) })
}

/* ---------------- spoken cues on the guide ---------------- */

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
}

/// Finds bursts of speech on a guide track (which is silent between cues).
pub fn find_cues(x: &[f32], sr: u32) -> Vec<Cue> {
    let hop = (sr as usize / 100).max(1); // 10 ms
    let rms: Vec<f32> = x.chunks(hop).map(|c| (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32).sqrt()).collect();
    let mut sorted = rms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p99 = sorted.get(sorted.len() * 99 / 100).copied().unwrap_or(0.0);
    let thr = (p99 * 0.12).max(0.004);
    let mut cues: Vec<Cue> = vec![];
    let mut start: Option<usize> = None;
    let mut quiet = 0usize;
    let gap = 30; // 300 ms of silence ends a cue
    for (i, &v) in rms.iter().enumerate() {
        if v >= thr {
            if start.is_none() {
                start = Some(i);
            }
            quiet = 0;
        } else if let Some(s) = start {
            quiet += 1;
            if quiet >= gap {
                cues.push(Cue { start: s as f64 / 100.0, end: (i - quiet + 1) as f64 / 100.0 });
                start = None;
                quiet = 0;
            }
        }
    }
    if let Some(s) = start {
        cues.push(Cue { start: s as f64 / 100.0, end: (rms.len() - quiet) as f64 / 100.0 });
    }
    cues.retain(|c| c.end - c.start >= 0.12);
    cues
}

/// Turns what the guide said into a section name, or None for counts and
/// performance cues ("1 2 3 4", "all in", "hits").
pub fn label_for(text: &str) -> Option<String> {
    let norm: String = text.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' }).collect();
    let words: Vec<String> = norm
        .split_whitespace()
        .map(|w| match w {
            "one" | "first" => "1",
            "two" | "to" | "too" | "second" => "2",
            "three" | "third" => "3",
            "four" | "for" | "fourth" => "4",
            "five" => "5",
            "six" => "6",
            other => other,
        }
        .to_string())
        .collect();
    let joined = format!(" {} ", words.join(" "));
    const KINDS: [(&[&str], &str); 22] = [
        (&[" pre chorus ", " prechorus ", " pre course ", " pre corus "], "Pre-Chorus"),
        (&[" post chorus ", " postchorus "], "Post-Chorus"),
        (&[" chorus ", " course ", " corus ", " choruses "], "Chorus"),
        (&[" verse ", " verses ", " vers "], "Verse"),
        (&[" bridge ", " bridges "], "Bridge"),
        (&[" intro ", " introduction "], "Intro"),
        (&[" outro ", " out row ", " outra "], "Outro"),
        (&[" instrumental "], "Instrumental"),
        (&[" interlude "], "Interlude"),
        (&[" turnaround ", " turn around "], "Turnaround"),
        (&[" refrain "], "Refrain"),
        (&[" breakdown ", " break down "], "Breakdown"),
        (&[" build ", " builds "], "Build"),
        (&[" tag ", " tags "], "Tag"),
        (&[" vamp ", " vamps "], "Vamp"),
        (&[" ending ", " end "], "Ending"),
        (&[" solo "], "Solo"),
        (&[" rap "], "Rap"),
        (&[" hook "], "Hook"),
        (&[" exhortation "], "Exhortation"),
        (&[" a cappella ", " acapella ", " a capella "], "A Cappella"),
        (&[" channel "], "Channel"),
    ];
    let (pos, name) = KINDS
        .iter()
        .find_map(|(keys, name)| keys.iter().find_map(|k| joined.find(k).map(|p| (p + k.len() - 1, *name))))?;
    let num = joined[pos..].split_whitespace().next().filter(|w| w.len() <= 2 && w.chars().all(|c| c.is_ascii_digit()));
    Some(match num {
        Some(n) => format!("{name} {n}"),
        None => name.to_string(),
    })
}

/// Cues for the band and MD ("Build", "Drums in", "All in", "Hits"), not parts of the
/// song's form, so never section markers.
pub fn is_band_cue(name: &str) -> bool {
    let n: String = name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphabetic() { c } else { ' ' }).collect();
    let n = n.split_whitespace().collect::<Vec<_>>().join(" ");
    let cues = [
        "build", "builds", "build up", "buildup", "drums in", "drums out", "all in", "band in", "kick in", "hits", "hit", "hold",
        "stop", "stops", "swell", "crash", "big", "quiet", "down", "break", "acapella", "a cappella", "last time", "one more time",
    ];
    cues.contains(&n.as_str()) || n.starts_with("build ") || n.ends_with(" in") && !n.contains("intro")
}

/// One burst of speech on the guide and what it said.
#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Section name, if the words name a section.
    pub label: Option<String>,
}

/// A count ("1, 2, 3, 4", "and") rather than a cue. Unreadable short bursts count too.
pub fn is_count(h: &Heard) -> bool {
    let norm: String = h.text.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' }).collect();
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return h.end - h.start < 0.7;
    }
    words.iter().all(|w| matches!(*w, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "one" | "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "to" | "too" | "for" | "free" | "and"))
}

/// Places a marker for each section cue. MultiTracks guides usually say the section
/// name and then count the next bar in ("Verse... 1, 2, 3, 4"): the section starts on
/// the downbeat after the count. With no count after it, the section starts on the
/// downbeat after the cue.
pub fn place_markers(heard: &[Heard], tempo: Tempo, bpb: u32) -> Vec<Marker> {
    let beat = 60.0 / tempo.bpm;
    let bar = beat * bpb.max(1) as f64;
    let mut out: Vec<Marker> = vec![];
    for (i, h) in heard.iter().enumerate() {
        let Some(name) = &h.label else { continue };
        if is_band_cue(name) {
            continue;
        }
        let mut end = h.end;
        let mut counted = false;
        for f in &heard[i + 1..] {
            if f.label.is_some() || f.start > h.end + 1.6 * bar || !is_count(f) {
                break;
            }
            end = f.end;
            counted = true;
        }
        // A breakdown is a section only when it's counted in like one.
        if name.starts_with("Breakdown") && !counted {
            continue;
        }
        let b = ((end - 0.35 * beat - tempo.offset) / bar).ceil().max(0.0) as u32 + 1;
        if out.last().map_or(false, |m| m.bar >= b) {
            continue; // two cues for the same bar: keep the first
        }
        out.push(Marker { name: name.clone(), bar: b, at: None });
    }
    unique_names(&mut out);
    out
}

/// "Chorus", "Chorus" -> "Chorus 1", "Chorus 2" (section names must be unique).
pub fn unique_names(out: &mut [Marker]) {
    let mut total = std::collections::HashMap::<String, usize>::new();
    for m in out.iter() {
        *total.entry(m.name.clone()).or_default() += 1;
    }
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for m in out.iter_mut() {
        if total[&m.name] > 1 {
            let n = seen.entry(m.name.clone()).or_default();
            *n += 1;
            let has_num = m.name.rsplit(' ').next().map_or(false, |w| w.chars().all(|c| c.is_ascii_digit()));
            m.name = if has_num { format!("{} ({})", m.name, n) } else { format!("{} {}", m.name, n) };
        }
    }
}

/* ---------------- speech recognition ---------------- */

pub struct Transcriber {
    ctx: whisper_rs::WhisperContext,
}

const PROMPT: &str = "Intro. Verse 1. Verse 2. Pre-Chorus. Chorus. Post-Chorus. Bridge. Instrumental. Interlude. Turnaround. Tag. Vamp. Outro. Ending. Breakdown. Build. Refrain.";

impl Transcriber {
    pub fn new(model: &Path) -> Result<Self, String> {
        whisper_rs::install_logging_hooks();
        let ctx = whisper_rs::WhisperContext::new_with_params(&model.to_string_lossy(), whisper_rs::WhisperContextParameters::default())
            .map_err(|e| format!("Couldn't load the speech model: {e}"))?;
        Ok(Transcriber { ctx })
    }

    /// `clip` is 16 kHz mono.
    pub fn transcribe(&self, clip: &[f32]) -> Result<String, String> {
        let mut st = self.ctx.create_state().map_err(|e| e.to_string())?;
        let mut p = whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(Some("en"));
        p.set_n_threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32);
        p.set_no_context(true);
        p.set_single_segment(true);
        p.set_no_timestamps(true);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        p.set_suppress_blank(true);
        p.set_initial_prompt(PROMPT);
        // Cues are a word or two: cap the output so the model can't repeat itself.
        p.set_max_tokens(8);
        p.set_temperature(0.0);
        let mut padded = vec![0.0f32; 8000];
        padded.extend_from_slice(clip);
        padded.extend(std::iter::repeat(0.0).take(8000));
        st.full(p, &padded).map_err(|e| e.to_string())?;
        let mut text = String::new();
        for seg in st.as_iter() {
            text.push_str(&seg.to_str_lossy().map_err(|e| e.to_string())?);
            text.push(' ');
        }
        Ok(text.trim().to_string())
    }
}

/// Result of reading a song's click and guide.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Analysis {
    pub bpm: Option<f64>,
    pub offset_ms: Option<f64>,
    pub markers: Vec<Marker>,
    /// What the guide said and when (seconds), for the "what was heard" list.
    pub heard: Vec<(f64, String)>,
}

/// The click's tempo, reconciled with a tempo known from the folder name: an
/// eighth-note click reads as double time, so it is counted in eighths instead.
pub fn tempo_with_known(x: &[f32], sr: u32, bpb: u32, known: Option<f64>) -> Option<Tempo> {
    let t = tempo_from_click(x, sr, bpb)?;
    let Some(k) = known.filter(|k| *k > 0.0) else { return Some(t) };
    let r = t.bpm / k;
    if (r - 2.0).abs() < 0.06 {
        let t2 = tempo_from_click(x, sr, bpb * 2).unwrap_or(t);
        return Some(Tempo { bpm: k, offset: t2.offset });
    }
    if (r - 1.0).abs() < 0.03 || (r - 0.5).abs() < 0.02 {
        return Some(Tempo { bpm: k, offset: t.offset });
    }
    Some(t)
}

/// Guides count bars in ("one, two, three, four"): every "one" is on a downbeat.
/// Shifts the downbeat by whole beats so the spoken "one"s line up with it.
pub fn align_to_counts(tempo: Tempo, heard: &[Heard], bpb: u32) -> Tempo {
    let ones: Vec<f64> = heard
        .iter()
        .filter(|h| {
            let w: String = h.text.to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            w == "1" || w == "one"
        })
        .map(|h| h.start)
        .collect();
    if ones.is_empty() {
        return tempo;
    }
    let beat = 60.0 / tempo.bpm;
    let bar = beat * bpb.max(1) as f64;
    let err = |o: f64| -> f64 { ones.iter().map(|t| { let r = (t - o).rem_euclid(bar); r.min(bar - r) }).sum() };
    let mut best = (err(tempo.offset), tempo.offset);
    for k in 1..bpb.max(1) {
        let o = tempo.offset + k as f64 * beat;
        let e = err(o);
        if e < best.0 - 0.02 {
            best = (e, o);
        }
    }
    Tempo { bpm: tempo.bpm, offset: best.1.rem_euclid(bar) }
}

/// When the click starts: the first click in the file is bar 1, beat 1 (MultiTracks
/// stems, and click songs, start on the one). None if there's no click to hear.
pub fn first_click(x: &[f32], sr: u32) -> Option<f64> {
    onsets(x, sr).first().map(|o| if o.t < 0.03 { 0.0 } else { o.t })
}

/// The meter the click's accents say, for songs with no time signature to read: the
/// strong click every 6 pulses (6/8 counted in eighths), every 3 (3/4, or 6/8 when the
/// pulse is too fast to be a quarter note), or every 4. Returns (beats, note value,
/// pulse BPM), or None when the click has no clear accent (it stays as it is).
pub fn meter_from_click(x: &[f32], sr: u32) -> Option<(u32, u32, f64)> {
    let on = onsets(x, sr);
    if on.len() < 24 {
        return None;
    }
    let mut iv: Vec<f64> = on.windows(2).map(|w| w[1].t - w[0].t).filter(|d| (0.12..=2.0).contains(d)).collect();
    if iv.len() < 20 {
        return None;
    }
    iv.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = iv[iv.len() / 2];
    // pulse index of each click (gaps in the click count as missing pulses)
    let mut k = vec![0i64; on.len()];
    for i in 1..on.len() {
        k[i] = k[i - 1] + ((on[i].t - on[i - 1].t) / p).round().max(1.0) as i64;
    }
    // How clearly one position in a group of g stands out from the next strongest,
    // by loudness or brightness (accent clicks are louder or higher).
    let clarity = |g: i64| -> f64 {
        let mut best = 0.0f64;
        for feat in 0..2 {
            let mut sum = vec![0.0f64; g as usize];
            let mut n = vec![0u32; g as usize];
            for (o, &kk) in on.iter().zip(&k) {
                let ph = kk.rem_euclid(g) as usize;
                sum[ph] += if feat == 0 { o.amp as f64 } else { o.zcr as f64 };
                n[ph] += 1;
            }
            let mut m: Vec<f64> = (0..g as usize).filter(|&i| n[i] > 2).map(|i| sum[i] / n[i] as f64).collect();
            if m.len() < g as usize {
                return 0.0;
            }
            m.sort_by(|a, b| b.partial_cmp(a).unwrap());
            if m[1] > 0.0 {
                best = best.max(m[0] / m[1]);
            }
        }
        best
    };
    let (c3, c4, c6) = (clarity(3), clarity(4), clarity(6));
    let pulse_bpm = 60.0 / p;
    const CLEAR: f64 = 1.12;
    if c6 >= CLEAR && c6 >= c4 * 1.03 && c6 >= c3 * 0.97 {
        return Some((6, 8, pulse_bpm));
    }
    if c3 >= CLEAR && c3 > c4 * 1.03 {
        return Some(if pulse_bpm > 140.0 { (6, 8, pulse_bpm) } else { (3, 4, pulse_bpm) });
    }
    if c4 >= CLEAR {
        return Some((4, 4, pulse_bpm));
    }
    None
}

/// Reads every beat off the click, for songs whose tempo changes (ramps, or a new
/// tempo for a section). `bpm` is the song's tempo (from the folder name), used to
/// tell an eighth-note click from a quarter-note one. Beat 0 is the first click.
/// Returns None when the tempo holds steady (within 1%), so steady songs keep their
/// simple grid.
pub fn beat_grid_from_click(x: &[f32], sr: u32, bpm: f64) -> Option<Vec<f64>> {
    let on: Vec<f64> = onsets(x, sr).iter().map(|o| o.t).collect();
    if on.len() < 16 {
        return None;
    }
    let mut iv: Vec<f64> = on.windows(2).map(|w| w[1] - w[0]).filter(|d| (0.12..=2.0).contains(d)).collect();
    if iv.len() < 12 {
        return None;
    }
    iv.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let beat = 60.0 / bpm;
    // The click's pulse: quarters, or eighths (MultiTracks often clicks in eighths).
    let mut p = {
        let first: Vec<f64> = on.windows(2).take(16).map(|w| w[1] - w[0]).filter(|d| (0.12..=2.0).contains(d)).collect();
        let mut f = first.clone();
        f.sort_by(|a, b| a.partial_cmp(b).unwrap());
        f.get(f.len() / 2).copied().unwrap_or(iv[iv.len() / 2])
    };
    let sub = ((beat / p).round() as usize).clamp(1, 2);
    // Walk the clicks, following the pulse as it speeds up or slows down, and filling
    // gaps where the click drops out.
    let mut pulses = vec![on[0]];
    let mut last = on[0];
    for &t in &on[1..] {
        let d = t - last;
        if d < 0.55 * p {
            continue; // not a pulse (a flam, an extra accent)
        }
        let n = (d / p).round().max(1.0);
        let err = (d - n * p).abs() / p;
        if n == 1.0 || err < 0.2 {
            for k in 1..n as usize {
                pulses.push(last + d * k as f64 / n);
            }
            pulses.push(t);
            if n == 1.0 {
                p = 0.6 * p + 0.4 * d;
            }
            last = t;
        } else {
            // A gap that doesn't fit the pulse: a tempo change across a break. Take the
            // new pulse from what follows and fill the gap evenly.
            let n = (d / p).floor().max(1.0);
            for k in 1..n as usize {
                pulses.push(last + d * k as f64 / n);
            }
            if n == 1.0 {
                p = d;
            }
            pulses.push(t);
            last = t;
        }
    }
    let beats: Vec<f64> = pulses.iter().step_by(sub).copied().collect();
    if beats.len() < 8 {
        return None;
    }
    // Steady? Compare each bar-sized stretch (4 beats) with the whole song's average.
    let lens: Vec<f64> = beats.windows(5).step_by(4).map(|w| (w[4] - w[0]) / 4.0).collect();
    let mut sorted = lens.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = sorted[sorted.len() / 2];
    // Stretches that sound like a different tempo (more than 1% off, two in a row, so a
    // single sloppy click doesn't count).
    let off: Vec<bool> = lens.iter().map(|l| (l - med).abs() / med > 0.01).collect();
    let varies = off.windows(2).any(|w| w[0] && w[1]);
    if !varies {
        return None;
    }
    // Sanity: every beat between half and double the song's tempo.
    if beats.windows(2).any(|w| { let d = w[1] - w[0]; d < beat * 0.45 || d > beat * 2.2 }) {
        return None;
    }
    Some(beats)
}

/// Puts bar 1 on the first click. Sections keep the audio position they had, rounded
/// to the new bars, so a small correction moves them with the grid and a whole-bar
/// difference renumbers them. `x` is the click as it plays (after any tempo change).
/// Returns true if the grid changed.
pub fn snap_grid_to_click(f: &mut crate::songfile::SongFile, x: &[f32], sr: u32) -> bool {
    if !f.beat_times.is_empty() {
        return false; // a tempo map already sits on the click
    }
    let Some(first) = first_click(x, sr) else { return false };
    let new = first / f.stretch(); // back to the recording's own time
    let cur = f.offset_ms / 1000.0;
    if (new - cur).abs() < 0.0005 {
        return false;
    }
    let bar = 60.0 / f.bpm * f.beats_per_bar.max(1) as f64;
    for m in f.markers.iter_mut() {
        let t = cur + (m.bar.max(1) - 1) as f64 * bar;
        m.bar = ((t - new) / bar).round().max(0.0) as u32 + 1;
    }
    let mut seen = 0;
    f.markers.retain(|m| {
        let keep = m.bar > seen;
        seen = seen.max(m.bar);
        keep
    });
    f.offset_ms = new * 1000.0;
    true
}

/// How far the click you hear sits from the song's beats, in seconds as it plays
/// (+ = the click is later than the grid). Every beat with a click on it counts, so a
/// tempo map is checked beat by beat. None when the click doesn't clearly agree on one
/// distance: too few clicks on beats, or clicks scattered around them.
pub fn click_drift(x: &[f32], sr: u32, grid: &Grid) -> Option<f64> {
    let on = onsets(x, sr);
    if on.len() < 16 {
        return None;
    }
    let (first, last) = (on[0].t, on[on.len() - 1].t);
    let (mut d, mut beats) = (vec![], 0usize);
    let mut b = 0.0f64;
    while b < 100_000.0 {
        let t = grid.time_of(b);
        if t > last + 0.05 {
            break;
        }
        b += 1.0;
        if t < first - 0.05 {
            continue;
        }
        beats += 1;
        let w = 0.2 * (grid.time_of(b) - t).abs(); // a fifth of a beat: never the next 1/8 or 1/16
        let i = on.partition_point(|o| o.t < t);
        let near = [i.checked_sub(1), Some(i)].into_iter().flatten().filter_map(|j| on.get(j)).map(|o| o.t - t).min_by(|a, b| a.abs().partial_cmp(&b.abs()).unwrap());
        if let Some(e) = near.filter(|e| e.abs() < w) {
            d.push(e);
        }
    }
    // Most beats must have their click; the distances must agree (within 4 ms).
    if d.len() < 16 || d.len() * 10 < beats * 7 {
        return None;
    }
    d.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = d[d.len() / 2];
    let mut dev: Vec<f64> = d.iter().map(|e| (e - med).abs()).collect();
    dev.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (dev[dev.len() / 2] < 0.004).then_some(med)
}

/// Where the guide says sections start, without needing to understand the words: each
/// "call" (a cue, plus any count after it) is followed by its section on the next
/// downbeat. Bursts of speech less than ~3/4 of a bar apart belong to the same call.
/// Returns 1-based bar numbers on the song's grid (bpm, bar 1 at `offset` seconds).
#[cfg(test)]
pub fn call_starts(guide: &[f32], sr: u32, bpm: f64, bpb: u32, offset: f64) -> Vec<u32> {
    call_starts_on(guide, sr, &Grid::steady(bpm, bpb, offset))
}

/// `call_starts` on any grid, including songs whose tempo changes.
pub fn call_starts_on(guide: &[f32], sr: u32, grid: &Grid) -> Vec<u32> {
    let mut out: Vec<u32> = calls_on(guide, sr, grid).into_iter().map(|(_, b)| b).collect();
    out.dedup();
    out
}

/// The song's beat grid in seconds as it plays: steady, or following tempo changes.
#[derive(Clone, Debug)]
pub struct Grid {
    /// Time of every beat from bar 1 beat 1; empty for a steady tempo.
    pub beats: Vec<f64>,
    pub offset: f64,
    /// Beat length of the steady tempo.
    pub beat: f64,
    pub bpb: u32,
}

impl Grid {
    #[cfg(test)]
    pub fn steady(bpm: f64, bpb: u32, offset: f64) -> Grid {
        Grid { beats: vec![], offset, beat: 60.0 / bpm, bpb: bpb.max(1) }
    }
    /// A song's grid as it plays (after any tempo change).
    pub fn of(f: &crate::songfile::SongFile) -> Grid {
        let k = f.stretch();
        Grid { beats: f.beat_times.iter().map(|t| t * k).collect(), offset: f.offset_ms / 1000.0 * k, beat: 60.0 / f.play_bpm(), bpb: f.beats_per_bar.max(1) }
    }
    pub fn beat_at(&self, t: f64) -> f64 {
        rig_engine::beat_pos(&self.beats, self.offset, self.beat, t)
    }
    pub fn time_of(&self, beat: f64) -> f64 {
        rig_engine::beat_time(&self.beats, self.offset, self.beat, beat)
    }
    /// Length of the beat playing at `t`.
    pub fn beat_len(&self, t: f64) -> f64 {
        let b = self.beat_at(t).floor();
        self.time_of(b + 1.0) - self.time_of(b)
    }
    pub fn bar_len(&self, t: f64) -> f64 {
        self.beat_len(t) * self.bpb as f64
    }
    /// The bar (1-based) a call ending at `end` brings in: the next downbeat.
    fn bar_after_call(&self, end: f64) -> u32 {
        let b = self.beat_at(end - 0.35 * self.beat_len(end));
        (b / self.bpb as f64).ceil().max(0.0) as u32 + 1
    }
}

/// The guide's calls: (where the call's speech starts, in seconds; the bar it calls in).
/// Same grouping as `call_starts`.
#[cfg(test)]
pub fn calls(guide: &[f32], sr: u32, bpm: f64, bpb: u32, offset: f64) -> Vec<(f64, u32)> {
    calls_on(guide, sr, &Grid::steady(bpm, bpb, offset))
}

/// `calls` on any grid.
pub fn calls_on(guide: &[f32], sr: u32, grid: &Grid) -> Vec<(f64, u32)> {
    let mut groups: Vec<(f64, f64)> = vec![];
    let mut last_end = f64::NEG_INFINITY;
    for c in &find_cues(guide, sr) {
        if c.start - last_end > 0.75 * grid.bar_len(c.start) {
            groups.push((c.start, c.end));
        } else if let Some(g) = groups.last_mut() {
            g.1 = c.end;
        }
        last_end = c.end;
    }
    groups.iter().map(|(s, e)| (*s, grid.bar_after_call(*e))).collect()
}

/// For each section, the stretch of guide (in frames) that calls it in: from just before
/// the call's speech to the section's start. At most two bars, and never before the
/// previous section starts.
pub fn call_regions(song: &rig_engine::Song, calls: &[(f64, u32)], sr: u32) -> Vec<Option<(u64, u64)>> {
    let pre = sr as f64 * 0.05;
    let bpb = song.beats_per_bar as f64;
    song.sections
        .iter()
        .enumerate()
        .map(|(i, sec)| {
            if i == 0 {
                return None;
            }
            let prev = song.sections[i - 1].start;
            let s = sec.start as f64;
            let sb = song.beat_pos(s);
            let bar = song.beat_frame(sb) - song.beat_frame(sb - bpb); // the bar before the section
            calls
                .iter()
                .filter(|(_, b)| (song.beat_frame((*b as f64 - 1.0) * bpb) - s).abs() < bar * 0.25)
                .map(|(t, _)| (t * sr as f64 - pre).max(0.0) as u64)
                .filter(|cs| *cs < sec.start && (sec.start - cs) as f64 <= bar * 2.0 + pre)
                .min()
                .map(|cs| (cs.max(prev), sec.start))
        })
        .collect()
}

/// Moves each section marker onto the guide's section start beside it: a marker that
/// sits on the cue's own bar (one early) or one bar late moves to where the guide
/// says the section starts. Markers already on a start, or with no call nearby, stay.
pub fn align_markers_to_calls(markers: &mut Vec<Marker>, starts: &[u32]) -> bool {
    let mut changed = false;
    for m in markers.iter_mut() {
        if starts.contains(&m.bar) {
            continue;
        }
        if starts.contains(&(m.bar + 1)) {
            m.bar += 1;
            changed = true;
        } else if m.bar > 1 && starts.contains(&(m.bar - 1)) {
            m.bar -= 1;
            changed = true;
        }
    }
    markers.sort_by_key(|m| m.bar);
    markers.dedup_by_key(|m| m.bar);
    changed
}

/// Drops numbers the app added that aren't needed any more ("Intro 2" when there's
/// only one Intro). Returns (old name, new name) for each rename.
pub fn tidy_names(markers: &mut [Marker]) -> Vec<(String, String)> {
    fn base(n: &str) -> &str {
        let t = n.trim_end_matches(')');
        let cut = t.rfind(|c: char| c == ' ' || c == '(').map(|i| (&t[..i], &t[i + 1..]));
        match cut {
            Some((b, num)) if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => b.trim_end(),
            _ => n,
        }
    }
    let mut renames = vec![];
    let bases: Vec<String> = markers.iter().map(|m| base(&m.name).to_string()).collect();
    for (i, m) in markers.iter_mut().enumerate() {
        let b = &bases[i];
        if b != &m.name && bases.iter().filter(|x| *x == b).count() == 1 && !b.is_empty() {
            // "Verse 2" with no other verse keeps its number only if it was the song's
            // own name; the app's numbering is always "Name N" from unique_names.
            if !matches!(b.to_ascii_lowercase().as_str(), "verse" | "chorus" | "bridge" | "tag" | "pre-chorus" | "post-chorus" | "refrain" | "vamp" | "interlude" | "instrumental" | "turnaround" | "breakdown" | "build" | "outro" | "ending" | "intro" | "solo" | "hook" | "rap") {
                continue;
            }
            if b.eq_ignore_ascii_case("verse") || b.eq_ignore_ascii_case("chorus") || b.eq_ignore_ascii_case("bridge") {
                continue; // "Verse 2" / "Chorus 3" are meaningful even alone
            }
            renames.push((m.name.clone(), b.clone()));
            m.name = b.clone();
        }
    }
    renames
}

#[allow(clippy::too_many_arguments)]
pub fn analyze(
    click: Option<&StemAudio>,
    guide: Option<&StemAudio>,
    sr: u32,
    bpb: u32,
    fallback_bpm: f64,
    known_bpm: Option<f64>,
    model: Option<&Path>,
    mut progress: impl FnMut(&str, f32),
) -> Result<Analysis, String> {
    progress("Finding the tempo", 0.0);
    let tempo = click.and_then(|c| tempo_with_known(&to_mono(c), sr, bpb, known_bpm));
    let mut use_tempo = tempo.unwrap_or(Tempo { bpm: known_bpm.unwrap_or(fallback_bpm), offset: 0.0 });
    let mut heard: Vec<Heard> = vec![];
    if let (Some(g), Some(model)) = (guide, model) {
        progress("Listening to the guide", 0.05);
        let mono = to_mono(g);
        let cues = find_cues(&mono, sr);
        let t = Transcriber::new(model)?;
        for (i, c) in cues.iter().enumerate() {
            progress("Listening to the guide", 0.05 + 0.95 * i as f32 / cues.len().max(1) as f32);
            let s0 = ((c.start - 0.1).max(0.0) * sr as f64) as usize;
            let s1 = (((c.end + 0.15) * sr as f64) as usize).min(mono.len());
            let mut text = String::new();
            if s1 > s0 && c.end - c.start <= 6.0 {
                // One unreadable cue shouldn't stop the whole song.
                if let Ok(clip) = crate::decode::resample(&[mono[s0..s1].to_vec()], sr, 16_000).map(|mut v| v.pop().unwrap_or_default()) {
                    text = t.transcribe(&clip).unwrap_or_default();
                }
            }
            heard.push(Heard { start: c.start, end: c.end, label: label_for(&text), text });
        }
    }
    // Bar 1 is the first click when there is one; otherwise the counts decide.
    match click.and_then(|c| first_click(&to_mono(c), sr)) {
        Some(first) if tempo.is_some() => use_tempo.offset = first,
        _ => use_tempo = align_to_counts(use_tempo, &heard, bpb),
    }
    progress("Done", 1.0);
    let found = tempo.is_some() || known_bpm.is_some();
    Ok(Analysis {
        bpm: found.then_some(use_tempo.bpm),
        offset_ms: found.then_some(use_tempo.offset * 1000.0),
        markers: place_markers(&heard, use_tempo, bpb),
        heard: heard.into_iter().map(|h| (h.start, h.text)).collect(),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_click_drift_is_measured_beat_by_beat_even_through_a_ritardando() {
        let sr = 48_000;
        // 40 beats at 90, then slowing to 45: a tempo map, clicks on eighths, 60 ms late.
        let mut bt = vec![0.0f64];
        for k in 0..60 { let bpm = if k < 40 { 90.0 } else { 90.0 - (k - 40) as f64 * 2.25 }; let t = bt[bt.len() - 1] + 60.0 / bpm; bt.push(t); }
        let len = ((bt[bt.len() - 1] + 2.0) * sr as f64) as usize;
        let mut x = vec![0f32; len];
        let mut put = |t: f64, a: f32| { let s0 = (t * sr as f64) as usize; for i in 0..600 { x[s0 + i] += (i as f32 * 0.25).sin() * a * (-(i as f32) / 120.0).exp(); } };
        for w in bt.windows(2) { put(w[0] + 0.06, 0.9); put((w[0] + w[1]) / 2.0 + 0.06, 0.5); }
        let grid = Grid { beats: bt.clone(), offset: 0.0, beat: 60.0 / 90.0, bpb: 4 };
        let d = click_drift(&x, sr, &grid).expect("measured");
        assert!((d - 0.06).abs() < 0.0015, "drift {d}");
        // on the beat: about nothing
        let on = Grid { beats: bt.iter().map(|t| t + 0.06).collect(), ..grid.clone() };
        assert!(click_drift(&x, sr, &on).unwrap().abs() < 0.0015);
        // no click: nothing to say
        assert_eq!(click_drift(&vec![0f32; len], sr, &grid), None);
    }

    use super::*;

    fn click_track(sr: u32, bpm: f64, start: f64, beats: usize, accent: bool) -> Vec<f32> {
        let beat = 60.0 / bpm;
        let len = ((start + beats as f64 * beat + 1.0) * sr as f64) as usize;
        let mut x = vec![0.0f32; len];
        for k in 0..beats {
            let s0 = ((start + k as f64 * beat) * sr as f64) as usize;
            let (f, a) = if accent && k % 4 == 0 { (1760.0, 0.9) } else { (1175.0, 0.6) };
            for i in 0..(sr as usize / 25) {
                let t = i as f32 / sr as f32;
                x[s0 + i] += (std::f32::consts::TAU * f * t).sin() * a * (-t * 80.0).exp();
            }
        }
        x
    }

    /// A click whose beats are at `times` (seconds); accent on every 4th (or 8th for eighths).
    fn click_at(sr: u32, times: &[f64], every: usize) -> Vec<f32> {
        let len = ((times.last().unwrap() + 1.0) * sr as f64) as usize;
        let mut x = vec![0.0f32; len];
        for (k, &t0) in times.iter().enumerate() {
            let s0 = (t0 * sr as f64) as usize;
            let (f, a) = if k % every == 0 { (1760.0, 0.9) } else { (1175.0, 0.6) };
            for i in 0..(sr as usize / 25) {
                let t = i as f32 / sr as f32;
                x[s0 + i] += (std::f32::consts::TAU * f * t).sin() * a * (-t * 80.0).exp();
            }
        }
        x
    }

    /// Beat times: `bars_a` bars at `a` BPM, then a ramp over `ramp` bars to `b`, then `bars_b` bars at `b`.
    fn tempo_path(a: f64, bars_a: usize, ramp: usize, b: f64, bars_b: usize, sub: usize) -> Vec<f64> {
        let mut t = 0.0;
        let mut out = vec![];
        let total = (bars_a + ramp + bars_b) * 4 * sub;
        for k in 0..total {
            out.push(t);
            let bar = k as f64 / (4 * sub) as f64;
            let bpm = if bar < bars_a as f64 { a } else if bar < (bars_a + ramp) as f64 { a + (b - a) * (bar - bars_a as f64) / ramp.max(1) as f64 } else { b };
            t += 60.0 / bpm / sub as f64;
        }
        out
    }

    /// Clicks every `pulse` seconds; `accent(k)` gives the k-th click's (frequency, level).
    fn click_pattern(sr: u32, pulse: f64, n: usize, accent: impl Fn(usize) -> (f32, f32)) -> Vec<f32> {
        let times: Vec<f64> = (0..n).map(|k| k as f64 * pulse).collect();
        let len = ((times[n - 1] + 1.0) * sr as f64) as usize;
        let mut x = vec![0.0f32; len];
        for (k, &t0) in times.iter().enumerate() {
            let (f, a) = accent(k);
            let s0 = (t0 * sr as f64) as usize;
            for i in 0..(sr as usize / 25) {
                let t = i as f32 / sr as f32;
                x[s0 + i] += (std::f32::consts::TAU * f * t).sin() * a * (-t * 80.0).exp();
            }
        }
        x
    }

    #[test]
    fn hears_six_eight_three_four_and_four_four_in_the_click() {
        let sr = 44_100;
        // 6/8 in eighths at 180: strong on 1, medium on 4
        let six = click_pattern(sr, 60.0 / 180.0, 120, |k| match k % 6 { 0 => (1760.0, 0.9), 3 => (1400.0, 0.7), _ => (1175.0, 0.5) });
        let (n, d, p) = meter_from_click(&six, sr).expect("6/8");
        assert_eq!((n, d), (6, 8));
        assert!((p - 180.0).abs() < 1.0, "{p}");
        // 6/8 whose click accents 1 and 4 the same (a fast pulse in threes)
        let six_b = click_pattern(sr, 60.0 / 180.0, 120, |k| if k % 3 == 0 { (1760.0, 0.9) } else { (1175.0, 0.5) });
        assert_eq!(meter_from_click(&six_b, sr).map(|m| (m.0, m.1)), Some((6, 8)));
        // 3/4 in quarters at 90
        let three = click_pattern(sr, 60.0 / 90.0, 60, |k| if k % 3 == 0 { (1760.0, 0.9) } else { (1175.0, 0.55) });
        assert_eq!(meter_from_click(&three, sr).map(|m| (m.0, m.1)), Some((3, 4)));
        // 4/4: quarter clicks, and an eighth-note click with every quarter a little louder
        let four = click_pattern(sr, 60.0 / 77.5, 64, |k| if k % 4 == 0 { (1760.0, 0.9) } else { (1175.0, 0.55) });
        assert_eq!(meter_from_click(&four, sr).map(|m| (m.0, m.1)), Some((4, 4)));
        let eighths = click_pattern(sr, 60.0 / 155.0, 128, |k| if k % 8 == 0 { (1760.0, 0.9) } else if k % 2 == 0 { (1175.0, 0.7) } else { (1175.0, 0.5) });
        assert_ne!(meter_from_click(&eighths, sr).map(|m| (m.0, m.1)), Some((6, 8)), "a 4/4 eighth click is never read as 6/8");
        // no accents at all: nothing to say
        let flat = click_pattern(sr, 0.5, 64, |_| (1175.0, 0.6));
        assert_eq!(meter_from_click(&flat, sr), None);
    }

    #[test]
    fn a_steady_click_has_no_tempo_map() {
        let sr = 44_100;
        // quarter notes at 72, and an eighth-note click for a 77.5 song (155 clicks a minute)
        assert!(beat_grid_from_click(&click_track(sr, 72.0, 0.0, 200, true), sr, 72.0).is_none());
        assert!(beat_grid_from_click(&click_track(sr, 155.0, 0.0, 400, true), sr, 77.5).is_none());
    }

    #[test]
    fn a_tempo_jump_is_followed_beat_by_beat() {
        let sr = 44_100;
        let times = tempo_path(70.0, 8, 0, 84.0, 8, 1);
        let g = beat_grid_from_click(&click_at(sr, &times, 4), sr, 70.0).expect("a tempo change");
        assert!(g.len() >= times.len() - 1, "{} beats of {}", g.len(), times.len());
        for (k, (a, b)) in g.iter().zip(&times).enumerate() {
            assert!((a - b).abs() < 0.004, "beat {k}: {a} vs {b}");
        }
    }

    #[test]
    fn a_tempo_ramp_on_an_eighth_note_click_is_followed() {
        let sr = 44_100;
        // 72 to 80 over 4 bars, eighth-note click; the grid is in quarter notes.
        let eighths = tempo_path(72.0, 4, 4, 80.0, 8, 2);
        let g = beat_grid_from_click(&click_at(sr, &eighths, 8), sr, 72.0).expect("a ramp");
        let quarters: Vec<f64> = eighths.iter().step_by(2).copied().collect();
        for (k, (a, b)) in g.iter().zip(&quarters).enumerate() {
            assert!((a - b).abs() < 0.004, "beat {k}: {a} vs {b}");
        }
    }

    #[test]
    fn calls_follow_the_tempo_map() {
        // 4 bars at 60 (1 s beats), then 120. A call ending in bar 6 brings in bar 7.
        let mut beats: Vec<f64> = (0..16).map(|k| k as f64).collect();
        beats.extend((0..40).map(|k| 16.0 + k as f64 * 0.5));
        let g = Grid { beats, offset: 0.0, beat: 1.0, bpb: 4 };
        // bar 5 starts at 16 s, bar 6 at 18 s, bar 7 at 20 s
        assert_eq!(g.bar_after_call(19.6), 7);
        assert!((g.bar_len(19.0) - 2.0).abs() < 1e-9);
        assert!((g.time_of(24.0) - 20.0).abs() < 1e-9);
    }

    #[test]
    fn finds_tempo_and_downbeat_from_click() {
        // Count-in starts on beat 3 (0.5 s), so the first downbeat is 2 beats later.
        let sr = 48_000;
        let beat = 60.0 / 72.0;
        let mut x = click_track(sr, 72.0, 0.5 + 2.0 * beat, 64, true);
        // Two pickup clicks before the first downbeat.
        let pick = click_track(sr, 72.0, 0.5, 2, false);
        for (i, v) in pick.iter().enumerate().take(x.len()) {
            x[i] += v;
        }
        let t = tempo_from_click(&x, sr, 4).unwrap();
        assert_eq!(t.bpm, 72.0);
        assert!((t.offset - (0.5 + 2.0 * beat)).abs() < 0.003, "offset {}", t.offset);
    }

    #[test]
    fn eighth_note_click_is_read_at_the_folder_tempo() {
        // 77.5 BPM song, click on every eighth (155/min), accents every 4 eighths
        // (twice a bar). Bar 1 starts at 0.5 s.
        let sr = 48_000;
        let x = click_track(sr, 155.0, 0.5, 64, true);
        let t = tempo_with_known(&x, sr, 4, Some(77.5)).unwrap();
        assert_eq!(t.bpm, 77.5);
        let bar = 60.0 / 77.5 * 4.0;
        // accents can't tell the two half-bars apart; the guide's "one"s can
        let heard = vec![h(0.5 + bar, 0.8 + bar, "One."), h(0.5 + 2.0 * bar, 0.8 + 2.0 * bar, "1")];
        let fixed = align_to_counts(t, &heard, 4);
        let d = (fixed.offset - 0.5).rem_euclid(bar);
        assert!(d.min(bar - d) < 0.01, "downbeat at {} (bar {bar})", fixed.offset);
    }

    #[test]
    fn bar_one_is_the_first_click_and_sections_move_with_the_grid() {
        let sr = 48_000;
        let bar = 60.0 / 77.5 * 4.0;
        let mk = |off: f64| crate::songfile::SongFile {
            name: "S".into(),
            bpm: 77.5,
            beats_per_bar: 4,
            offset_ms: off * 1000.0,
            markers: vec![crate::songfile::Marker { name: "Intro".into(), bar: 3, at: None }, crate::songfile::Marker { name: "Verse".into(), bar: 7, at: None }],
            ..Default::default()
        };
        // Eighth-note click from the very start of the file (a MultiTracks stem).
        let x = click_track(sr, 155.0, 0.01, 200, true);
        // The grid read 0.28 s late (not a whole number of clicks): bar 1 moves to 0.
        let mut f = mk(0.28);
        assert!(snap_grid_to_click(&mut f, &x, sr));
        assert_eq!(f.offset_ms, 0.0);
        assert_eq!((f.markers[0].bar, f.markers[1].bar), (3, 7), "sections move with the grid");
        assert!(!snap_grid_to_click(&mut f, &x, sr), "already right");
        // A grid a whole bar late renumbers the sections so they stay on the same audio.
        let mut g = mk(bar);
        assert!(snap_grid_to_click(&mut g, &x, sr));
        assert_eq!((g.markers[0].bar, g.markers[1].bar), (4, 8));
        // The click starts at the very first sample of the file (real MultiTracks stems
        // do): that first click is bar 1, not the one after it.
        let z = click_track(sr, 155.0, 0.0, 200, true);
        let mut z1 = mk(60.0 / 155.0); // the grid one click late, as 0.5.1 had it
        assert!(snap_grid_to_click(&mut z1, &z, sr));
        assert_eq!(z1.offset_ms, 0.0, "bar 1 at the very start");
        assert_eq!((z1.markers[0].bar, z1.markers[1].bar), (3, 7));
        assert_eq!(first_click(&z, sr), Some(0.0));
        // A click that starts later in the file: bar 1 is there.
        let y = click_track(sr, 155.0, 1.2, 100, true);
        let mut h2 = mk(0.0);
        assert!(snap_grid_to_click(&mut h2, &y, sr));
        assert!((h2.offset_ms - 1200.0).abs() < 2.0, "{}", h2.offset_ms);
    }

    #[test]
    fn band_cues_are_not_sections_and_breakdown_needs_a_count() {
        let tempo = Tempo { bpm: 60.0, offset: 0.0 }; // bar 4 s
        let heard = vec![
            h(1.0, 1.5, "Verse 1"),
            h(9.0, 9.5, "Build"),         // band cue
            h(11.0, 11.4, "Drums in"),    // band cue (not even labelled)
            h(17.0, 17.5, "Breakdown"),   // called mid-section, no count: not a section
            h(25.0, 25.6, "Breakdown"), h(28.0, 28.2, "1"), h(29.0, 29.2, "2"), h(30.0, 30.2, "3"), h(31.0, 31.2, "4"),
        ];
        let got: Vec<String> = place_markers(&heard, tempo, 4).into_iter().map(|m| m.name).collect();
        assert_eq!(got, ["Verse 1", "Breakdown"]);
        assert!(is_band_cue("Build Up") && is_band_cue("All In") && is_band_cue("Drums In") && !is_band_cue("Intro") && !is_band_cue("Breakdown"));
    }

    #[test]
    fn markers_move_a_bar_after_the_guide_call() {
        // 77.5 BPM, bar 1 at 0. Calls: count-in over bars 1-2, cues in bars 6, 14, 16
        // (with a count word) and 24. Ableton markers: Intro 3, Verse 7 (right), Tag 14
        // and Chorus 16 (on the cue: one early), Turnaround 25 (right).
        let sr = 16_000;
        let bpm = 77.5;
        let beat = 60.0 / bpm;
        let bar = beat * 4.0;
        let at = |b: u32, beat_in: f64| (b - 1) as f64 * bar + beat_in * beat;
        let mut x = vec![0f32; (sr as f64 * at(30, 0.0)) as usize];
        let mut say = |t: f64, len: f64| {
            for i in (t * sr as f64) as usize..((t + len) * sr as f64) as usize {
                x[i] = (i as f32 * 0.3).sin() * 0.4;
            }
        };
        for (b, bt) in [(1, 0.0), (1, 2.0), (2, 0.0), (2, 1.0), (2, 2.0), (2, 3.0)] {
            say(at(b, bt), 0.3); // "1 . 2 . | 1 2 3 4"
        }
        say(at(6, 0.0), 0.6); // "Verse one"
        say(at(14, 0.0), 0.4); // "Tag"
        say(at(16, 0.0), 0.5); // "Chorus"
        say(at(16, 1.0), 0.3); // "two"
        say(at(24, 0.0), 0.6); // "Turnaround"
        let starts = call_starts(&x, sr, bpm, 4, 0.0);
        assert_eq!(starts, vec![3, 7, 15, 17, 25]);
        let mk = |n: &str, b: u32| Marker { name: n.into(), bar: b, at: None };
        let mut m = vec![mk("Intro 2", 3), mk("Verse 1", 7), mk("Tag 1", 14), mk("Chorus 1", 16), mk("Turnaround", 25)];
        assert!(align_markers_to_calls(&mut m, &starts));
        let got: Vec<u32> = m.iter().map(|m| m.bar).collect();
        assert_eq!(got, [3, 7, 15, 17, 25]);
        let renames = tidy_names(&mut m);
        let names: Vec<&str> = m.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Intro", "Verse 1", "Tag", "Chorus 1", "Turnaround"]);
        assert_eq!(renames, vec![("Intro 2".to_string(), "Intro".to_string()), ("Tag 1".to_string(), "Tag".to_string())]);
    }

    #[test]
    fn keeps_non_integer_tempos() {
        let t = tempo_from_click(&click_track(44_100, 68.5, 0.2, 40, true), 44_100, 4).unwrap();
        assert_eq!(t.bpm, 68.5);
    }

    #[test]
    fn cues_are_bursts_between_silence() {
        let sr = 16_000;
        let mut x = vec![0.0f32; sr as usize * 6];
        for (a, b) in [(1.0, 1.6), (3.0, 3.3), (3.45, 3.9)] {
            for i in (a * sr as f64) as usize..(b * sr as f64) as usize {
                x[i] = (i as f32 * 0.2).sin() * 0.3;
            }
        }
        let c = find_cues(&x, sr);
        assert_eq!(c.len(), 2, "{c:?}"); // the 150 ms gap joins "Verse" + "two"
        assert!((c[0].start - 1.0).abs() < 0.02 && (c[1].end - 3.9).abs() < 0.02);
    }

    #[test]
    fn labels_from_guide_words() {
        assert_eq!(label_for("Verse one."), Some("Verse 1".into()));
        assert_eq!(label_for("Verse 2"), Some("Verse 2".into()));
        assert_eq!(label_for("Pre-chorus."), Some("Pre-Chorus".into()));
        assert_eq!(label_for(" Chorus!"), Some("Chorus".into()));
        assert_eq!(label_for("Bridge."), Some("Bridge".into()));
        assert_eq!(label_for("Turn around"), Some("Turnaround".into()));
        assert_eq!(label_for("One, two, three, four."), None);
        assert_eq!(label_for("All in"), None);
        assert_eq!(label_for("Hits"), None);
    }

    fn h(start: f64, end: f64, text: &str) -> Heard {
        Heard { start, end, text: text.into(), label: label_for(text) }
    }

    #[test]
    fn section_starts_after_the_count_that_follows_the_cue() {
        let tempo = Tempo { bpm: 60.0, offset: 1.0 }; // beat 1 s, bar 4 s, bar 1 at 1 s
        let heard = vec![
            h(1.0, 1.3, "1"), h(2.0, 2.3, "2"), h(3.0, 3.3, "3"), h(4.0, 4.3, "4"), // count-in: no marker
            h(13.0, 13.8, "Verse one."),                                        // bar 4, beat 1
            h(17.0, 17.3, "1"), h(18.0, 18.3, "2"), h(19.0, 19.3, "Free."), h(20.0, 20.3, "4."), // bar 5 count
            h(30.0, 30.6, "Chorus"),                                             // bar 8, beat 2, no count
            h(46.2, 46.6, "Chorus"), h(49.0, 49.3, ""), h(50.0, 50.3, "two"), h(51.0, 51.3, "3"), h(52.0, 52.2, "4"),
        ];
        let got: Vec<(String, u32)> = place_markers(&heard, tempo, 4).into_iter().map(|m| (m.name, m.bar)).collect();
        assert_eq!(got, vec![
            ("Verse 1".into(), 6),   // after the count in bar 5
            ("Chorus 1".into(), 9),  // no count: next downbeat
            ("Chorus 2".into(), 14), // count in bar 13 (one word unreadable) -> bar 14
        ]);
    }

    /// Full run against a real guide file and model. Set RIG_GUIDE, RIG_MODEL, RIG_BPM.
    #[test]
    #[ignore]
    fn reads_a_real_guide() {
        let (Ok(g), Ok(m)) = (std::env::var("RIG_GUIDE"), std::env::var("RIG_MODEL")) else { return };
        let bpm: f64 = std::env::var("RIG_BPM").ok().and_then(|v| v.parse().ok()).unwrap_or(120.0);
        let click = std::env::var("RIG_CLICK").ok().map(|p| crate::decode::decode(Path::new(&p), 48_000).unwrap());
        let guide = crate::decode::decode(Path::new(&g), 48_000).unwrap();
        let known: Option<f64> = std::env::var("RIG_KNOWN").ok().and_then(|v| v.parse().ok());
        let a = analyze(click.as_ref(), Some(&guide), 48_000, 4, bpm, known, Some(Path::new(&m)), |_, _| {}).unwrap();
        println!("{a:#?}");
    }
}
