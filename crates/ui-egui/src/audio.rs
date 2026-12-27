//! Real-time audio preview.
//!
//! The frontend owns no audio API: the native app supplies an [`AudioDevice`] (cpal) through
//! [`crate::Hooks::audio_device`], the web app one on Web Audio. During preview playback an
//! [`AudioPlayback`] runs a feeder thread (wasm32: [`AudioPlayback::pump`] every UI frame) that
//! mixes the composition ahead of the device with the same mixdown export uses
//! (`effectcraft_render::audio::mix_comp`: Audio switch, solo, Audio Levels, audio effects) and
//! pushes it into an [`AudioFeed`]; the device callback pulls from the feed.
//!
//! **A/V sync:** while audio plays, the audio clock drives playback. The clock is the number of
//! sample frames audible at the device's playback timestamp, interpolated between callbacks
//! and held through underruns. Devices without timestamps use consumed frames minus output
//! latency. The position maps through the work-area loop to composition time at the current
//! preview speed ([`AudioPlayback::clock_time`]); the viewer drops video frames rather
//! than drifting.
//!
//! The feed also tracks per-channel peaks for the Audio panel's VU meters ([`Meter`]).
//!
//! **Scrubbing:** Ctrl/Cmd-dragging the current-time indicator plays a short snippet of the mix
//! at each new frame ([`AudioScrub`], `playback.scrubAudio`), as in After Effects.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod opening;
mod scrub;
pub mod workers;
pub use scrub::AudioScrub;
use workers::AudioWorkers;

static FEEDERS: AudioWorkers = AudioWorkers::new();

use effectcraft_engine::project::{GroupKind, ItemId, ItemKind, Layer, LayerSource, Project, PropGroup};
use effectcraft_engine::time::{FrameRate, Tick};

use crate::frames::RenderSource;

mod preview_rate;
use preview_rate::PreviewRate;

/// An audio output (implemented by the native app with cpal).
pub trait AudioDevice: Send {
    /// Device sample rate in Hz.
    fn sample_rate(&self) -> u32;
    /// Start pulling interleaved stereo frames from `feed` (see [`AudioFeed::pull`]).
    /// Return without waiting for samples: mixing begins once the output is ready.
    fn start(&mut self, feed: Arc<AudioFeed>) -> Result<(), String>;
    /// Signal stop without waiting for slow decoder or device cleanup on the UI thread.
    fn stop(&mut self);
    /// Output latency in sample frames (device buffering), for A/V sync.
    fn latency_frames(&self) -> u64 {
        0
    }
    /// Real sample frames audible now, interpolated from device playback timestamps.
    /// `None` keeps the consumed-minus-latency clock for devices without timestamps.
    /// Count only submitted real audio, holding through partial/whole-buffer underruns.
    fn played_frames(&self) -> Option<u64> {
        None
    }
    /// Called every UI frame while playing: devices without an audio thread of their own (Web
    /// Audio) move queued samples to the output here.
    fn pump(&mut self) {}
}

/// Opens the selected output device (`None` when there is none). Native factories are shared
/// with the bounded opening worker; browser factories stay on the user-gesture thread.
#[cfg(target_arch = "wasm32")]
pub type AudioDeviceFactory = Box<dyn Fn(&AudioOutput) -> Option<Box<dyn AudioDevice>>>;
#[cfg(not(target_arch = "wasm32"))]
pub type AudioDeviceFactory = Arc<dyn Fn(&AudioOutput) -> Option<Box<dyn AudioDevice>> + Send + Sync>;

/// Which output to open (Settings ▸ Audio): device name (empty = the system default) and the
/// 1-based device channels for left and right.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioOutput {
    pub device: String,
    pub left: u32,
    pub right: u32,
    /// Preview Sample Rate: devices that support it are opened at this rate.
    pub rate: u32,
}

impl AudioOutput {
    pub fn from_prefs(p: &effectcraft_engine::prefs::Prefs) -> AudioOutput {
        AudioOutput { device: p.audio.output_device.clone(), left: p.audio.output_left, right: p.audio.output_right, rate: p.audio.preview_sample_rate }
    }
}

/// Lock-protected sample queue between the feeder thread and the device callback.
#[derive(Default)]
pub struct AudioFeed {
    queue: Mutex<VecDeque<f32>>,
    /// Sample frames handed to the device (real audio only: underruns do not count).
    consumed: AtomicU64,
    /// Peak |sample| per channel since the last [`AudioFeed::take_peaks`] (f32 bits).
    peak: [AtomicU32; 2],
    /// The feeder reached the end of a non-looping span.
    finished: AtomicBool,
    /// A stopped preview never accepts late samples from its previous mixing operation.
    closed: AtomicBool,
    /// An asynchronously opened output cannot consume sound before the UI accepts its context.
    suspended: AtomicBool,
}

impl AudioFeed {
    /// Fill `out` (interleaved stereo) from the queue; silence where the queue runs dry.
    pub fn pull(&self, out: &mut [f32]) {
        if self.closed.load(Ordering::Acquire) || self.suspended.load(Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        let mut real = 0usize;
        let mut pk = [0.0f32; 2];
        if let Ok(mut q) = self.queue.lock() {
            if self.closed.load(Ordering::Acquire) || self.suspended.load(Ordering::Acquire) {
                out.fill(0.0);
                return;
            }
            let n = q.len().min(out.len()) & !1;
            for (i, (o, s)) in out.iter_mut().zip(q.drain(..n)).enumerate() {
                *o = s;
                pk[i & 1] = pk[i & 1].max(s.abs());
            }
            real = n;
            // Queue removal and the clock advance are one handoff: an edit must not restart
            // behind samples already handed to the device.
            self.consumed.fetch_add((real / 2) as u64, Ordering::Relaxed);
        }
        out[real..].iter_mut().for_each(|o| *o = 0.0);
        for (c, v) in pk.into_iter().enumerate() {
            // Rust 1.99 renamed `fetch_update` to `try_update`; keep the old name while the
            // workspace supports Rust 1.95 (`rust-version`).
            #[allow(deprecated)]
            let _ = self.peak[c].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| (v > f32::from_bits(old)).then_some(v.to_bits()));
        }
    }

