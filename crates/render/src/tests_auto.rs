//! Backend::Auto's per-comp CPU / GPU choice (`auto.rs`), with a mock accelerator.

use std::sync::atomic::{AtomicUsize, Ordering};

use effectcraft_color::Label;
use effectcraft_project::build;
use effectcraft_project::{Comp, ItemId, ItemKind, LayerSource, Project, Solid};
use effectcraft_time::{FrameRate, Tick};

use crate::{Accelerator, AutoKey, AutoPick, Backend, NoFootage, RenderOpts, Renderer};

/// An accelerator that takes `delay` per frame (or declines with `handle = false`) and keeps
/// Auto timing history.
struct TimedAccel {
    delay: std::time::Duration,
    handle: bool,
    calls: AtomicUsize,
    pick: AutoPick,
}

impl TimedAccel {
    fn new(ms: u64, handle: bool) -> TimedAccel {
        TimedAccel { delay: std::time::Duration::from_millis(ms), handle, calls: Default::default(), pick: Default::default() }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Accelerator for TimedAccel {
    fn name(&self) -> String {
        "timed".into()
    }
    fn comp_frame(&self, _r: &Renderer, _comp: ItemId, _t: Tick) -> Option<crate::Image> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        // The centre of the comp, as the CPU draws it (a red solid).
        self.handle.then(|| {
            let mut img = crate::Image::new(200, 100);
            img.set(100, 50, [1.0, 0.0, 0.0, 1.0]);
            img
        })
    }
    fn supports_effect(&self, _id: &str) -> bool {
        false
    }
    fn effects(&self, _chain: &[crate::FxStep], _buf: &crate::Buf, _levels: Option<f32>) -> Option<crate::Buf> {
        None
    }
    fn auto_pick(&self) -> Option<&AutoPick> {
        Some(&self.pick)
    }
}

fn project() -> (Project, ItemId) {
    let mut p = Project::default();
    p.settings.gpu_acceleration = true;
    let mut comp = Comp::new(200, 100, FrameRate::FPS_30, Tick::from_seconds_f64(2.0));
    let sid = p.add_item("Solid", Label::Red, None, ItemKind::Solid(Solid { color: [1.0, 0.0, 0.0], width: 50, height: 50, pixel_aspect: 1.0 }));
    let l = build::layer(&mut p, &comp, "Solid", LayerSource::Solid { item: sid }, (50, 50), None);
    comp.layers.push(l);
    let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.into()));
    (p, cid)
}

/// Render `n` frames with `backend`; how many the accelerator was asked for.
fn frames(p: &Project, cid: ItemId, a: &TimedAccel, backend: Backend, n: usize) -> usize {
    let before = a.calls();
    for _ in 0..n {
        let mut r = Renderer::new(p, &NoFootage, RenderOpts { backend, ..Default::default() });
        r.accel = Some(a);
        let img = r.comp_frame(cid, Tick::ZERO);
        // Whichever compositor ran, the frame is the same.
        assert!(img.get(100, 50)[0] > 0.99 && img.get(100, 50)[3] > 0.99);
    }
    a.calls() - before
}

#[test]
fn auto_backend_moves_light_comps_to_the_cpu() {
    // A light comp on a slow accelerator: after the warm-up (three frames on
    // each side) Auto renders on the CPU, re-measuring the accelerator now and then.
    let (p, cid) = project();
    // Several times the CPU's frame time (unoptimised test builds are slow).
    let t0 = std::time::Instant::now();
    for _ in 0..3 {
        Renderer::new(&p, &NoFootage, RenderOpts::default()).comp_frame(cid, Tick::ZERO);
    }
    let cpu_ms = t0.elapsed().as_millis() as u64 / 3;
    let slow = TimedAccel::new((cpu_ms * 5).max(20), true);
    let n = 6 + 2 * AutoPick::REPROBE as usize;
    let asked = frames(&p, cid, &slow, Backend::Auto, n);
    assert!((3..=5).contains(&asked), "asked the slow accelerator {asked} times in {n} frames");
    let s = slow.pick.stats(AutoKey::new(cid, 1.0, false)).unwrap();
    assert!(s.gpu_ms.unwrap() > s.cpu_ms.unwrap(), "{s:?}");
    // Backend::Gpu ignores the history; Software Only never asks.
    assert_eq!(frames(&p, cid, &slow, Backend::Gpu, 3), 3);
    let mut sw = p.clone();
    sw.settings.gpu_acceleration = false;
    assert_eq!(frames(&sw, cid, &slow, Backend::Auto, 3), 0);
}