    /// Drop what is still queued (scrubbing replaces the snippet still playing).
    pub fn clear(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.clear();
        }
    }

    /// Discard an old mix and snapshot the first unconsumed frame under the same queue lock
    /// as [`Self::pull`], so a concurrent device callback cannot leave the cursor behind.
    fn discard_pending(&self) -> Option<u64> {
        let mut q = self.queue.lock().ok()?;
        q.clear();
        Some(self.consumed())
    }

    pub fn push(&self, samples: &[f32]) {
        if let Ok(mut q) = self.queue.lock()
            && !self.closed.load(Ordering::Acquire)
        {
            q.extend(samples.iter().copied());
        }
    }

    /// Silence a stopped preview immediately; a blocked decoder may finish its last read later.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear();
        self.finished.store(true, Ordering::Release);
    }

    fn replace_current(&self, samples: &[f32], cancelled: &AtomicBool) {
        let mut queue = self.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire) {
            return;
        }
        queue.clear();
        queue.extend(samples.iter().copied());
    }

    /// Sample frames waiting in the queue.
    pub fn queued_frames(&self) -> usize {
        self.queue.lock().map(|q| q.len() / 2).unwrap_or(0)
    }

    pub fn consumed(&self) -> u64 {
        self.consumed.load(Ordering::Relaxed)
    }

    /// Peak |sample| per channel since the last call (resets them).
    pub fn take_peaks(&self) -> [f32; 2] {
        [f32::from_bits(self.peak[0].swap(0, Ordering::Relaxed)), f32::from_bits(self.peak[1].swap(0, Ordering::Relaxed))]
    }

    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed) && self.queued_frames() == 0
    }
}

/// What a preview plays, in output sample coordinates on its playback timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaySpan {
    pub start: i64,
    /// Work area [wa, wb).
    pub wa: i64,
    pub wb: i64,
    pub looping: bool,
}

impl PlaySpan {
    /// Span for comp times: start, work area [wa, wb).
    pub fn new(start: Tick, wa: Tick, wb: Tick, looping: bool, rate: u32) -> PlaySpan {
        let r = rate as i64;
        PlaySpan { start: start.to_units_floor(r), wa: wa.to_units_floor(r), wb: wb.to_units_floor(r).max(wa.to_units_floor(r).saturating_add(1)), looping }
    }
}

/// The output sample coordinate audible now: `consumed` frames played by the device minus its
/// `latency`, from the span start, wrapped into the work area when looping (clamped at its end
/// otherwise).
pub fn clock_sample(span: &PlaySpan, consumed: u64, latency: u64) -> i64 {
    // Slow previews can span more output samples than fit in a signed difference. Keep the
    // elapsed count and loop width wide until the result is back inside the span.
    let s = i128::from(span.start) + i128::from(consumed.saturating_sub(latency));
    if s < i128::from(span.wb) {
        return s as i64;
    }
    if span.looping {
        let width = (i128::from(span.wb) - i128::from(span.wa)).max(1);
        let wrapped = i128::from(span.wa) + (s - i128::from(span.wb)).rem_euclid(width);
        wrapped.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    } else {
        span.wb.saturating_sub(1)
    }
}

/// Comp time of sample index `s` at `rate` Hz.
pub fn sample_time(s: i64, rate: u32) -> Tick {
    Tick::from_units(s, rate.max(1) as i64)
}

/// The comp frame showing sample `s` (the frame whose interval contains it).
pub fn frame_of_sample(s: i64, rate: u32, fps: FrameRate) -> i64 {
    fps.frame_at(sample_time(s, rate))
}

/// Block size the feeder mixes at a time.
const BLOCK: usize = 1024;

/// Bound device-derived snippet and queue allocations, retaining ordinary PCM device rates.
fn device_rate(rate: u32) -> Result<u32, String> {
    if rate > 1_536_000 {
        return Err("audio output sample rate exceeds the preview allocation budget".into());
    }
    Ok(rate.max(8000))
}

/// A running audio preview: device + feeder thread.
pub struct AudioPlayback {
    pub feed: Arc<AudioFeed>,
    device: Box<dyn AudioDevice>,
    stop: Arc<AtomicBool>,
    /// What the mixer reads and advances: the feeder thread, or [`AudioPlayback::pump`] on wasm32
    /// (no threads).
    state: Option<Arc<Mutex<Feeder>>>,
    comp: ItemId,
    mix: u32,
    pub rate: u32,
    pub span: PlaySpan,
    timeline: PreviewRate,
}

/// The mixer's position and its view of the project.
struct Feeder {
    src: RenderSource,
    /// The next output sample index to mix (mapped to composition time by the preview rate).
    cursor: i64,
    /// Bumped when the project changes: a block mixed from an older project is dropped.
    generation: u64,
}

/// Audio kept queued ahead of the device: ~200 ms (a feeder thread tops it up continuously);
/// wasm32 tops it up once per UI frame, so it keeps ~350 ms to ride out slow frames.
fn queue_target(rate: u32) -> usize {
    if cfg!(target_arch = "wasm32") { rate as usize * 7 / 20 } else { rate as usize / 5 }
}