#[test]
fn auto_backend_keeps_fast_accelerators() {
    // Verify the renderer follows a warmed, faster accelerator. A zero-delay mock's measured
    // speed relative to a tiny CPU frame depends on scheduling during concurrent tests.
    let (p, cid) = project();
    let fast = TimedAccel::new(0, true);
    let key = AutoKey::new(cid, 1.0, false);
    for _ in 0..AutoPick::WARMUP {
        fast.pick.record(key, false, 1000.0);
        fast.pick.record(key, true, 0.1);
    }
    let asked = frames(&p, cid, &fast, Backend::Auto, 40);
    assert_eq!(asked, 40);
}

#[test]
fn auto_pick_keeps_fast_accelerators_after_warmup() {
    let pick = AutoPick::default();
    let key = AutoKey::new(ItemId(7), 1.0, false);
    let mut asked = 0;
    for _ in 0..40 {
        let gpu = pick.choose(key);
        asked += usize::from(gpu);
        pick.record(key, gpu, if gpu { 1.0 } else { 5.0 });
    }
    assert_eq!(asked, 40 - AutoPick::WARMUP as usize);
}

#[test]
fn auto_backend_falls_back_when_the_accelerator_declines() {
    let (p, cid) = project();
    let declining = TimedAccel::new(0, false);
    let n = 2 * AutoPick::REPROBE as usize;
    let asked = frames(&p, cid, &declining, Backend::Auto, n);
    // Asked first, then only on the periodic re-probes.
    assert!((1..=4).contains(&asked), "asked {asked} times in {n} frames");
}

#[test]
fn auto_pick_follows_changing_costs() {
    let pick = AutoPick::default();
    let key = AutoKey::new(ItemId(7), 0.5, true);
    let cpu = 5.0;
    let mut gpu = 10.0;
    let (mut early, mut late) = (0, 0);
    for frame in 0..400 {
        // The GPU gets faster halfway (say, its uploads became cached).
        if frame == 200 {
            gpu = 1.0;
        }
        let g = pick.choose(key);
        pick.record(key, g, if g { gpu } else { cpu });
        if (100..200).contains(&frame) && g {
            early += 1;
        }
        if frame >= 300 && g {
            late += 1;
        }
    }
    assert!(early <= 3, "{early} of 100 frames on the slower GPU");
    assert!(late >= 97, "{late} of 100 frames on the faster GPU");
    let s = pick.stats(key).unwrap();
    assert!(s.gpu_ms.unwrap() < 2.0 && s.cpu_ms.unwrap() > 4.0, "{s:?}");
    // Keys are separate per comp, scale and path.
    assert!(pick.stats(AutoKey::new(ItemId(7), 1.0, true)).is_none());
    assert!(pick.stats(AutoKey::new(ItemId(7), 0.5, false)).is_none());
}

#[test]
fn preview_defers_losing_cpu_calibration_and_resumes_it_when_paused() {
    let key = AutoKey::new(ItemId(7), 1.0, true);
    for warmed in [false, true] {
        let pick = AutoPick::default();
        if warmed {
            for _ in 0..AutoPick::WARMUP {
                pick.record(key, false, 50.0);
                pick.record(key, true, 2.0);
            }
        }
        // Several reprobe periods of visible video must not insert an expensive CPU frame.
        for _ in 0..3 * AutoPick::REPROBE {
            assert!(pick.choose_for_preview(key));
            pick.record(key, true, 2.0);
        }
        for _ in 0..AutoPick::REPROBE + 2 * AutoPick::WARMUP {
            let gpu = pick.choose(key);
            pick.record(key, gpu, if gpu { 2.0 } else { 50.0 });
        }
        assert!(pick.stats(key).unwrap().cpu_frames >= AutoPick::WARMUP, "paused work still measures both paths");
        for _ in 0..3 * AutoPick::REPROBE {
            assert!(pick.choose_for_preview(key));
            pick.record(key, true, 2.0);
        }
    }
}

#[test]
fn preview_retains_known_cpu_winners_and_recovers_after_gpu_declines() {
    let key = AutoKey::new(ItemId(7), 1.0, true);
    let pick = AutoPick::default();
    for _ in 0..AutoPick::WARMUP {
        pick.record(key, false, 1.0);
        pick.record(key, true, 20.0);
    }
    let mut cpu = 0;
    for _ in 0..2 * AutoPick::REPROBE {
        let gpu = pick.choose_for_preview(key);
        cpu += usize::from(!gpu);
        pick.record(key, gpu, if gpu { 20.0 } else { 1.0 });
    }
    assert!(cpu >= 90, "a measured faster CPU still wins: {cpu} frames");
    assert!(cpu < 2 * AutoPick::REPROBE as usize, "GPU recovery probes remain available");

    let pick = AutoPick::default();
    pick.declined(key);
    assert!(!pick.choose_for_preview(key), "a declined GPU must fall back");
    let mut last_gpu = 0;
    for frame in 0..240 {
        let gpu = pick.choose_for_preview(key);
        pick.record(key, gpu, if gpu { 1.0 } else { 5.0 });
        if frame >= 190 && gpu {
            last_gpu += 1;
        }
    }
    assert_eq!(last_gpu, 50, "successful GPU probes recover without stopping playback");
}

#[test]
fn preview_adapts_to_real_gpu_slowdowns_and_later_recovery() {
    let key = AutoKey::new(ItemId(7), 1.0, true);
    let pick = AutoPick::default();
    for _ in 0..AutoPick::WARMUP {
        pick.record(key, false, 5.0);
        pick.record(key, true, 1.0);
    }
    let mut late_cpu = 0;
    for frame in 0..100 {
        let gpu = pick.choose_for_preview(key);
        pick.record(key, gpu, if gpu { 100.0 } else { 5.0 });
        if frame >= 50 && !gpu {
            late_cpu += 1;
        }
    }
    assert!(late_cpu >= 47, "real GPU costs still move work to the CPU");
    let mut late_gpu = 0;
    for frame in 0..300 {
        let gpu = pick.choose_for_preview(key);
        pick.record(key, gpu, if gpu { 0.5 } else { 5.0 });
        if frame >= 250 && gpu {
            late_gpu += 1;
        }
    }
    assert_eq!(late_gpu, 50, "recovery follows improved GPU measurements");
}

#[test]
fn preview_policy_does_not_change_readback_backend_calibration() {
    let key = AutoKey::new(ItemId(7), 1.0, false);
    let normal = AutoPick::default();
    let preview = AutoPick::default();
    for _ in 0..200 {
        let a = normal.choose(key);
        let b = preview.choose_for_preview(key);
        assert_eq!(a, b);
        for pick in [&normal, &preview] {
            pick.record(key, a, if a { 2.0 } else { 50.0 });
        }
    }
}

#[test]
fn deferred_timings_cannot_restore_reset_or_declined_backend_history() {
    let pick = AutoPick::default();
    let key = AutoKey::new(ItemId(7), 1.0, true);
    assert!(pick.choose_for_preview(key));
    let old = pick.timing_epoch().unwrap();
    pick.reset();
    assert!(pick.choose_for_preview(key)); // Reuse the same key in the new project/history.
    pick.record_deferred(key, &old, 100.0);
    assert_eq!(pick.stats(key).unwrap().gpu_frames, 0);
    let current = pick.timing_epoch().unwrap();
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
        pick.record_deferred(key, &current, invalid);
        pick.record(key, false, invalid);
    }
    assert_eq!(pick.stats(key).unwrap().gpu_frames, 0);
    assert_eq!(pick.stats(key).unwrap().cpu_frames, 0);
    for _ in 0..2 {
        pick.record_deferred(key, &current, 2.0);
    }
    assert_eq!(pick.stats(key).unwrap().gpu_ms, Some(2.0));
    pick.declined(key);
    pick.record_deferred(key, &current, 0.1);
    let stats = pick.stats(key).unwrap();
    assert!(stats.declined && stats.gpu_ms.is_none(), "an earlier completion must not undo a later GPU decline");
}

#[test]
fn deferred_timing_epoch_changes_when_backend_history_is_bounded() {
    let pick = AutoPick::default();
    let key = AutoKey::new(ItemId(0), 1.0, true);
    pick.choose_for_preview(key);
    let old = pick.timing_epoch().unwrap();
    for comp in 1..1100 {
        pick.choose_for_preview(AutoKey::new(ItemId(comp), 1.0, true));
    }
    pick.choose_for_preview(key);
    pick.record_deferred(key, &old, 100.0);
    assert_eq!(pick.stats(key).unwrap().gpu_frames, 0);
}