impl AudioPlayback {
    /// Start mixing `comp` over `span` into `device`.
    /// `mix_rate`: Settings ▸ Audio ▸ Preview Sample Rate, the rate the comp's audio is mixed
    /// at (resampled to the device's rate when they differ; 0 = the device's rate).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        device: Box<dyn AudioDevice>,
        src: RenderSource,
        comp: ItemId,
        start: Tick,
        wa: Tick,
        wb: Tick,
        looping: bool,
        mix_rate: u32,
    ) -> Result<AudioPlayback, String> {
        Self::start_at_speed(device, src, comp, start, wa, wb, looping, mix_rate, 1.0)
    }

    /// Start at a preview speed relative to composition time, without changing the device rate.
    #[allow(clippy::too_many_arguments)]
    pub fn start_at_speed(
        device: Box<dyn AudioDevice>,
        src: RenderSource,
        comp: ItemId,
        start: Tick,
        wa: Tick,
        wb: Tick,
        looping: bool,
        mix_rate: u32,
        speed: f64,
    ) -> Result<AudioPlayback, String> {
        Self::start_with_feed(device, src, comp, (start, wa, wb), looping, mix_rate, speed, Arc::new(AudioFeed::default()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_with_feed(
        mut device: Box<dyn AudioDevice>,
        src: RenderSource,
        comp: ItemId,
        timing: (Tick, Tick, Tick),
        looping: bool,
        mix_rate: u32,
        speed: f64,
        feed: Arc<AudioFeed>,
    ) -> Result<AudioPlayback, String> {
        let (start, wa, wb) = timing;
        let rate = device_rate(device.sample_rate())?;
        let mix = if mix_rate == 0 { rate } else { mix_rate.clamp(8000, 192_000) };
        let timeline = PreviewRate::new(rate, speed, start)?;
        let span = timeline.span(start, wa, wb, looping);
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(Feeder { src, cursor: span.start, generation: 0 }));
        // Open first: an output error must not leave a feeder running with the project snapshot.
        // Like audio scrubbing, outputs return before samples arrive.
        if let Err(e) = device.start(feed.clone()) {
            feed.close();
            device.stop();
            return Err(e);
        }
        if cfg!(target_arch = "wasm32") {
            // Web Audio consumes the queue in pump; there is no native feeder thread.
            let mut p = AudioPlayback { feed, device, stop, state: Some(state), comp, mix, rate, span, timeline };
            p.pump();
            return Ok(p);
        }
        // All mixing happens on the feeder thread, the first block too: reading footage for the
        // first time opens it (a FLAC or MP3 file decodes whole), which froze the UI for as long
        // as that took (#408). The device plays silence until the first block arrives, and the
        // clock doesn't count it.
        let started = {
            let (feed, stop, state) = (feed.clone(), stop.clone(), state.clone());
            FEEDERS.spawn("ec-audio-feed", move || {
                // Even a panicking source finishes this feed; the bounded registry contains
                // the unwind and a future preview can reclaim its worker slot.
                struct Finish(Arc<AudioFeed>);
                impl Drop for Finish {
                    fn drop(&mut self) {
                        self.0.finished.store(true, Ordering::Release);
                    }
                }
                let _finish = Finish(feed.clone());
                let target = queue_target(rate);
                while !stop.load(Ordering::Acquire) {
                    if feed.queued_frames() < target && !feed.finished.load(Ordering::Relaxed) {
                        feed_block(&state, comp, &feed, &span, timeline, mix);
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(4));
                    }
                }
            })
        };
        if let Err(error) = started {
            feed.close();
            device.stop();
            return Err(error);
        }
        Ok(AudioPlayback { feed, device, stop, state: Some(state), comp, mix, rate, span, timeline })
    }

    /// Every UI frame while playing: on wasm32 mix ahead into the feed (what the feeder thread
    /// does elsewhere), then let the device take what it needs.
    pub fn pump(&mut self) {
        if cfg!(target_arch = "wasm32")
            && let Some(state) = &self.state
        {
            let target = queue_target(self.rate);
            while self.feed.queued_frames() < target && !self.feed.finished.load(Ordering::Relaxed) {
                feed_block(state, self.comp, &self.feed, &self.span, self.timeline, self.mix);
            }
        }
        self.device.pump();
    }

    /// The project the sound is mixed from.
    pub fn project(&self) -> Option<Arc<Project>> {
        self.state.as_ref()?.lock().ok().map(|s| s.src.project.clone())
    }

    /// Mix from `project` from now on (the project was edited while playing, e.g. a layer's Audio
    /// switch, #2104): what is queued came from the old project, so it is dropped and mixing
    /// resumes at the first sample the device has not taken yet (also when the feeder had
    /// already mixed up to the end of a non-looping span).
    pub fn set_project(&mut self, project: Arc<Project>) {
        let Some(state) = &self.state else { return };
        let Ok(mut s) = state.lock() else { return };
        let Some(consumed) = self.feed.discard_pending() else { return };
        s.src.project = project;
        s.generation = s.generation.wrapping_add(1);
        self.feed.finished.store(false, Ordering::Relaxed);
        // The display clock clamps to the last *audible* sample. A finished non-looping
        // feeder must instead stay at the exclusive end, never replay that last sample.
        let next = i128::from(self.span.start) + i128::from(consumed);
        s.cursor = if !self.span.looping && next >= i128::from(self.span.wb) { self.span.wb } else { clock_sample(&self.span, consumed, 0) };
    }

    /// Follow an edited `project`: mixing continues from it, and the queued sound is dropped only
    /// when the edit changed what is heard ([`audio_changed`]); a transform or colour edit leaves
    /// the queue alone, so playback does not drop out.
    pub fn follow_project(&mut self, project: Arc<Project>) {
        let Some(old) = self.project() else { return };
        if audio_changed(&old, &project, self.comp) {
            self.set_project(project);
        } else if let Some(state) = &self.state
            && let Ok(mut s) = state.lock()
        {
            s.src.project = project;
        }
    }

    /// The comp sample index audible now, expressed at the device's rate.
    pub fn clock(&self) -> i64 {
        let sample = self.audible_sample();
        if self.timeline.normal() { sample } else { self.timeline.time(sample).to_units_floor(i64::from(self.rate)) }
    }

    /// Composition time under the audible output sample, including preview speed.
    pub fn clock_time(&self) -> Tick {
        self.timeline.time(self.audible_sample())
    }

    /// Timestamped devices already compensate for output latency. The clock still cannot
    /// count samples that haven't been delivered, e.g. if a driver reports through underrun.
    fn audible_sample(&self) -> i64 {
        match self.device.played_frames() {
            Some(played) => clock_sample(&self.span, played.min(self.feed.consumed()), 0),
            None => clock_sample(&self.span, self.feed.consumed(), self.device.latency_frames()),
        }
    }

    pub fn finished(&self) -> bool {
        self.feed.finished() && self.device.played_frames().is_none_or(|played| played >= self.feed.consumed())
    }

    pub fn stop(&mut self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            self.feed.close();
            self.device.stop();
            self.state = None;
        }
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether `new` sounds different from `old` for `comp`: a layer's timing, source, Audio / Solo /
/// Effects switch, Audio Levels or effects, or the same for a nested comp. Other edits (video
/// properties, names, labels) do not change the mix unless an audio expression can read them.
fn audio_changed(old: &Project, new: &Project, comp: ItemId) -> bool {
    audio_changed_inner(old, new, comp, &mut HashSet::new())
}

/// Each shared precomp is compared once per depth. A depth limit alone still visits an
/// exponentially large number of paths in a small graph of reused precomps, blocking the UI.
fn audio_changed_inner(old: &Project, new: &Project, comp: ItemId, seen: &mut HashSet<(ItemId, usize)>) -> bool {
    /// Compare one comp and its reachable audio sources, without revisiting a shared path depth.
    fn comps_differ(old: &Project, new: &Project, comp: ItemId, depth: usize, seen: &mut HashSet<(ItemId, usize)>) -> bool {
        if depth >= 16 || !seen.insert((comp, depth)) {
            return false;
        }
        let (Some(a), Some(b)) = (old.comp(comp), new.comp(comp)) else { return old.comp(comp).is_some() != new.comp(comp).is_some() };
        a.layers.len() != b.layers.len()
            || a.layers.iter().zip(&b.layers).any(|(x, y)| {
                x.id != y.id
                    || x.source != y.source
                    || x.start_time != y.start_time
                    || x.in_point != y.in_point
                    || x.out_point != y.out_point
                    || x.stretch != y.stretch
                    || x.switches.audio != y.switches.audio
                    || x.switches.solo != y.switches.solo
                    || x.switches.effects != y.switches.effects
                    || x.props.sub("audio") != y.props.sub("audio")
                    || audio_effects(x) != audio_effects(y)
                    || audio_has_expression(x)
                    || audio_has_expression(y)
                    || match &x.source {
                        LayerSource::Footage { item } => footage_differs(old, new, *item),
                        LayerSource::Comp { item } => comps_differ(old, new, *item, depth + 1, seen),
                        _ => false,
                    }
            })
    }
    /// The layer's audio effects (Effect > Audio), the only effects the mixer applies; a video effect
    /// edit leaves them as they were.
    fn audio_effects(l: &Layer) -> Vec<&PropGroup> {
        let is_audio = |g: &&PropGroup| matches!(&g.kind, GroupKind::Effect { effect } if effectcraft_engine::effects::audio_fx::is_audio_effect(effect));
        l.effects().into_iter().flat_map(|fx| fx.groups()).filter(is_audio).collect()
    }
    /// Audio expressions can read any property in any comp (including video-only effects and
    /// names). Without a complete dependency graph, keeping the old mix would be stale.
    fn audio_has_expression(l: &Layer) -> bool {
        l.switches.audio
            && (l.props.sub("audio").and_then(|g| g.get("levels")).is_some_and(|p| p.has_expression())
                || (l.switches.effects && audio_effects(l).iter().any(|g| g.enabled && g.props().any(|p| p.has_expression()))))
    }
    /// The footage item's audio availability changed (relinked, missing, no audio).
    fn footage_differs(old: &Project, new: &Project, item: ItemId) -> bool {
        let f = |p: &Project| match p.item(item).map(|i| &i.kind) {
            Some(ItemKind::Footage(f)) => Some((f.has_audio, f.missing, f.path.clone())),
            _ => None,
        };
        f(old) != f(new)
    }
    comps_differ(old, new, comp, 0, seen)
}

/// Mix one block at the feeder's cursor into the feed and move the cursor on (wrapping or
/// finishing at the work-area end). The block is mixed without holding the lock, so a project
/// change never waits for a slow mix; a block mixed from the old project is dropped.
fn feed_block(state: &Mutex<Feeder>, comp: ItemId, feed: &AudioFeed, span: &PlaySpan, timeline: PreviewRate, mix: u32) {
    let Ok((src, mut cursor, generation)) = state.lock().map(|s| (s.src.clone(), s.cursor, s.generation)) else {
        // Poisoned: nothing more can be mixed.
        feed.finished.store(true, Ordering::Relaxed);
        return;
    };
    let mut block = None;
    if cursor >= span.wb && span.looping {
        cursor = span.wa;
    }
    if cursor < span.wb {
        let n = span.wb.saturating_sub(cursor).clamp(0, BLOCK as i64) as usize;
        block = Some(if timeline.normal() {
            mix_block(&src, comp, timeline.time(cursor), n, timeline.rate(), mix)
        } else {
            timeline.mix(cursor, n, mix, |t, frames| {
                effectcraft_engine::render::audio::mix_comp(&src.project, src.footage.as_ref(), src.expr.as_deref(), comp, t, frames, mix)
            })
        });
        cursor = cursor.saturating_add(n as i64);
    }
    let Ok(mut s) = state.lock() else { return };
    if s.generation != generation {
        return;
    }
    match block {
        Some(b) => feed.push(&b),
        None => feed.finished.store(true, Ordering::Relaxed),
    }
    s.cursor = cursor;
}

/// `n` stereo frames of `comp`'s mix from comp time `t` at the device `rate`, mixed at `mix` Hz
/// (resampled when they differ).
fn mix_block(src: &RenderSource, comp: ItemId, t: Tick, n: usize, rate: u32, mix: u32) -> Vec<f32> {
    let render =
        |frames: usize, at: u32| effectcraft_engine::render::audio::mix_comp(&src.project, src.footage.as_ref(), src.expr.as_deref(), comp, t, frames, at);
    if mix == rate {
        return render(n, rate);
    }
    let m = (n as u64 * mix as u64).div_ceil(rate as u64) as usize + 1;
    resample_stereo(&render(m, mix), mix, rate, n)
}

/// Linear resampling of interleaved stereo from `from` Hz to `n` frames at `to` Hz.
pub fn resample_stereo(src: &[f32], from: u32, to: u32, n: usize) -> Vec<f32> {
    let frames = src.len() / 2;
    let mut out = Vec::with_capacity(n * 2);
    if frames == 0 {
        out.resize(n * 2, 0.0);
        return out;
    }
    let step = from as f64 / to as f64;
    for i in 0..n {
        let x = i as f64 * step;
        let a = (x.floor() as usize).min(frames - 1);
        let b = (a + 1).min(frames - 1);
        let f = (x - a as f64) as f32;
        for c in 0..2 {
            out.push(src[a * 2 + c] * (1.0 - f) + src[b * 2 + c] * f);
        }
    }
    out
}

/// VU meter state for the Audio panel: smoothed level with a falling decay and peak hold, in
/// dBFS per channel.
#[derive(Clone, Copy, Debug)]
pub struct Meter {
    pub level_db: [f32; 2],
    pub peak_db: [f32; 2],
    peak_at: [f64; 2],
    /// Clip indicators (latched until clicked / playback restarts).
    pub clipped: [bool; 2],
    last: f64,
}

impl Default for Meter {
    fn default() -> Self {
        Meter { level_db: [METER_FLOOR; 2], peak_db: [METER_FLOOR; 2], peak_at: [0.0; 2], clipped: [false; 2], last: 0.0 }
    }
}

/// Bottom of the meter scale (dB).
pub const METER_FLOOR: f32 = -48.0;
/// How long the peak marker holds (s) and how fast levels fall (dB/s).
const PEAK_HOLD: f64 = 1.5;
const FALL_DB_PER_S: f32 = 30.0;

pub fn to_db(v: f32) -> f32 {
    if v <= 1e-6 { METER_FLOOR } else { (20.0 * v.log10()).max(METER_FLOOR) }
}

impl Meter {
    /// Feed the peaks measured since the last update at wall time `now` (seconds).
    pub fn update(&mut self, peaks: [f32; 2], now: f64) {
        let dt = if self.last > 0.0 { (now - self.last).clamp(0.0, 0.5) as f32 } else { 0.0 };
        self.last = now;
        for c in 0..2 {
            let db = to_db(peaks[c]);
            self.level_db[c] = db.max(self.level_db[c] - FALL_DB_PER_S * dt);
            if db >= self.peak_db[c] || now - self.peak_at[c] > PEAK_HOLD {
                self.peak_db[c] = db.max(self.level_db[c]);
                self.peak_at[c] = now;
            }
            if peaks[c] >= 1.0 {
                self.clipped[c] = true;
            }
        }
    }

    /// Anything to animate (levels still falling)?
    pub fn active(&self) -> bool {
        self.level_db.iter().chain(self.peak_db.iter()).any(|d| *d > METER_FLOOR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn audio_fixture(footage: Arc<dyn effectcraft_engine::render::FootageSource>) -> (RenderSource, ItemId) {
        use effectcraft_engine::color::Label;
        use effectcraft_engine::project::{Comp, Footage, FootageKind, ItemKind, LayerSource, Project, build};
        use effectcraft_engine::render::cache::LayerCache;
        let mut project = Project::default();
        let media =
            Footage { path: "synthetic.wav".into(), kind: FootageKind::Audio, duration: Tick::from_seconds_f64(600.0), has_audio: true, ..Default::default() };
        let item = project.add_item("synthetic.wav", Label::SeaFoam, None, ItemKind::Footage(media));
        let mut comp = Comp::new(64, 36, FrameRate::new(30, 1), Tick::from_seconds_f64(10.0));
        comp.layers = vec![build::layer(&mut project, &comp, "synthetic.wav", LayerSource::Footage { item }, (0, 0), None)].into();
        let cid = project.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.into()));
        (
            RenderSource {
                project: Arc::new(project),
                footage,
                expr: None,
                layer_cache: Arc::new(LayerCache::default()),
                gpu: None,
                gpu_display: false,
                disk: None,
            },
            cid,
        )
    }

    #[test]
    fn clock_follows_consumed_frames_and_loops() {
        let span = PlaySpan { start: 4800, wa: 0, wb: 48000, looping: true };
        assert_eq!(clock_sample(&span, 0, 0), 4800);
        // Latency holds the clock back until the device has played through its buffer.
        assert_eq!(clock_sample(&span, 512, 1024), 4800);
        assert_eq!(clock_sample(&span, 2048, 1024), 4800 + 1024);
        // Wrap at the work-area end.
        assert_eq!(clock_sample(&span, 48000 - 4800 + 100, 0), 100);
        let once = PlaySpan { looping: false, ..span };
        assert_eq!(clock_sample(&once, 100_000, 0), 47999);
    }

    #[test]
    fn slow_preview_clocks_do_not_overflow_a_wide_output_span() {
        let span = PlaySpan { start: 0, wa: i64::MIN, wb: i64::MAX, looping: true };
        assert_eq!(clock_sample(&span, u64::MAX, 0), 0);
        assert_eq!(clock_sample(&PlaySpan { looping: false, ..span }, u64::MAX, 0), i64::MAX - 1);
    }

    #[test]
    fn frame_mapping_matches_comp_frames() {
        let fps = FrameRate::new(30, 1);
        // 48 kHz at 30 fps: 1600 samples per frame.
        assert_eq!(frame_of_sample(0, 48000, fps), 0);
        assert_eq!(frame_of_sample(1599, 48000, fps), 0);
        assert_eq!(frame_of_sample(1600, 48000, fps), 1);
        assert_eq!(frame_of_sample(48000 * 2, 48000, fps), 60);
        let span = PlaySpan::new(Tick::from_seconds_f64(1.0), Tick::ZERO, Tick::from_seconds_f64(2.0), true, 48000);
        assert_eq!((span.start, span.wa, span.wb), (48000, 0, 96000));
        // 29.97: frame boundaries are fractional in samples.
        let ntsc = FrameRate::new(30000, 1001);
        assert_eq!(frame_of_sample(1601, 48000, ntsc), 0);
        assert_eq!(frame_of_sample(1602, 48000, ntsc), 1);
    }

    #[test]
    fn extreme_audio_clock_counts_and_spans_do_not_overflow() {
        let span = PlaySpan { start: i64::MAX - 1, wa: i64::MIN, wb: i64::MAX, looping: true };
        assert_eq!(clock_sample(&span, u64::MAX, 0), i64::MAX - 1);
        assert_eq!(clock_sample(&PlaySpan { looping: false, ..span }, u64::MAX, 0), i64::MAX - 1);
        assert_eq!(clock_sample(&PlaySpan { start: i64::MIN, wa: i64::MIN, wb: i64::MIN, looping: false }, 0, 0), i64::MIN);
        let once = PlaySpan::new(Tick::MAX, Tick::MAX, Tick::MAX, false, u32::MAX);
        assert!(once.wb >= once.wa);
    }

    #[test]
    fn feed_counts_real_frames_and_peaks() {
        let f = AudioFeed::default();
        f.push(&[0.5, -0.25, 0.1, 0.9]);
        let mut out = [1.0f32; 8];
        f.pull(&mut out);
        assert_eq!(out, [0.5, -0.25, 0.1, 0.9, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(f.consumed(), 2);
        assert_eq!(f.take_peaks(), [0.5, 0.9]);
        assert_eq!(f.take_peaks(), [0.0, 0.0]);
    }

    #[test]
    fn stopped_feed_never_accepts_late_mixer_samples() {
        let feed = AudioFeed::default();
        feed.push(&[0.5; 8]);
        feed.close();
        feed.push(&[0.9; 8]);
        feed.clear();
        feed.push(&[0.7; 8]);
        let mut out = [1.0; 8];
        feed.pull(&mut out);
        assert_eq!(out, [0.0; 8]);
        assert_eq!(feed.queued_frames(), 0);
        assert_eq!(feed.consumed(), 0);
        assert!(feed.finished());
    }

    #[test]
    fn unreasonable_audio_device_rates_are_rejected_before_opening_outputs() {
        use effectcraft_engine::render::NoFootage;
        struct Device(Arc<AtomicBool>);
        impl AudioDevice for Device {
            fn sample_rate(&self) -> u32 {
                u32::MAX
            }
            fn start(&mut self, _: Arc<AudioFeed>) -> Result<(), String> {
                self.0.store(true, Ordering::Relaxed);
                Ok(())
            }
            fn stop(&mut self) {}
        }
        let opened = Arc::new(AtomicBool::new(false));
        assert!(AudioScrub::open(Box::new(Device(opened.clone())), 0.0).is_err());
        let (source, comp) = audio_fixture(Arc::new(NoFootage));
        assert!(AudioPlayback::start(Box::new(Device(opened.clone())), source, comp, Tick::ZERO, Tick::ZERO, Tick::from_seconds_f64(1.0), true, 0).is_err());
        assert!(!opened.load(Ordering::Relaxed));
        assert_eq!(device_rate(0).unwrap(), 8000);
        assert_eq!(device_rate(192_000).unwrap(), 192_000);
        assert_eq!(device_rate(1_536_000).unwrap(), 1_536_000);
    }

    #[test]
    fn device_timestamps_drive_preview_and_final_audio_drains_before_finishing() {
        struct Device(Option<u64>);
        impl AudioDevice for Device {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn start(&mut self, _: Arc<AudioFeed>) -> Result<(), String> {
                Ok(())
            }
            fn stop(&mut self) {}
            fn latency_frames(&self) -> u64 {
                480
            }
            fn played_frames(&self) -> Option<u64> {
                self.0
            }
        }
        let feed = Arc::new(AudioFeed::default());
        feed.consumed.store(2000, Ordering::Relaxed);
        feed.finished.store(true, Ordering::Relaxed);
        let mut playback = AudioPlayback {
            feed,
            device: Box::new(Device(Some(1750))),
            stop: Arc::new(AtomicBool::new(false)),
            state: None,
            comp: ItemId(0),
            mix: 48_000,
            timeline: PreviewRate::new(48_000, 1.0, Tick::ZERO).unwrap(),
            rate: 48_000,
            span: PlaySpan { start: 4800, wa: 0, wb: 48_000, looping: false },
        };
        assert_eq!(playback.clock(), 6550, "timestamp position already accounts for device latency");
        assert!(!playback.finished(), "queued PCM is still audible after its final callback");
        playback.device = Box::new(Device(Some(2000)));
        assert!(playback.finished());
        playback.span = PlaySpan { start: 47_000, wa: 0, wb: 48_000, looping: true };
        assert_eq!(playback.clock(), 1000, "cumulative timestamps retain work-area wrapping");
        playback.device = Box::new(Device(None));
        assert_eq!(playback.clock(), 520, "legacy devices retain consumed-minus-latency behavior");
        assert!(playback.finished());

        // The speed mapping must use played frames directly when the device measures them.
        playback.timeline = PreviewRate::new(48_000, 2.0, Tick::ZERO).unwrap();
        playback.span = PlaySpan { start: 0, ..playback.span };
        playback.device = Box::new(Device(Some(1750)));
        assert_eq!(playback.clock_time(), Tick::from_units(3500, 48_000));
        playback.device = Box::new(Device(None));
        assert_eq!(playback.clock_time(), Tick::from_units(3040, 48_000));
        playback.device = Box::new(Device(Some(u64::MAX)));
        assert_eq!(playback.clock_time(), Tick::from_units(4000, 48_000), "cannot advance through samples never submitted");
    }

    /// #408: starting a preview with sound returns at once even when reading the footage takes
    /// long (the first read of a long FLAC decodes all of it): the first block was mixed on the
    /// calling (UI) thread. The sound arrives from the feeder thread, and the clock waits for it.
    #[test]
    fn starting_audio_does_not_wait_for_slow_footage() {
        use effectcraft_engine::project::Footage;
        use effectcraft_engine::render::FootageSource;
        use std::time::{Duration, Instant};

        /// Footage audio that takes `delay` to read the first time (then a constant 0.5).
        struct Slow {
            delay: Duration,
            opened: Mutex<bool>,
        }
        impl FootageSource for Slow {
            fn frame(&self, _: ItemId, _: &Footage, _: Tick) -> Option<Arc<effectcraft_engine::raster::Image>> {
                None
            }
            fn audio(&self, _: ItemId, _: &Footage, _: Tick, frames: usize, _: u32) -> Option<Vec<f32>> {
                let mut opened = self.opened.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !*opened {
                    std::thread::sleep(self.delay);
                    *opened = true;
                }
                Some(vec![0.5; frames * 2])
            }
        }
        /// An output that only takes the feed.
        struct Device;
        impl AudioDevice for Device {
            fn sample_rate(&self) -> u32 {
                48000
            }
            fn start(&mut self, _: Arc<AudioFeed>) -> Result<(), String> {
                Ok(())
            }
            fn stop(&mut self) {}
        }

        let (src, cid) = audio_fixture(Arc::new(Slow { delay: Duration::from_secs(2), opened: Mutex::new(false) }));
        let t = Instant::now();
        let mut playback =
            AudioPlayback::start(Box::new(Device), src, cid, Tick::ZERO, Tick::ZERO, Tick::from_seconds_f64(10.0), true, 0).expect("the preview starts");
        assert!(t.elapsed() < Duration::from_secs(1), "start waited {:?} for the footage", t.elapsed());
        assert_eq!(playback.clock(), 0, "the clock waits for the sound");
        // The feeder thread delivers it once the footage is open.
        while playback.feed.queued_frames() == 0 {
            assert!(t.elapsed() < Duration::from_secs(30), "the feeder never delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out = [0.0f32; 8];
        playback.feed.pull(&mut out);
        assert_eq!(out, [0.5; 8]);
        playback.stop();
    }

    /// #2104: muting a layer while the preview plays silences it: the queued sound is dropped
    /// and everything mixed afterwards comes from the edited project.
    #[test]
    fn muting_a_layer_while_playing_silences_the_preview() {
        use effectcraft_engine::color::Label;
        use effectcraft_engine::project::{Comp, Footage, FootageKind, ItemKind, LayerSource, build};
        use effectcraft_engine::render::FootageSource;
        use effectcraft_engine::render::cache::LayerCache;
        use std::time::{Duration, Instant};

        /// Footage audio that is a constant 0.5.
        struct Steady;
        impl FootageSource for Steady {
            fn frame(&self, _: ItemId, _: &Footage, _: Tick) -> Option<Arc<effectcraft_engine::raster::Image>> {
                None
            }
            fn audio(&self, _: ItemId, _: &Footage, _: Tick, frames: usize, _: u32) -> Option<Vec<f32>> {
                Some(vec![0.5; frames * 2])
            }
        }
        struct Device;
        impl AudioDevice for Device {
            fn sample_rate(&self) -> u32 {
                48000
            }
            fn start(&mut self, _: Arc<AudioFeed>) -> Result<(), String> {
                Ok(())
            }
            fn stop(&mut self) {}
        }

        let mut p = Project::default();
        let footage =
            Footage { path: "tone.flac".into(), kind: FootageKind::Audio, duration: Tick::from_seconds_f64(60.0), has_audio: true, ..Default::default() };
        let item = p.add_item("tone.flac", Label::SeaFoam, None, ItemKind::Footage(footage));
        let mut comp = Comp::new(64, 36, FrameRate::new(30, 1), Tick::from_seconds_f64(10.0));
        let layer = build::layer(&mut p, &comp, "tone.flac", LayerSource::Footage { item }, (0, 0), None);
        comp.layers = vec![layer].into();
        let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.into()));
        let mut project = Arc::new(p);
        let src = RenderSource {
            project: project.clone(),
            footage: Arc::new(Steady),
            expr: None,
            layer_cache: Arc::new(LayerCache::default()),
            gpu: None,
            gpu_display: false,
            disk: None,
        };
        let mut playback =
            AudioPlayback::start(Box::new(Device), src, cid, Tick::ZERO, Tick::ZERO, Tick::from_seconds_f64(10.0), true, 0).expect("the preview starts");
        let t = Instant::now();
        while playback.feed.queued_frames() == 0 {
            assert!(t.elapsed() < Duration::from_secs(30), "the feeder never delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Mute the layer while the sound plays.
        if let Some(c) = Arc::make_mut(&mut project).comp_mut(cid) {
            c.layers[0].switches.audio = false;
        }
        playback.set_project(project.clone());
        assert!(playback.project().is_some_and(|p| Arc::ptr_eq(&p, &project)));
        // The feeder tops the queue up again, now from the muted project.
        while playback.feed.queued_frames() == 0 {
            assert!(t.elapsed() < Duration::from_secs(30), "the feeder never delivered");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out = vec![1.0f32; playback.feed.queued_frames() * 2];
        playback.feed.pull(&mut out);
        assert!(out.iter().all(|v| *v == 0.0), "the muted layer still plays");
        playback.stop();
    }

    /// #2104: only edits that change the mix drop the queued sound.
    #[test]
    fn only_audible_edits_change_the_audio() {
        use effectcraft_engine::color::Label;
        use effectcraft_engine::project::{Comp, Footage, FootageKind, build};

        let mut p = Project::default();
        let footage =
            Footage { path: "tone.flac".into(), kind: FootageKind::Audio, duration: Tick::from_seconds_f64(60.0), has_audio: true, ..Default::default() };
        let item = p.add_item("tone.flac", Label::SeaFoam, None, ItemKind::Footage(footage));
        let mut comp = Comp::new(64, 36, FrameRate::new(30, 1), Tick::from_seconds_f64(10.0));
        let layer = build::layer(&mut p, &comp, "tone.flac", LayerSource::Footage { item }, (0, 0), None);
        comp.layers = vec![layer].into();
        let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.into()));
        let old = p;
        // A video-only edit: the layer is hidden, its name and label change.
        let mut video = old.clone();
        if let Some(l) = video.comp_mut(cid).and_then(|c| c.layers.first_mut()) {
            l.switches.video = false;
            l.name = "renamed".into();
        }
        assert!(!audio_changed(&old, &video, cid), "a video edit must not drop the sound");
        // Muting, solo and a moved in point do change it.
        for edit in 0..3 {
            let mut edited = old.clone();
            if let Some(l) = edited.comp_mut(cid).and_then(|c| c.layers.first_mut()) {
                match edit {
                    0 => l.switches.audio = false,
                    1 => l.switches.solo = true,
                    _ => l.in_point = Tick::from_seconds_f64(1.0),
                }
            }
            assert!(audio_changed(&old, &edited, cid), "audible edit {edit} must be followed");
        }
    }

    /// #2104: a video effect edit leaves the mix alone, an audio effect changes it.
    #[test]
    fn only_audio_effects_change_the_audio() {
        use effectcraft_engine::color::Label;
        use effectcraft_engine::project::build::{self, Ids};
        use effectcraft_engine::project::{Comp, Footage, FootageKind};

        let mut p = Project::default();
        let footage =
            Footage { path: "tone.flac".into(), kind: FootageKind::Audio, duration: Tick::from_seconds_f64(60.0), has_audio: true, ..Default::default() };
        let item = p.add_item("tone.flac", Label::SeaFoam, None, ItemKind::Footage(footage));
        let mut comp = Comp::new(64, 36, FrameRate::new(30, 1), Tick::from_seconds_f64(10.0));
        let layer = build::layer(&mut p, &comp, "tone.flac", LayerSource::Footage { item }, (0, 0), None);
        comp.layers = vec![layer].into();
        let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.into()));
        let with_effect = |id: &str| {
            let mut edited = p.clone();
            let spec = effectcraft_engine::effects::find(id).expect("the effect exists");
            let mut next = edited.next_id;
            let g = effectcraft_engine::effects::instantiate(spec, &mut Ids(&mut next), spec.name, [64.0, 36.0]);
            edited.next_id = next;
            if let Some(fx) = edited.comp_mut(cid).and_then(|c| c.layers.first_mut()).and_then(|l| l.props.sub_mut("effects")) {
                fx.children.push(g.into());
            }
            edited
        };
        assert!(!audio_changed(&p, &with_effect("ec.blur.gaussian"), cid), "a video effect must not drop the sound");
        assert!(audio_changed(&p, &with_effect("ec.audio.backwards"), cid), "an audio effect must be followed");
    }

    #[test]
    fn stopping_audio_returns_before_a_blocked_decoder_and_discards_its_late_samples() {
        use effectcraft_engine::project::Footage;
        use effectcraft_engine::render::FootageSource;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        struct Blocked {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl FootageSource for Blocked {
            fn frame(&self, _: ItemId, _: &Footage, _: Tick) -> Option<Arc<effectcraft_engine::raster::Image>> {
                None
            }
            fn audio(&self, _: ItemId, _: &Footage, _: Tick, frames: usize, _: u32) -> Option<Vec<f32>> {
                self.entered.send(()).unwrap();
                self.release.lock().unwrap().recv_timeout(Duration::from_secs(30)).unwrap();
                Some(vec![0.5; frames * 2])
            }
        }
        struct Device(Arc<AtomicBool>);
        impl AudioDevice for Device {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn start(&mut self, _: Arc<AudioFeed>) -> Result<(), String> {
                Ok(())
            }
            fn stop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let source = Arc::new(Blocked { entered: entered_tx, release: Mutex::new(release_rx) });
        let retained = Arc::downgrade(&source);
        let (src, cid) = audio_fixture(source);
        let stopped = Arc::new(AtomicBool::new(false));
        let mut playback =
            AudioPlayback::start(Box::new(Device(stopped.clone())), src, cid, Tick::ZERO, Tick::ZERO, Tick::from_seconds_f64(10.0), true, 0).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        playback.stop();
        assert!(stopped.load(Ordering::Relaxed));
        assert!(retained.upgrade().is_some(), "stop returned while the decoder is still gated, rather than joining it");
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while retained.upgrade().is_some() {
            assert!(Instant::now() < deadline, "stopped decoder retained its source");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(playback.feed.queued_frames(), 0);
        let mut out = [1.0; 8];
        playback.feed.pull(&mut out);
        assert_eq!(out, [0.0; 8], "the final in-flight block cannot restart stopped sound");
    }

    #[test]
    fn failed_audio_device_start_releases_project_without_leaking_a_feeder() {
        use effectcraft_engine::project::Project;
        use effectcraft_engine::render::{NoFootage, cache::LayerCache};
        use std::sync::atomic::AtomicUsize;

        struct Rejected {
            feed: Arc<Mutex<Option<Arc<AudioFeed>>>>,
            stops: Arc<AtomicUsize>,
        }
        impl AudioDevice for Rejected {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn start(&mut self, feed: Arc<AudioFeed>) -> Result<(), String> {
                *self.feed.lock().unwrap() = Some(feed);
                Err("synthetic output unavailable".into())
            }
            fn stop(&mut self) {
                *self.feed.lock().unwrap() = None;
                self.stops.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Repeated device failures must not accumulate workers or retained project snapshots.
        for _ in 0..3 {
            let project = Arc::new(Project::default());
            let retained = Arc::downgrade(&project);
            let src = RenderSource {
                project,
                footage: Arc::new(NoFootage),
                expr: None,
                layer_cache: Arc::new(LayerCache::default()),
                gpu: None,
                gpu_display: false,
                disk: None,
            };
            let feed = Arc::new(Mutex::new(None));
            let stops = Arc::new(AtomicUsize::new(0));
            let error = AudioPlayback::start(
                Box::new(Rejected { feed: feed.clone(), stops: stops.clone() }),
                src,
                ItemId(1),
                Tick::ZERO,
                Tick::ZERO,
                Tick::from_seconds_f64(10.0),
                true,
                0,
            )
            .err();
            assert_eq!(error.as_deref(), Some("synthetic output unavailable"));
            assert!(retained.upgrade().is_none(), "a rejected preview retained its project in an orphan feeder");
            assert!(feed.lock().unwrap().is_none(), "partially opened output was not stopped");
            assert_eq!(stops.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn meter_decays_and_holds_peaks() {
        let mut m = Meter::default();
        m.update([1.0, 0.5], 1.0);
        assert!((m.level_db[0] - 0.0).abs() < 1e-4 && (m.level_db[1] + 6.0206).abs() < 1e-3);
        assert!(m.clipped[0] && !m.clipped[1]);
        m.update([0.0, 0.0], 1.1);
        assert!((m.level_db[0] + 3.0).abs() < 1e-3, "{}", m.level_db[0]);
        assert_eq!(m.peak_db[0], 0.0, "peak holds");
        // After the hold time the peak marker follows the falling level.
        m.update([0.0, 0.0], 3.0);
        assert!(m.peak_db[0] < -10.0, "{}", m.peak_db[0]);
    }
}

#[cfg(test)]
#[path = "audio/live_tests.rs"]
mod live_tests;
