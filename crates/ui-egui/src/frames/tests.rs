use super::*;

#[test]
fn preview_capacity_includes_mips_and_the_gpu_budget() {
    let f = Frames::default();
    assert_eq!(rgba8_texture_bytes(2560, 1440, 12), 19_660_652);
    assert_eq!(rgba8_texture_bytes(1, 8, 4), 60);
    assert_eq!(rgba8_texture_bytes(5, 3, 3), 72);
    assert_eq!(rgba8_texture_bytes(0, 10, 32), 0);
    assert!(rgba8_texture_bytes(u32::MAX, u32::MAX, u32::MAX) >= 4);
    assert_eq!(f.preview_capacity(2560, 1440, true), 49);
    assert_eq!(f.preview_capacity(2560, 1440, false), 196);
    f.cache.lock().unwrap().gpu_out_of_memory();
    assert_eq!(f.preview_capacity(2560, 1440, true), 24, "OOM backoff also changes the playback wait range");
    f.set_budget(120);
    assert_eq!(f.preview_capacity(1, 8, true), 1);
    assert_eq!(f.preview_capacity(1, 8, false), 3);
    f.set_budget(0);
    assert_eq!(f.preview_capacity(u32::MAX, u32::MAX, true), 1);
}

#[test]
fn held_audio_uses_the_reachable_prefetch_window_even_when_preview_is_slow() {
    use crate::EffectcraftApp;
    use crate::state::{FrameWindow, PlaybackPass};
    use effectcraft_engine::Session;
    use serde_json::json;

    for capacity in [1usize, 2, 4] {
        let mut session = Session::default();
        session.execute("comp.new", json!({"width": 8, "height": 8, "duration": 10, "frameRate": 120})).unwrap();
        session.execute("layer.newNull", json!({})).unwrap();
        session.execute("effect.apply", json!({"effect": "ec.audio.tone"})).unwrap();
        session
            .execute(
                "playback.settings.set",
                json!({"shortcut": "spacebar", "current": "spacebar", "includeVideo": true, "includeAudio": true,
                       "cacheBeforePlayback": false, "range": "entireDuration", "playFrom": "rangeStart", "loop": true,
                       "frameRate": 120, "skip": 0, "resolution": "full"}),
            )
            .unwrap();
        let mut app = EffectcraftApp::new(session);
        app.frames.set_remote(Some(Arc::new(Idle)));
        // The usable frame count reserves 10% of the raw cache budget.
        app.frames.set_budget((capacity * 8 * 8 * 4 * 10).div_ceil(9));
        app.play(0.0);
        assert!(app.playback.audio_held, "the real video/audio preview waits for its cache");
        for frame in 0..20 {
            app.playback.frame_shown(frame as f64 / 60.0);
        }
        assert!(!app.playback.keeps_up(0.35), "60 displayed fps is below the requested 120 fps");
        let cid = app.session.active_comp_id().unwrap();
        let comp = app.session.project.comp_arc(cid).unwrap();
        let fit = app.frames_that_fit(&comp, 1.0);
        assert_eq!(fit, capacity as i64);
        let plan = app.playback.plan.unwrap();
        let ctx = egui::Context::default();
        let pass = PlaybackPass {
            ctx: &ctx,
            comp: &comp,
            cid,
            scale: 1.0,
            now: 0.35,
            frame_rate: comp.frame_rate,
            series: app.frame_series(cid, 1.0),
            plan: Some(plan),
            window: FrameWindow { first: plan.start, last: plan.end },
            cur: 0,
            video: true,
            looping: true,
            ahead: 2,
            queued: 0,
        };
        app.start_held_audio(&pass, fit);
        assert!(app.playback.audio_held, "an empty cache must not release audio");
        let current = app.frame_key(cid, 0, 1.0);
        app.frames.cache.lock().unwrap().insert(current, FrameImage::Cpu(Arc::new(egui::ColorImage::filled([8, 8], egui::Color32::BLACK))));
        app.prefetch_playback(&pass, fit - 1);
        let requested: Vec<_> = app.frames.queue.lock().unwrap().jobs.iter().map(|job| job.key).collect();
        assert_eq!(requested.iter().map(|key| key.frame).collect::<Vec<_>>(), if capacity == 4 { vec![1, 2] } else { vec![] });
        for (index, key) in requested.iter().enumerate() {
            app.start_held_audio(&pass, fit);
            assert!(app.playback.audio_held, "capacity {capacity}: request {index} is not cached yet");
            app.frames.cache.lock().unwrap().insert(*key, FrameImage::Cpu(Arc::new(egui::ColorImage::filled([8, 8], egui::Color32::BLACK))));
        }
        app.start_held_audio(&pass, fit);
        assert!(!app.playback.audio_held, "capacity {capacity}: every frame prefetch can request is cached");
        assert!(app.frames.cache.lock().unwrap().map.len() <= capacity);
        // No output hook: this tests the real warm-up decision without opening a device.
        assert!(app.audio.is_none());
    }
}

struct ProbeDisk {
    keys: Mutex<HashSet<u128>>,
    probes: std::sync::atomic::AtomicUsize,
}

impl RemoteFrames for ProbeDisk {
    fn slots(&self) -> usize {
        0
    }

    fn disk(&self) -> bool {
        true
    }

    fn disk_contains(&self, key: u128) -> bool {
        self.probes.fetch_add(1, Ordering::Relaxed);
        self.keys.lock().unwrap().contains(&key)
    }

    fn start(&self, _: RemoteJob, _: RemoteDone) {}
}

fn disk_fixture(stored_frames: &[i64]) -> (Frames, RenderSource, FrameKey, RenderOpts, Arc<ProbeDisk>, u128) {
    let mut session = effectcraft_engine::Session::default();
    session.execute("comp.new", serde_json::json!({"width": 32, "height": 18, "duration": 1})).unwrap();
    let comp = session.active_comp_id().unwrap();
    let opts = RenderOpts::default();
    let content = 1234;
    let mut base = key(1, 0, opts_hash(&opts));
    base.revision = 7;
    base.comp = comp.0;
    let disk = Arc::new(ProbeDisk { keys: Mutex::new(HashSet::new()), probes: 0.into() });
    disk.keys.lock().unwrap().extend(stored_frames.iter().map(|frame| disk_cache::frame_key(content, *frame, base.scale, base.view ^ opts_hash(&opts))));
    let mut frames = Frames::default();
    frames.set_remote(Some(disk.clone()));
    frames.content_keys.lock().unwrap().insert((base.revision, base.comp, 0), content);
    let source = RenderSource {
        project: session.project.clone(),
        footage: session.footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    (frames, source, base, opts, disk, content)
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn disk_indicator_does_not_hash_on_ui_thread_and_coalesces_edits() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    struct Disk(u128);
    impl RemoteFrames for Disk {
        fn slots(&self) -> usize {
            1
        }
        fn disk(&self) -> bool {
            true
        }
        fn disk_contains(&self, key: u128) -> bool {
            self.0 == key
        }
        fn start(&self, _: RemoteJob, done: RemoteDone) {
            done(Err("test has no renderer".into()));
        }
    }
    let mut s = effectcraft_engine::Session::default();
    s.execute("comp.new", serde_json::json!({"width":32,"height":18,"duration":1})).unwrap();
    let cid = s.active_comp_id().unwrap();
    let opts = RenderOpts::default();
    let stored = disk_cache::frame_key(disk_cache::comp_content_key(&s.project, cid), 2, 1000, opts_hash(&opts));
    let mut frames = Frames { pool: Some(rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap()), ..Default::default() };
    frames.set_remote(Some(Arc::new(Disk(stored))));
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    frames.pool.as_ref().unwrap().spawn(move || {
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    let src = RenderSource {
        project: s.project.clone(),
        footage: s.footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let mut base = key(1, 0, 0);
    base.comp = cid.0;
    for revision in 1..50 {
        base.revision = revision;
        assert!(frames.disk_frames(&src, &base, 0..30, &opts).is_empty());
    }
    assert!(frames.content_keys.lock().unwrap().is_empty(), "painting computed a content hash while the worker was blocked");
    assert_eq!(frames.content_key_jobs.lock().unwrap().pending.len(), 1);
    release.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    while !frames.content_keys.lock().unwrap().contains_key(&(base.revision, base.comp, 0)) {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(frames.disk_frames(&src, &base, 0..30, &opts), vec![2], "the blue indicator must return once its key is ready");
    assert_eq!(frames.content_keys.lock().unwrap().len(), 1, "superseded revisions were hashed");
}

#[test]
fn disk_indicator_range_tracks_live_membership() {
    let (frames, src, base, opts, disk, _) = disk_fixture(&[10, 12]);
    assert_eq!(frames.disk_frames(&src, &base, 10..13, &opts), vec![10, 12]);
    assert_eq!(disk.probes.load(Ordering::Relaxed), 3);

    disk.keys.lock().unwrap().insert(disk_cache::frame_key(1234, 11, base.scale, base.view ^ opts_hash(&opts)));
    assert_eq!(frames.disk_frames(&src, &base, 10..13, &opts), vec![10, 11, 12]);

    insert(&frames, FrameKey { frame: 11, ..base });
    disk.probes.store(0, Ordering::Relaxed);
    assert_eq!(frames.disk_frames(&src, &base, 10..13, &opts), vec![10, 12]);
    assert_eq!(disk.probes.load(Ordering::Relaxed), 2);

    disk.keys.lock().unwrap().remove(&disk_cache::frame_key(1234, 12, base.scale, base.view ^ opts_hash(&opts)));
    assert_eq!(frames.disk_frames(&src, &base, 10..13, &opts), vec![10]);

    let mut revised = base;
    revised.revision += 1;
    frames.content_keys.lock().unwrap().insert((revised.revision, revised.comp, 0), 5678);
    assert!(frames.disk_frames(&src, &revised, 10..13, &opts).is_empty());

    let changed = FrameKey { scale: base.scale + 1, ..base };
    assert!(frames.disk_frames(&src, &changed, 10..13, &opts).is_empty());
    let changed = FrameKey { view: base.view + 1, ..base };
    assert!(frames.disk_frames(&src, &changed, 10..13, &opts).is_empty());
    assert!(frames.disk_frames(&src, &base, 10..13, &RenderOpts { draft: true, ..opts }).is_empty());
}

#[test]
fn disk_indicator_range_is_bounded() {
    let (frames, src, base, opts, disk, _) = disk_fixture(&[0, 1, 99_999]);
    assert_eq!(frames.disk_frames(&src, &base, -5..2, &opts), vec![0, 1]);
    assert_eq!(disk.probes.load(Ordering::Relaxed), 2);
    disk.probes.store(0, Ordering::Relaxed);
    assert_eq!(frames.disk_frames(&src, &base, 99_999..i64::MAX, &opts), vec![99_999]);
    assert_eq!(disk.probes.load(Ordering::Relaxed), 1);
    disk.probes.store(0, Ordering::Relaxed);
    assert!(frames.disk_frames(&src, &base, 2..2, &opts).is_empty());
    // Written as a struct literal: `3..2` trips clippy::reversed_empty_ranges.
    let reversed = std::ops::Range { start: 3, end: 2 };
    assert!(frames.disk_frames(&src, &base, reversed, &opts).is_empty());
    assert_eq!(disk.probes.load(Ordering::Relaxed), 0);
}

/// Frames larger than the texture limit are averaged down by a whole factor (#201: an
/// 11000×2200 comp at Full resolution against an 8192 limit).
#[test]
fn frames_over_the_texture_limit_are_averaged_down() {
    assert_eq!(fitted_size([11000, 2200], 8192), [5500, 1100]);
    assert_eq!(fitted_size([8192, 100], 8192), [8192, 100]);
    assert_eq!(fitted_size([30000, 30000], 16384), [15000, 15000]);
    assert_eq!(fitted_size([0, 0], 0), [0, 0]);
    // 5×2 (three columns of white, then black) into 2 px: 3×2 blocks (the last one 2×2).
    let w = egui::Color32::WHITE;
    let b = egui::Color32::from_rgba_premultiplied(0, 0, 0, 255);
    let img = egui::ColorImage::new([5, 2], vec![w, w, w, b, b, w, w, w, b, b]);
    let out = fit_texture(img.clone(), 2);
    assert_eq!(out.size, [2, 1]);
    assert_eq!(out.pixels, vec![w, b]);
    assert_eq!(fit_texture(img.clone(), 5).pixels, img.pixels);
    let mixed = fit_texture(egui::ColorImage::new([2, 1], vec![w, b]), 1);
    assert_eq!(mixed.pixels, vec![egui::Color32::from_rgba_premultiplied(128, 128, 128, 255)]);
}

#[test]
fn retirement_reaches_existing_workers_and_keeps_cpu_frames_and_completion_live() {
    let frames = Frames::default();
    let worker = frames.worker();
    let first = key(1, 0, 0);
    insert(&frames, first);
    frames.retire_gpu();
    assert!(worker.gpu_retired.load(Ordering::Acquire), "already queued workers share retirement");
    assert!(frames.is_cached(&first), "healthy materialized CPU frames survive");
    let next = key(1, 1, 0);
    frames.inflight.lock().unwrap().insert(next);
    frames.queue.lock().unwrap().running.insert(next);
    worker.finish_key(next, false, img(), web_time::Instant::now());
    assert!(frames.is_cached(&next), "CPU retry can still publish");
    assert_eq!(frames.inflight(), 0);
    assert!(frames.queue.lock().unwrap().running.is_empty());
}

fn key(content: u64, frame: i64, opts: u64) -> FrameKey {
    FrameKey { revision: content, content, comp: 1, frame, scale: 1000, view: 0, opts }
}

fn img() -> FrameImage {
    FrameImage::Cpu(Arc::new(egui::ColorImage::new([2, 2], vec![egui::Color32::BLACK; 4])))
}

fn insert(f: &Frames, k: FrameKey) {
    f.cache.lock().unwrap().insert(k, img());
}

/// A frame whose render panics (a GPU out of memory used to, on every frame thread) is
/// released, not left "in progress" forever, so the viewer can ask for it again (#106).
#[test]
fn a_frame_whose_render_panics_is_released() {
    use effectcraft_engine::Session;
    use effectcraft_engine::project::{Footage, FootageKind};
    use effectcraft_engine::render::Image;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Explodes(AtomicUsize);
    impl FootageSource for Explodes {
        fn frame(&self, _: ItemId, _: &Footage, _: Tick) -> Option<Arc<Image>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("a decoder bug");
        }
    }
    let mut s = Session::default();
    let cid = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let clip = Footage { kind: FootageKind::Still, width: 8, height: 8, has_video: true, ..Default::default() };
    let item = Arc::make_mut(&mut s.project).add_item("clip.png", Default::default(), None, ItemKind::Footage(clip));
    s.execute("layer.addItem", json!({"item": item.0})).unwrap();
    let footage = Arc::new(Explodes::default());
    let src = RenderSource {
        project: s.project.clone(),
        footage: footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let f = Frames::default();
    let key = FrameKey { revision: s.revision, content: f.content_of(&s.project, s.revision, cid), ..key(0, 0, 0) };
    let key = FrameKey { comp: cid.0, ..key };
    f.request(&src, key, cid, Tick::ZERO, RenderOpts::default());
    for _ in 0..1000 {
        if f.inflight() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(footage.0.load(Ordering::SeqCst) > 0, "the render reached the footage");
    assert_eq!(f.inflight(), 0, "released");
    assert!(!f.is_cached(&key));
}

#[test]
fn checked_bloom_preview_failure_is_terminal_uncached_and_repairable() {
    use effectcraft_engine::render::disk_cache::Kind;
    use effectcraft_engine::{Session, keyframe::Value, project::LayerId};
    use serde_json::json;
    let mut session = Session::default();
    let cid = ItemId(session.execute("comp.new", json!({"width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let layer = session.execute("layer.newSolid", json!({"color": "#ffffff"})).unwrap()["layer"].as_u64().unwrap();
    session.execute("effect.apply", json!({"layers": [layer], "effect": "Native Bloom"})).unwrap();
    Arc::make_mut(&mut session.project).comp_mut(cid).unwrap().layer_mut(LayerId(layer)).unwrap().props.prop_mut("effects/#1/radius").unwrap().value =
        Value::Scalar(f64::MAX);
    let directory = std::env::temp_dir().join(format!("ec-checked-bloom-preview-{}", std::process::id()));
    let disk = DiskCache::open(&directory, 1024 * 1024).unwrap();
    let mut source = RenderSource {
        project: session.project.clone(),
        footage: session.footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: Some(disk.clone()),
    };
    // Drive the queue synchronously, avoiding timing-dependent worker assertions.
    let frames = Frames { remote: Some(Arc::new(ParkedRemote)), ..Default::default() };
    let key = FrameKey { comp: cid.0, ..key(1, 0, 0) };
    frames.request_urgent(&source, key, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    assert!(frames.failure(&key).unwrap().contains("ec.stylize.bloom"));
    assert!(!frames.is_cached(&key));
    assert_eq!(frames.inflight(), 0);
    assert!(!frames.urgent_pending());
    assert_eq!(source.layer_cache.stats().entries, 0);
    assert!(!disk.contains(Kind::Frame, frame_disk_key(&frames.content_keys, &source.project, &key, opts_hash(&RenderOpts::default()), 0, None)));
    for _ in 0..100 {
        frames.request_urgent(&source, key, cid, Tick::ZERO, RenderOpts::default());
    }
    assert!(frames.queue.lock().unwrap().jobs.is_empty(), "repaints cannot loop on a terminal failed frame");
    frames.retry(&key);
    assert!(frames.failure(&key).is_none());
    Arc::make_mut(&mut source.project).comp_mut(cid).unwrap().layer_mut(LayerId(layer)).unwrap().props.prop_mut("effects/#1/radius").unwrap().value =
        Value::Scalar(0.0);
    let repaired = FrameKey { content: 2, revision: 2, ..key };
    frames.request_urgent(&source, repaired, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    assert!(frames.is_cached(&repaired));
    disk.flush();
    drop(source);
    drop(disk);
    drop(frames);
    std::fs::remove_dir_all(directory).unwrap();
}

/// #329: scrubbing a long movie, the viewer frame of every step the pointer passed started
/// rendering and seeked the movie's decoder in turn; the frame under the pointer waited for
/// all of them. A newer viewer frame of another time calls off the one rendering, which is
/// not cached (its footage may be missing).
#[test]
fn a_newer_viewer_frame_calls_off_the_one_rendering() {
    use effectcraft_engine::Session;
    use effectcraft_engine::project::{Footage, FootageKind};
    use effectcraft_engine::render::Image;
    use effectcraft_engine::time::FrameRate;
    use serde_json::json;
    use std::cell::RefCell;
    thread_local! {
        static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    }
    /// A movie whose first frames take a long seek, which a called-off read gives up.
    #[derive(Default)]
    struct Seeking {
        seeking: AtomicBool,
        called_off: AtomicBool,
    }
    impl FootageSource for Seeking {
        fn cancellable(&self, cancel: &Arc<AtomicBool>, f: &mut dyn FnMut()) {
            let prev = CANCEL.replace(Some(cancel.clone()));
            f();
            CANCEL.set(prev);
        }
        fn frame(&self, _: ItemId, _: &Footage, t: Tick) -> Option<Arc<Image>> {
            if t < Tick::from_seconds_f64(0.25) {
                self.seeking.store(true, Ordering::SeqCst);
                for _ in 0..1000 {
                    if CANCEL.with_borrow(|c| c.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))) {
                        self.called_off.store(true, Ordering::SeqCst);
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            Some(Arc::new(Image::new(4, 4)))
        }
    }
    let mut s = Session::default();
    let cid = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 10})).unwrap()["comp"].as_u64().unwrap());
    let clip = Footage {
        kind: FootageKind::Video,
        width: 4,
        height: 4,
        has_video: true,
        frame_rate: FrameRate::FPS_30,
        duration: Tick::from_seconds_f64(10.0),
        ..Default::default()
    };
    let item = Arc::make_mut(&mut s.project).add_item("clip.mov", Default::default(), None, ItemKind::Footage(clip));
    s.execute("layer.addItem", json!({"item": item.0})).unwrap();
    let footage = Arc::new(Seeking::default());
    let src = RenderSource {
        project: s.project.clone(),
        footage: footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let f = Frames::default();
    let content = f.content_of(&s.project, s.revision, cid);
    let key = |frame| FrameKey { revision: s.revision, content, comp: cid.0, frame, scale: 1000, view: 0, opts: 0 };
    f.request_urgent(&src, key(0), cid, Tick::ZERO, RenderOpts::default());
    for _ in 0..1000 {
        if footage.seeking.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(footage.seeking.load(Ordering::SeqCst), "the first frame's render reached the footage");
    f.request_urgent(&src, key(150), cid, FrameRate::FPS_30.tick_of(150), RenderOpts::default());
    for _ in 0..1000 {
        if f.inflight() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(footage.called_off.load(Ordering::SeqCst), "the superseded frame's seek ran on");
    assert!(f.is_cached(&key(150)), "the newest frame rendered");
    assert!(!f.is_cached(&key(0)), "a called-off frame is not cached");
    assert_eq!(f.inflight(), 0, "released");
}

/// #284: scrubbing asks for a viewer frame at every step; a newer one drops the comp's viewer
/// frames still waiting (they would all render first), but not prefetch frames or another
/// comp's viewer frame.
#[test]
fn checked_raster_preview_failure_preserves_the_previous_cached_frame_and_document() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut session = Session::default();
    let cid = ItemId(session.execute("comp.new", json!({"width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    session.execute("layer.newSolid", json!({"color": "#ffffff"})).unwrap();
    let original = serde_json::to_vec(&session.project).unwrap();
    let source = RenderSource {
        project: session.project.clone(),
        footage: session.footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let frames = Frames { remote: Some(Arc::new(ParkedRemote)), ..Default::default() };
    let good = FrameKey { comp: cid.0, ..key(1, 0, 0) };
    frames.request_urgent(&source, good, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    let previous = frames.get(&good).unwrap();
    let invalid = FrameKey { opts: 2, ..good };
    frames.request_urgent(
        &source,
        invalid,
        cid,
        Tick::ZERO,
        RenderOpts { roi: Some([0.0, 0.0, f64::from(u32::MAX), f64::from(u32::MAX)]), ..Default::default() },
    );
    assert!(frames.worker().run_next());
    assert!(frames.failure(&invalid).unwrap().contains("raster geometry"));
    assert!(!frames.is_cached(&invalid));
    assert_eq!(frames.inflight(), 0);
    let FrameImage::Cpu(previous) = previous else { panic!("CPU fixture") };
    let FrameImage::Cpu(retained) = frames.get(&good).unwrap() else { panic!("CPU fixture") };
    assert!(Arc::ptr_eq(&previous, &retained), "the last completed frame stays available");
    assert_eq!(serde_json::to_vec(&session.project).unwrap(), original);
    frames.retry(&invalid);
    frames.request_urgent(&source, invalid, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    assert!(frames.is_cached(&invalid));
    assert!(frames.failure(&invalid).is_none());
}

#[test]
fn checked_registered_plugin_preview_retains_completed_frame_document_and_disk_cache() {
    use effectcraft_engine::effects::plugin::{EffectPlugin, PluginFrame, PluginManifest, PluginParam, PluginParamKind, PluginParams, register_plugin};
    use effectcraft_engine::{Session, keyframe::Value, project::LayerId, render::disk_cache::Kind};
    use serde_json::json;
    struct Fault(PluginManifest);
    impl EffectPlugin for Fault {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }
        fn render(&self, frame: &mut PluginFrame, params: &PluginParams, _time: f64) -> Result<(), String> {
            match params.f("mode") as u32 {
                1 => {
                    frame.pixels[0] = [0.0; 4];
                    Err("synthetic preview plug-in error".into())
                }
                2 => {
                    frame.pixels[0] = [0.0; 4];
                    panic!("synthetic preview plug-in panic")
                }
                _ => Ok(()),
            }
        }
    }
    let spec = register_plugin(Arc::new(Fault(PluginManifest {
        api: 1,
        id: "org.test.preview-checked-plugin".into(),
        name: "Checked Preview Plug-in".into(),
        category: "Test".into(),
        version: String::new(),
        author: String::new(),
        description: String::new(),
        params: vec![PluginParam { id: "mode".into(), name: "Mode".into(), kind: PluginParamKind::Angle { default: 0.0 } }],
    })))
    .unwrap();
    let mut session = Session::default();
    let cid = ItemId(session.execute("comp.new", json!({"width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let lid = session.execute("layer.newSolid", json!({"color": "#ffffff"})).unwrap()["layer"].as_u64().unwrap();
    session.execute("effect.apply", json!({"layers": [lid], "effect": spec.id})).unwrap();
    let original = serde_json::to_vec(&session.project).unwrap();
    let directory = std::env::temp_dir().join(format!("ec-checked-plugin-preview-{}", std::process::id()));
    let disk = DiskCache::open(&directory, 1024 * 1024).unwrap();
    let mut source = RenderSource {
        project: session.project.clone(),
        footage: session.footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: Some(disk.clone()),
    };
    let frames = Frames { remote: Some(Arc::new(ParkedRemote)), ..Default::default() };
    let good = FrameKey { comp: cid.0, ..key(1, 0, 0) };
    frames.request_urgent(&source, good, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    let FrameImage::Cpu(previous) = frames.get(&good).unwrap() else { panic!("CPU fixture") };
    let entries = source.layer_cache.stats().entries;
    for (revision, mode, reason) in [(2, 1.0, "synthetic preview plug-in error"), (3, 2.0, "Rust plug-in panicked")] {
        Arc::make_mut(&mut source.project).comp_mut(cid).unwrap().layer_mut(LayerId(lid)).unwrap().props.prop_mut("effects/#1/mode").unwrap().value =
            Value::Scalar(mode);
        let before = serde_json::to_vec(&source.project).unwrap();
        let failed = FrameKey { content: revision, revision, ..good };
        frames.request_urgent(&source, failed, cid, Tick::ZERO, RenderOpts::default());
        assert!(frames.worker().run_next());
        assert!(frames.failure(&failed).unwrap().contains(reason));
        assert!(!frames.is_cached(&failed));
        assert_eq!(frames.inflight(), 0);
        assert_eq!(source.layer_cache.stats().entries, entries);
        assert!(!disk.contains(Kind::Frame, frame_disk_key(&frames.content_keys, &source.project, &failed, opts_hash(&RenderOpts::default()), 0, None)));
        let FrameImage::Cpu(retained) = frames.get(&good).unwrap() else { panic!("CPU fixture") };
        assert!(Arc::ptr_eq(&previous, &retained));
        assert_eq!(serde_json::to_vec(&source.project).unwrap(), before);
        assert_eq!(serde_json::to_vec(&session.project).unwrap(), original);
        frames.request_urgent(&source, failed, cid, Tick::ZERO, RenderOpts::default());
        assert!(frames.queue.lock().unwrap().jobs.is_empty());
    }
    Arc::make_mut(&mut source.project).comp_mut(cid).unwrap().layer_mut(LayerId(lid)).unwrap().props.prop_mut("effects/#1/mode").unwrap().value =
        Value::Scalar(0.0);
    let repaired = FrameKey { content: 4, revision: 4, ..good };
    frames.request_urgent(&source, repaired, cid, Tick::ZERO, RenderOpts::default());
    assert!(frames.worker().run_next());
    let FrameImage::Cpu(actual) = frames.get(&repaired).unwrap() else { panic!("CPU fixture") };
    assert_eq!(actual.pixels, previous.pixels);
    disk.flush();
    drop(source);
    drop(frames);
    drop(disk);
    std::fs::remove_dir_all(directory).unwrap();
}

struct ParkedRemote;
impl RemoteFrames for ParkedRemote {
    fn slots(&self) -> usize {
        0
    }
    fn start(&self, _job: RemoteJob, _done: RemoteDone) {
        panic!("manual test queue must not dispatch remotely")
    }
}

/// Each time the GPU runs out of memory, half as many GPU frames are kept, down to a floor.
#[test]
fn running_out_of_video_memory_halves_the_gpu_frame_budget() {
    let f = Frames::default();
    let mut c = f.cache.lock().unwrap();
    assert_eq!(c.gpu_budget, GPU_BUDGET);
    c.gpu_out_of_memory();
    assert_eq!(c.gpu_budget, GPU_BUDGET / 2);
    for _ in 0..20 {
        c.gpu_out_of_memory();
    }
    assert_eq!(c.gpu_budget, MIN_GPU_BUDGET);
}

#[test]
fn least_recently_shown_frames_go_first() {
    let f = Frames::default();
    f.set_budget(3 * 16);
    for i in 0..3 {
        insert(&f, key(1, i, 0));
    }
    // Frame 0 is shown again, so frame 1 is now the oldest.
    assert!(f.get(&key(1, 0, 0)).is_some());
    insert(&f, key(1, 3, 0));
    assert!(f.is_cached(&key(1, 0, 0)) && !f.is_cached(&key(1, 1, 0)));
    assert!(f.is_cached(&key(1, 2, 0)) && f.is_cached(&key(1, 3, 0)));
}

fn playhead(cur: i64, looping: bool) -> Playhead {
    Playhead { series: key(1, 0, 0), cur, start: 0, end: 99, step: 1, looping }
}

/// #595: a playing preview's cache is full. The frames just ahead of the playhead were
/// rendered before the ones just shown, so plain LRU evicted them first and the preview
/// played into a gap. Frames the preview no longer reaches go first, then the ones it
/// reaches last.
#[test]
fn a_full_cache_keeps_the_frames_just_ahead_of_the_playhead() {
    let f = Frames::default();
    f.set_budget(4 * 16);
    // Prefetch rendered 11..=13, then 10 was shown (the most recently used).
    for i in [11, 12, 13, 10] {
        insert(&f, key(1, i, 0));
    }
    let cached = |f: &Frames| f.cached_frames(&key(1, 0, 0));
    f.set_playhead(Some(playhead(10, false)));
    // The next frame rendered is the one the preview reaches last: the frames just ahead stay.
    insert(&f, key(1, 14, 0));
    assert_eq!(cached(&f), [10, 11, 12, 13]);
    // Without looping, a frame behind the playhead goes before any frame ahead of it.
    f.set_playhead(Some(playhead(12, false)));
    insert(&f, key(1, 14, 0));
    assert_eq!(cached(&f), [10, 12, 13, 14]);
    // Looping, the frame just behind is the one reached last.
    f.set_playhead(Some(playhead(13, true)));
    insert(&f, key(1, 0, 0));
    assert_eq!(cached(&f), [0, 10, 13, 14]);
    // Stopped: least recently shown first again.
    f.set_playhead(None);
    insert(&f, key(1, 50, 0));
    assert!(!f.is_cached(&key(1, 13, 0)) && f.is_cached(&key(1, 50, 0)));
}

#[test]
fn playhead_distances_saturate_for_extreme_frame_ranges() {
    let mut position = Playhead { series: key(1, 0, 0), cur: i64::MIN, start: i64::MIN, end: i64::MAX, step: 1, looping: false };
    assert_eq!(position.ahead(&key(1, i64::MAX, 0)), Some(i64::MAX));
    position.cur = i64::MAX;
    position.looping = true;
    assert_eq!(position.ahead(&key(1, 0, 0)), Some(i64::MAX));
    assert_eq!(position.ahead(&key(1, i64::MIN, 0)), Some(1));
    position.step = i64::MIN;
    assert_eq!(position.ahead(&key(1, 0, 0)), Some(i64::MAX));
    assert_eq!(position.ahead(&key(2, 0, 0)), None);
}

/// GPU budget pressure must not undo the RAM budget's nearest-frame protection.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn gpu_budget_keeps_next_frames_and_never_evicts_cpu_pixels() {
    let gpu = Gpu::headless();
    assert!(!std::env::var("EFFECTCRAFT_REQUIRE_GPU").is_ok_and(|value| value == "1") || gpu.is_some());
    let Some(gpu) = gpu else { return };
    let image = || {
        let texture = gpu.device().create_texture(&eframe::wgpu::TextureDescriptor {
            label: Some("GPU cache eviction regression"),
            size: eframe::wgpu::Extent3d { width: 2, height: 2, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: eframe::wgpu::TextureDimension::D2,
            format: eframe::wgpu::TextureFormat::Rgba8Unorm,
            usage: eframe::wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        FrameImage::Gpu(Arc::new(DisplayFrame { texture, width: 2, height: 2 }))
    };
    let mut cache =
        Cache { map: HashMap::new(), order: VecDeque::new(), bytes: 0, gpu_bytes: 0, budget: 10 * 16, gpu_budget: 4 * 16, playhead: None, scale: None };
    let cpu_key = key(9, 77, 0);
    cache.insert(cpu_key, FrameImage::Cpu(Arc::new(egui::ColorImage::filled([2, 2], egui::Color32::WHITE))));
    let gpu_frames = |cache: &Cache| {
        let mut frames: Vec<_> = cache.map.iter().filter(|(_, image)| image.is_gpu()).map(|(key, _)| key.frame).collect();
        frames.sort_unstable();
        frames
    };
    // The next needed frame is oldest because prefetch completed before current-frame presentation.
    for frame in [11, 12, 13, 10] {
        cache.insert(key(1, frame, 0), image());
    }
    cache.playhead = Some(playhead(10, false));
    cache.insert(key(1, 14, 0), image());
    assert_eq!(gpu_frames(&cache), [10, 11, 12, 13]);
    assert!(cache.map.contains_key(&cpu_key));
    assert_eq!((cache.gpu_bytes, cache.bytes), (64, 80));
    cache.playhead = Some(playhead(12, false));
    cache.insert(key(1, 14, 0), image());
    assert_eq!(gpu_frames(&cache), [10, 12, 13, 14]);
    cache.playhead = Some(playhead(13, true));
    cache.insert(key(1, 0, 0), image());
    assert_eq!(gpu_frames(&cache), [0, 10, 13, 14]);
    cache.playhead = None;
    cache.insert(key(1, 50, 0), image());
    assert_eq!(gpu_frames(&cache), [0, 10, 14, 50], "paused eviction remains LRU among GPU entries");
    assert!(cache.map.contains_key(&cpu_key));
    // An unrelated GPU series goes before the current series when all of its frames are useful.
    cache.map.clear();
    cache.order.clear();
    cache.bytes = 0;
    cache.gpu_bytes = 0;
    cache.playhead = Some(playhead(0, false));
    for frame in [1, 2, 3, 0] {
        cache.insert(key(1, frame, 0), image());
    }
    cache.insert(key(2, 10, 0), image());
    assert_eq!(gpu_frames(&cache), [0, 1, 2, 3]);
    assert!(!cache.map.contains_key(&key(2, 10, 0)));
    assert_eq!(cache.gpu_bytes, 64);
}

/// A frame source that queues jobs and never renders them: the tests check the queue.
struct Idle;
impl RemoteFrames for Idle {
    fn slots(&self) -> usize {
        0
    }
    fn start(&self, _: RemoteJob, _: RemoteDone) {}
}

fn idle_source() -> RenderSource {
    RenderSource {
        project: Arc::default(),
        footage: Arc::new(effectcraft_engine::render::NoFootage),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn auto_playback_worker_defers_due_calibration_and_resumes_when_paused() {
    use effectcraft_engine::{
        color::Label,
        project::{Solid, build},
        render::{Accelerator, AutoKey, AutoPick, Backend},
        time::FrameRate,
    };

    let gpu = Gpu::headless();
    assert!(!std::env::var("EFFECTCRAFT_REQUIRE_GPU").is_ok_and(|value| value == "1") || gpu.is_some());
    let Some(gpu) = gpu else { return };
    let mut project = Project::default();
    project.settings.gpu_acceleration = true;
    let mut comp = Comp::new(8, 8, FrameRate::FPS_30, Tick::from_seconds_f64(1.0));
    let solid =
        project.add_item("Original red square", Label::Red, None, ItemKind::Solid(Solid { color: [1.0, 0.0, 0.0], width: 4, height: 4, pixel_aspect: 1.0 }));
    comp.layers.push(build::layer(&mut project, &comp, "Square", LayerSource::Solid { item: solid }, (4, 4), None));
    let cid = project.add_item("Playback calibration", Label::Sandstone, None, ItemKind::Comp(comp.into()));
    let key = FrameKey { revision: 0, content: 1, comp: cid.0, frame: 0, scale: 1000, view: 0, opts: 0 };
    let job = Job {
        key,
        src: RenderSource {
            project: Arc::new(project),
            footage: Arc::new(effectcraft_engine::render::NoFootage),
            expr: None,
            layer_cache: Arc::default(),
            gpu: Some(gpu.clone()),
            gpu_display: true,
            disk: None,
        },
        comp: cid,
        t: Tick::ZERO,
        opts: RenderOpts { backend: Backend::Auto, ..Default::default() },
        urgent: true,
        seq: 0,
        cancel: Arc::default(),
    };
    let pick = gpu.auto_pick().unwrap();
    let auto_key = AutoKey::new(cid, 1.0, true);
    for _ in 0..AutoPick::WARMUP {
        pick.record(auto_key, true, 1.0);
        pick.record(auto_key, false, 100.0);
    }
    for _ in 0..AutoPick::REPROBE {
        assert!(pick.choose(auto_key));
    }
    let frames = Frames::default();
    frames.set_playhead(Some(Playhead { series: key, cur: 0, start: 0, end: 29, step: 1, looping: true }));
    let worker = frames.worker();
    let mut expected = None;
    for _ in 0..3 {
        let FrameImage::Gpu(frame) = worker.render_job(&job, true).unwrap() else { panic!("playback ran a due slow CPU calibration") };
        let rgba = gpu.read_display(&frame).unwrap();
        assert!(rgba.as_chunks::<4>().0.contains(&[255, 0, 0, 255]));
        if let Some(expected) = &expected {
            assert_eq!(&rgba, expected);
        } else {
            expected = Some(rgba);
        }
    }
    assert_eq!(pick.stats(auto_key).unwrap().cpu_frames, AutoPick::WARMUP);
    assert_eq!(pick.stats(auto_key).unwrap().since_probe, AutoPick::REPROBE + 3);
    frames.set_playhead(None);
    let FrameImage::Cpu(frame) = worker.render_job(&job, true).unwrap() else { panic!("paused viewer did not resume its deferred calibration") };
    let rgba: Vec<_> = frame.pixels.iter().flat_map(|pixel| pixel.to_array()).collect();
    assert_eq!(Some(rgba), expected);
    assert_eq!(pick.stats(auto_key).unwrap().cpu_frames, AutoPick::WARMUP + 1);
    assert_eq!(pick.stats(auto_key).unwrap().since_probe, 0);
    assert!(matches!(worker.render_job(&job, true).unwrap(), FrameImage::Gpu(_)), "deferred probes accumulated into a burst");
}

/// #595: prefetch renders the frames the preview reaches first, whatever order they were
/// asked for in (a frame evicted and asked for again waited behind every frame further
/// ahead); queued frames the preview no longer reaches are dropped and not left in flight.
#[test]
fn prefetch_renders_the_frames_the_playhead_reaches_first() {
    let mut f = Frames::default();
    f.set_remote(Some(Arc::new(Idle)));
    let src = idle_source();
    for frame in [40, 30, 20, 5, 12, 11] {
        f.request(&src, key(1, frame, 0), ItemId(1), Tick::ZERO, RenderOpts::default());
    }
    f.request(&src, FrameKey { comp: 2, ..key(1, 1, 0) }, ItemId(2), Tick::ZERO, RenderOpts::default());
    f.set_playhead(Some(playhead(10, false)));
    let mut order = vec![];
    loop {
        let mut q = f.queue.lock().unwrap();
        let Some(i) = q.best() else { break };
        let j = q.jobs.swap_remove(i);
        order.push((j.key.comp, j.key.frame));
    }
    assert_eq!(order, [(1, 11), (1, 12), (1, 20), (1, 30), (1, 40), (2, 1)]);
    assert_eq!(f.inflight(), 6, "frame 5, behind the playhead, is no longer in flight");
}

/// The cache is full. A zoom (or preview-resolution) change left the frames of the old
/// size to the plain least-recently-shown order, so the frames of the zoom the viewer is back
/// at went before the ones of the abandoned zoom. The other size's frames go first, then the
/// order is as before.
#[test]
fn a_size_change_evicts_frames_of_other_sizes_first() {
    let mut f = Frames::default();
    f.set_remote(Some(Arc::new(Idle)));
    f.set_budget(4 * 16);
    let at = |frame, scale| FrameKey { scale, ..key(1, frame, 0) };
    // 100% (frames 0..=1) is cached, then 50% (2..=3): the 100% frames are the oldest.
    for (frame, scale) in [(0, 1000), (1, 1000), (2, 500), (3, 500)] {
        insert(&f, at(frame, scale));
    }
    // A passive viewer at 50% asks for a frame: that doesn't change which size is kept.
    f.request(&idle_source(), at(9, 500), ItemId(1), Tick::ZERO, RenderOpts::default());
    // Back at 100%: the viewer asks for frame 4.
    f.request_urgent(&idle_source(), at(4, 1000), ItemId(1), Tick::ZERO, RenderOpts::default());
    f.request(&idle_source(), at(10, 500), ItemId(1), Tick::ZERO, RenderOpts::default());
    insert(&f, at(4, 1000));
    assert!(
        f.is_cached(&at(0, 1000)) && f.is_cached(&at(1, 1000)) && !f.is_cached(&at(2, 500)) && f.is_cached(&at(3, 500)),
        "the first frame of the old size goes, not the cached ones of the current size"
    );
    insert(&f, at(5, 1000));
    assert!(!f.is_cached(&at(3, 500)), "then the last frame of the old size");
    assert_eq!(f.cached_frames(&at(0, 1000)), [0, 1, 4, 5]);
    // No other size left: least recently shown first again.
    insert(&f, at(6, 1000));
    assert_eq!(f.cached_frames(&at(0, 1000)), [1, 4, 5, 6]);
}

#[test]
fn frames_are_keyed_by_content_and_series_are_kept_apart() {
    let f = Frames::default();
    insert(&f, key(1, 0, 0));
    insert(&f, key(2, 0, 0));
    insert(&f, key(2, 1, 7));
    // Other content or render options (Draft, shadows…) are another series.
    assert_eq!(f.cached_frames(&key(2, 0, 0)), vec![0]);
    assert_eq!(f.cached_frames(&key(2, 0, 7)), vec![1]);
    // A later revision with the same content finds the frame (an edit elsewhere, an undo).
    assert!(f.is_cached(&FrameKey { revision: 99, ..key(1, 0, 0) }));
    assert!(!f.is_cached(&key(3, 0, 0)));
}

#[test]
fn live_edits_present_the_newest_completed_revision_without_going_backwards() {
    let f = Frames::default();
    let shown = key(1, 0, 0);
    let newest = key(3, 0, 0);
    let wanted = key(5, 0, 0);
    insert(&f, shown);
    insert(&f, newest);
    insert(&f, key(2, 0, 0)); // Older worker finishes after the newer one.
    let displayed = f.get_for_viewer(&wanted, Some(&shown)).unwrap().0;
    assert_eq!(displayed, newest);
    assert!(f.get_for_viewer(&wanted, Some(&displayed)).is_none(), "never replay an older completion");
    insert(&f, wanted);
    assert_eq!(f.get_for_viewer(&wanted, Some(&displayed)).unwrap().0, wanted, "settle on the exact final edit");
    // Undo reuses the content of an earlier revision immediately.
    let undo = FrameKey { revision: 6, ..shown };
    let reused = f.get_for_viewer(&undo, Some(&wanted)).unwrap().0;
    assert_eq!(reused.content, shown.content);
    assert_eq!(reused.revision, undo.revision);
}

#[test]
fn live_edits_do_not_substitute_other_times_views_or_render_settings() {
    let f = Frames::default();
    let shown = key(1, 0, 0);
    let wanted = key(3, 0, 0);
    let done = key(2, 0, 0);
    for mismatch in [
        FrameKey { comp: 9, ..done },
        FrameKey { frame: 1, ..done },
        FrameKey { scale: 500, ..done },
        FrameKey { view: 1, ..done },
        FrameKey { opts: 1, ..done },
        FrameKey { revision: 4, ..done },
    ] {
        f.clear();
        insert(&f, mismatch);
        assert!(f.get_for_viewer(&wanted, Some(&shown)).is_none(), "wrong candidate: {mismatch:?}");
    }
    f.clear();
    insert(&f, done);
    assert!(f.get_for_viewer(&wanted, None).is_none(), "no stale content on opening a viewer");
    assert!(f.get_for_viewer(&wanted, Some(&FrameKey { comp: 9, ..shown })).is_none());
    assert!(f.get_for_viewer(&wanted, Some(&FrameKey { frame: 1, ..shown })).is_none());
    assert!(f.get_for_viewer(&wanted, Some(&FrameKey { view: 1, ..shown })).is_none());
}

#[test]
fn an_edit_keeps_the_frames_of_comps_it_does_not_touch() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let a = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let b = ItemId(s.execute("comp.new", json!({"name": "B", "width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let f = Frames::default();
    let at = |s: &Session, c: ItemId| f.content_of(&s.project, s.revision, c);
    let (a0, b0) = (at(&s, a), at(&s, b));
    // Edit B: A's content (and frames) stay, B's change.
    s.execute("layer.newSolid", json!({"comp": b.0, "color": "#ff0000"})).unwrap();
    assert_eq!(at(&s, a), a0);
    assert_ne!(at(&s, b), b0);
    // Undo: B is back to the content its old frames were rendered for.
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(at(&s, b), b0);
}

#[test]
fn a_long_drag_keeps_a_bounded_number_of_states() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let a = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    let f = Frames::default();
    let mut last = None;
    for i in 0..200 {
        s.execute("comp.settings", json!({"width": 8 + i, "merge": "drag"})).unwrap();
        let k = FrameKey { content: f.content_of(&s.project, s.revision, a), ..key(0, 0, 0) };
        insert(&f, k);
        last = Some(k);
    }
    // The snapshots and the frames kept stay bounded (a dropped identity's frames go with it,
    // so a later state that reuses its addresses can't be shown an old frame).
    assert!(f.keepers.lock().unwrap().1.len() <= MAX_KEEPERS);
    assert!(f.cache.lock().unwrap().map.len() <= MAX_KEEPERS);
    assert!(f.is_cached(&last.unwrap()), "the current state's frame stays");
}

#[test]
fn an_identity_keeps_its_comps_so_an_edit_in_place_still_changes_it() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let a = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 1})).unwrap()["comp"].as_u64().unwrap());
    // A project nothing else holds (no undo history): make_mut would edit the comp in place,
    // at the same address, if the identity hadn't kept a snapshot holding it.
    let mut p = Arc::new((*s.project).clone());
    drop(s);
    let f = Frames::default();
    let before = f.content_of(&p, 1, a);
    let comp = Arc::make_mut(&mut p).comp_mut(a).unwrap();
    comp.width = 16;
    assert_ne!(f.content_of(&p, 2, a), before);
}

/// Audio, Lock and Shy (and Hide Shy Layers) don't change pixels: toggling them, in the comp
/// or a comp it nests, keeps its frames, also when toggled back (#103).
#[test]
fn audio_lock_and_shy_switches_keep_the_frames() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let id = |v: serde_json::Value, k: &str| v[k].as_u64().unwrap();
    let inner = ItemId(id(s.execute("comp.new", json!({"name": "Inner", "width": 8, "height": 8, "duration": 1})).unwrap(), "comp"));
    let solid = id(s.execute("layer.newSolid", json!({"comp": inner.0, "color": "#ff0000"})).unwrap(), "layer");
    let outer = ItemId(id(s.execute("comp.new", json!({"name": "Outer", "width": 8, "height": 8, "duration": 1})).unwrap(), "comp"));
    let nested = id(s.execute("layer.addItem", json!({"comp": outer.0, "item": inner.0})).unwrap(), "layer");
    let f = Frames::default();
    let at = |s: &Session| f.content_of(&s.project, s.revision, outer);
    let o0 = at(&s);
    let switch = |s: &mut Session, comp: ItemId, layer: u64, sw: &str, v: bool| {
        s.execute("layer.setSwitch", json!({"comp": comp.0, "layers": [layer], "switch": sw, "value": v})).unwrap();
    };
    for (comp, layer, sw) in [(outer, nested, "audio"), (outer, nested, "lock"), (outer, nested, "shy"), (inner, solid, "audio"), (inner, solid, "shy")] {
        // Audio off; Lock and Shy on.
        switch(&mut s, comp, layer, sw, sw != "audio");
        assert_eq!(at(&s), o0, "{sw} on in {comp:?}");
    }
    s.execute("comp.setSwitch", json!({"comp": outer.0, "switch": "hideShy", "value": true})).unwrap();
    assert_eq!(at(&s), o0, "Hide Shy Layers");
    switch(&mut s, outer, nested, "audio", true);
    switch(&mut s, outer, nested, "lock", false);
    assert_eq!(at(&s), o0, "toggled back");
    // Switches that change pixels still do.
    switch(&mut s, inner, solid, "video", false);
    let o1 = at(&s);
    assert_ne!(o1, o0, "Video");
    switch(&mut s, outer, nested, "audio", false);
    assert_eq!(at(&s), o1, "a mute after a real edit keeps that edit's frames");
    switch(&mut s, inner, solid, "video", true);
    assert_ne!(at(&s), o1);
}

/// A cut or trim recaches only the frames of the layers it touched (#1641), and none are
/// kept when the change reaches other layers (here a child of the trimmed layer).
#[test]
fn an_edit_keeps_the_frames_outside_the_layers_it_changed() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let id = |v: serde_json::Value, k: &str| v[k].as_u64().unwrap();
    let comp = ItemId(id(s.execute("comp.new", json!({"name": "Edit", "width": 8, "height": 8, "duration": 10})).unwrap(), "comp"));
    let a = id(s.execute("layer.newSolid", json!({"comp": comp.0, "color": "#ff0000"})).unwrap(), "layer");
    let b = id(s.execute("layer.newSolid", json!({"comp": comp.0, "color": "#00ff00"})).unwrap(), "layer");
    s.execute("layer.timing", json!({"layers": [a], "in": 0, "out": 4})).unwrap();
    s.execute("layer.timing", json!({"layers": [b], "in": 4, "out": 10})).unwrap();
    let (fr, out) = s.project.comp(comp).map(|c| (c.frame_rate, c.layers.iter().find(|l| l.id.0 == a).unwrap().out_point)).unwrap();
    let frames: Vec<i64> = (0..fr.frame_at(Tick::from_seconds_f64(10.0))).collect();
    let f = Frames::default();
    let cache_all = |s: &Session| {
        let c = f.content_of(&s.project, s.revision, comp);
        frames.iter().for_each(|&n| insert(&f, key(c, n, 0)));
        c
    };
    let cached = |c: u64| frames.iter().filter(|&&n| f.is_cached(&key(c, n, 0))).copied().collect::<Vec<_>>();
    let before = cache_all(&s);
    s.execute("time.set", json!({"time": 2.0})).unwrap();
    s.execute("edit.splitLayer", json!({"layers": [a]})).unwrap();
    let after = f.content_of(&s.project, s.revision, comp);
    assert_ne!(after, before);
    let kept: Vec<i64> = (fr.frame_at(out) + 2..frames.len() as i64).collect();
    assert_eq!(cached(after), kept, "the cut layer's frames (and one either side) render again; the rest stay");

    s.execute("layer.setParent", json!({"layers": [b], "parent": a})).unwrap();
    let parented = cache_all(&s);
    s.execute("layer.timing", json!({"layers": [a], "out": 1})).unwrap();
    assert_eq!(cached(f.content_of(&s.project, s.revision, comp)), Vec::<i64>::new(), "the trimmed layer's child moves everywhere");
    assert_eq!(cached(parented).len(), frames.len(), "the earlier frames stay for undo");
}

/// Every frame an edit keeps renders as a fresh render of the edited project does: Solo
/// hides the other layers at every frame, and a camera reaches the frames whose shutter
/// samples it (#1641 review).
#[test]
fn the_frames_an_edit_keeps_match_a_fresh_render() {
    use effectcraft_engine::Session;
    use effectcraft_engine::render::NoFootage;
    use serde_json::json;
    // Cache every frame of `comp`, run `edit`, check the frames kept against fresh renders.
    fn kept(s: &mut Session, comp: ItemId, edit: serde_json::Value) -> Vec<i64> {
        let (fr, n) = s.project.comp(comp).map(|c| (c.frame_rate, c.frame_rate.frame_at(c.duration))).unwrap();
        let f = Frames::default();
        let before = f.content_of(&s.project, s.revision, comp);
        (0..n).for_each(|i| insert(&f, key(before, i, 0)));
        let old = s.project.clone();
        s.execute(edit["cmd"].as_str().unwrap(), edit["params"].clone()).unwrap();
        let after = f.content_of(&s.project, s.revision, comp);
        let kept: Vec<i64> = (0..n).filter(|&i| f.is_cached(&key(after, i, 0))).collect();
        let render = |p, i| Renderer::new(p, &NoFootage, RenderOpts::default()).comp_frame(comp, fr.tick_of(i));
        for &i in &kept {
            assert_eq!(render(&old, i), render(&s.project, i), "kept frame {i} draws other pixels now");
        }
        kept
    }
    let id = |v: serde_json::Value, k: &str| v[k].as_u64().unwrap();
    let mut s = Session::default();

    // Solo on a 2–3 s layer hides the 10 s underlay everywhere; turning it off shows it again.
    let comp = ItemId(id(s.execute("comp.new", json!({"name": "Solo", "width": 8, "height": 8, "duration": 10})).unwrap(), "comp"));
    s.execute("layer.newSolid", json!({"comp": comp.0, "color": "#ff0000"})).unwrap();
    let short = id(s.execute("layer.newSolid", json!({"comp": comp.0, "color": "#00ff00"})).unwrap(), "layer");
    s.execute("layer.timing", json!({"layers": [short], "in": 2, "out": 3})).unwrap();
    let solo = |on: bool| json!({"cmd": "layer.setSwitch", "params": {"layers": [short], "switch": "solo", "value": on}});
    assert_eq!(kept(&mut s, comp, solo(true)), Vec::<i64>::new());
    assert_eq!(kept(&mut s, comp, solo(false)), Vec::<i64>::new());

    // A 2–3 s camera over a 4 s motion-blurred 3D layer, shutter 720° at phase 360°: a frame
    // samples 1 to 3 frames ahead, so moving the camera reaches the 3 frames before it.
    let comp = ItemId(id(
        s.execute("comp.new", json!({"name": "Cam", "width": 16, "height": 16, "duration": 4, "frameRate": 30, "shutterAngle": 720, "shutterPhase": 360}))
            .unwrap(),
        "comp",
    ));
    let plane = id(s.execute("layer.newSolid", json!({"comp": comp.0, "color": "#ff0000"})).unwrap(), "layer");
    for sw in ["threeD", "motionBlur"] {
        s.execute("layer.setSwitch", json!({"layers": [plane], "switch": sw, "value": true})).unwrap();
    }
    let cam = id(s.execute("layer.newCamera", json!({"comp": comp.0})).unwrap(), "layer");
    s.execute("layer.timing", json!({"layers": [cam], "in": 2, "out": 3})).unwrap();
    let moved = kept(&mut s, comp, json!({"cmd": "prop.set", "params": {"comp": comp.0, "layer": cam, "path": "transform/position", "value": [40, 8, -30]}}));
    assert!(moved.contains(&0) && moved.contains(&100), "frames far from the camera stay: {moved:?}");
    assert!(!(56..=91).any(|f| moved.contains(&f)), "frames whose shutter samples the camera render again: {moved:?}");
}

#[test]
fn short_solid_additions_and_removals_keep_unaffected_frames() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let comp = ItemId(s.execute("comp.new", json!({"width": 8, "height": 8, "frameRate": 30, "duration": 20})).unwrap()["comp"].as_u64().unwrap());
    s.execute("layer.newSolid", json!({"color": "#ff0000"})).unwrap();
    let f = Frames::default();
    let cache_all = |s: &Session| {
        let content = f.content_of(&s.project, s.revision, comp);
        (0..600).for_each(|n| insert(&f, key(content, n, 0)));
    };
    let cached = |s: &Session| f.cached_frames(&key(f.content_of(&s.project, s.revision, comp), 0, 0));
    // 2–3 s, a quarter frame of the default shutter and a frame of rounding either side.
    let kept: Vec<i64> = (0..=57).chain(92..600).collect();
    cache_all(&s);
    let solid = s.execute("layer.newSolid", json!({"color": "#00ff00"})).unwrap()["layer"].as_u64().unwrap();
    s.execute("layer.timing", json!({"layers": [solid], "in": 2, "out": 3})).unwrap();
    assert_eq!(cached(&s), kept, "adding a source invalidates only frames 58..=91");
    cache_all(&s);
    s.execute("edit.undo", json!({})).unwrap();
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(cached(&s), (0..600).collect::<Vec<_>>(), "undoing the addition restores every frame");
    s.execute("edit.redo", json!({})).unwrap();
    s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(cached(&s), (0..600).collect::<Vec<_>>(), "redoing the addition restores every frame");
    s.execute("edit.clear", json!({"layers": [solid]})).unwrap();
    assert_eq!(cached(&s), kept, "removing its layer invalidates the same span");
}

#[test]
fn adding_a_source_does_not_hide_changes_to_existing_dependencies() {
    use effectcraft_engine::Session;
    use serde_json::json;
    for (command, params) in [
        ("layer.settings", json!({"comp": "Outer", "layer": "Underlay", "color": "#0000ff"})),
        ("prop.set", json!({"comp": "Inner", "layer": "Inner solid", "path": "transform/opacity", "value": 40})),
    ] {
        let mut s = Session::default();
        let comp = ItemId(
            s.execute("comp.new", json!({"name": "Outer", "width": 8, "height": 8, "frameRate": 30, "duration": 20})).unwrap()["comp"].as_u64().unwrap(),
        );
        s.execute("layer.newSolid", json!({"name": "Underlay", "color": "#ff0000"})).unwrap();
        s.execute("comp.new", json!({"name": "Inner", "width": 8, "height": 8, "duration": 20})).unwrap();
        s.execute("layer.newSolid", json!({"name": "Inner solid", "color": "#00ff00"})).unwrap();
        s.execute("comp.open", json!({"comp": "Outer"})).unwrap();
        s.execute("layer.addItem", json!({"item": "Inner"})).unwrap();
        let f = Frames::default();
        let before = f.content_of(&s.project, s.revision, comp);
        (0..600).for_each(|n| insert(&f, key(before, n, 0)));
        s.execute(command, params).unwrap();
        let solid = s.execute("layer.newSolid", json!({"color": "#ffffff"})).unwrap()["layer"].as_u64().unwrap();
        s.execute("layer.timing", json!({"layers": [solid], "in": 2, "out": 3})).unwrap();
        let after = f.content_of(&s.project, s.revision, comp);
        assert!(f.cached_frames(&key(after, 0, 0)).is_empty(), "{command} changes pixels outside the added layer");
    }
}

#[test]
fn a_waiting_render_never_piles_up_another_frame() {
    use effectcraft_engine::Session;
    use effectcraft_engine::project::{Footage, FootageKind};
    use effectcraft_engine::render::Image;
    use effectcraft_engine::time::FrameRate;
    use serde_json::json;
    use std::cell::Cell;
    use std::sync::atomic::AtomicUsize;
    thread_local! {
        static DEPTH: Cell<usize> = const { Cell::new(0) };
    }
    /// A decoder that works in parallel, as the renderer does: its thread joins the loop and
    /// may wait for the parts other threads took.
    #[derive(Default)]
    struct Parallel {
        calls: AtomicUsize,
        deepest: AtomicUsize,
        active: AtomicUsize,
        peak_active: AtomicUsize,
    }
    impl FootageSource for Parallel {
        fn frame(&self, _: ItemId, _: &Footage, _: Tick) -> Option<Arc<Image>> {
            let d = DEPTH.get() + 1;
            DEPTH.set(d);
            self.deepest.fetch_max(d, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_active.fetch_max(active, Ordering::SeqCst);
            (0..64).into_par_iter().for_each(|_| std::thread::sleep(std::time::Duration::from_millis(1)));
            self.active.fetch_sub(1, Ordering::SeqCst);
            DEPTH.set(d - 1);
            Some(Arc::new(Image::new(4, 4)))
        }
    }
    let mut s = Session::default();
    let cid = ItemId(s.execute("comp.new", json!({"name": "A", "width": 8, "height": 8, "duration": 10})).unwrap()["comp"].as_u64().unwrap());
    let clip = Footage {
        kind: FootageKind::Video,
        width: 4,
        height: 4,
        has_video: true,
        frame_rate: FrameRate::FPS_30,
        duration: Tick::from_seconds_f64(10.0),
        ..Default::default()
    };
    let item = Arc::make_mut(&mut s.project).add_item("clip.mov", Default::default(), None, ItemKind::Footage(clip));
    s.execute("layer.addItem", json!({"item": item.0})).unwrap();
    let footage = Arc::new(Parallel::default());
    let src = RenderSource {
        project: s.project.clone(),
        footage: footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let f = Frames::default();
    let content = f.content_of(&s.project, s.revision, cid);
    let frames = 60;
    for frame in 0..frames {
        let key = FrameKey { revision: s.revision, content, comp: cid.0, frame, scale: 1000, view: 0, opts: 0 };
        f.request(&src, key, cid, FrameRate::FPS_30.tick_of(frame), RenderOpts::default());
    }
    for _ in 0..4000 {
        if f.inflight() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(f.inflight(), 0, "every queued frame rendered");
    assert!(footage.calls.load(Ordering::SeqCst) >= frames as usize);
    assert_eq!(footage.deepest.load(Ordering::SeqCst), 1, "renders nested on a waiting thread");
    assert_eq!(footage.peak_active.load(Ordering::SeqCst), 1, "whole frames competed for the same workers and decoder");
}

#[test]
fn a_failed_active_frame_releases_the_slot_and_the_newest_viewer_request_wins() {
    use effectcraft_engine::Session;
    use effectcraft_engine::project::{Footage, FootageKind};
    use effectcraft_engine::render::Image;
    use effectcraft_engine::time::FrameRate;
    use serde_json::json;
    use std::sync::mpsc;

    struct PausedFirst {
        first: AtomicBool,
        started: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
        calls: Mutex<Vec<Tick>>,
    }
    impl FootageSource for PausedFirst {
        fn frame(&self, _: ItemId, _: &Footage, t: Tick) -> Option<Arc<Image>> {
            self.calls.lock().unwrap().push(t);
            if self.first.swap(false, Ordering::AcqRel) {
                self.started.send(()).unwrap();
                self.resume.lock().unwrap().recv().unwrap();
                panic!("synthetic decoder panic after other requests were queued");
            }
            Some(Arc::new(Image::new(4, 4)))
        }
    }
    let mut session = Session::default();
    let cid = ItemId(session.execute("comp.new", json!({"width": 8, "height": 8, "duration": 10})).unwrap()["comp"].as_u64().unwrap());
    let footage = Footage {
        kind: FootageKind::Video,
        width: 4,
        height: 4,
        has_video: true,
        frame_rate: FrameRate::FPS_30,
        duration: Tick::from_seconds_f64(10.0),
        ..Default::default()
    };
    let item = Arc::make_mut(&mut session.project).add_item("synthetic clip", Default::default(), None, ItemKind::Footage(footage));
    session.execute("layer.addItem", json!({"item": item.0})).unwrap();
    let original = serde_json::to_vec(&session.project).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let footage = Arc::new(PausedFirst { first: AtomicBool::new(true), started: started_tx, resume: Mutex::new(resume_rx), calls: Mutex::default() });
    let source = RenderSource {
        project: session.project.clone(),
        footage: footage.clone(),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    // Requests stay queued so the active render and priority handoff are deterministic.
    let frames = Frames { remote: Some(Arc::new(ParkedRemote)), ..Default::default() };
    let frame_key = |frame| FrameKey { comp: cid.0, ..key(1, frame, 0) };
    let request = |frame, urgent| frames.request_with(&source, frame_key(frame), cid, FrameRate::FPS_30.tick_of(frame), RenderOpts::default(), urgent);
    request(0, true);
    let worker = frames.worker();
    std::thread::scope(|scope| {
        let active = scope.spawn(|| worker.run_next());
        let started = started_rx.recv_timeout(std::time::Duration::from_secs(10));
        request(1, false);
        request(2, false);
        request(10, true);
        request(11, true);
        let second_started = started.is_ok() && frames.worker().run_next();
        let calls = footage.calls.lock().unwrap().clone();
        resume_tx.send(()).unwrap();
        let completed = active.join();
        started.unwrap();
        assert!(!second_started, "no second whole frame while the decoder is active");
        assert_eq!(calls.as_slice(), &[Tick::ZERO]);
        assert!(completed.unwrap());
    });
    assert!(frames.failure(&frame_key(0)).is_some());
    assert!(!frames.is_cached(&frame_key(0)));
    assert!(!frames.active_frame.load(Ordering::Acquire));
    assert!(frames.queue.lock().unwrap().running.is_empty());
    for expected in [11, 1, 2] {
        assert!(worker.run_next());
        assert!(frames.is_cached(&frame_key(expected)));
        assert_eq!(*footage.calls.lock().unwrap().last().unwrap(), FrameRate::FPS_30.tick_of(expected));
    }
    assert!(!worker.run_next());
    assert_eq!(frames.inflight(), 0);
    assert!(!frames.urgent_pending());
    assert!(!frames.is_cached(&frame_key(10)), "superseded urgent frame was dropped");
    assert_eq!(serde_json::to_vec(&session.project).unwrap(), original);
    let escaped = std::panic::catch_unwind(|| {
        frames.active_frame.store(true, Ordering::Release);
        let _active = ActiveFrame(&frames.active_frame);
        panic!("synthetic escaped worker panic");
    });
    assert!(escaped.is_err());
    assert!(!frames.active_frame.load(Ordering::Acquire));
}

#[test]
fn a_newer_viewer_frame_drops_the_ones_still_waiting() {
    /// Starts nothing, so every request stays queued.
    struct Idle;
    impl RemoteFrames for Idle {
        fn slots(&self) -> usize {
            0
        }
        fn start(&self, _: RemoteJob, _: RemoteDone) {}
    }
    let mut f = Frames::default();
    f.set_remote(Some(Arc::new(Idle)));
    let src = RenderSource {
        project: Arc::default(),
        footage: Arc::new(effectcraft_engine::render::NoFootage),
        expr: None,
        layer_cache: Arc::default(),
        gpu: None,
        gpu_display: false,
        disk: None,
    };
    let request = |k: FrameKey, urgent: bool| f.request_with(&src, k, ItemId(k.comp), Tick::ZERO, RenderOpts::default(), urgent);
    let other = FrameKey { comp: 2, ..key(1, 0, 0) };
    request(other, true);
    request(key(1, 20, 0), false);
    for frame in 0..10 {
        request(key(1, frame, 0), true);
    }
    let mut queued: Vec<(u64, i64, bool)> = f.queue.lock().unwrap().jobs.iter().map(|j| (j.key.comp, j.key.frame, j.urgent)).collect();
    queued.sort();
    assert_eq!(queued, [(1, 9, true), (1, 20, false), (2, 0, false)]);
    assert_eq!(f.inflight(), 3, "dropped frames aren't in flight: the viewer can ask again");
}

#[test]
fn markers_keep_the_frames() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let id = |v: serde_json::Value, k: &str| v[k].as_u64().unwrap();
    let outer = ItemId(id(s.execute("comp.new", json!({"name": "Outer", "width": 8, "height": 8, "duration": 1})).unwrap(), "comp"));
    let solid = id(s.execute("layer.newSolid", json!({"comp": outer.0, "color": "#ff0000"})).unwrap(), "layer");
    let f = Frames::default();
    let at = |s: &Session| f.content_of(&s.project, s.revision, outer);
    let o0 = at(&s);
    s.execute("layer.addMarker", json!({"comp": outer.0, "layers": [solid], "time": 0.5, "comment": "beat"})).unwrap();
    assert_eq!(at(&s), o0, "a marker changes no pixels, so it keeps the frames");
}

#[test]
fn markers_count_when_an_expression_can_read_them() {
    use effectcraft_engine::Session;
    use serde_json::json;
    let mut s = Session::default();
    let id = |v: serde_json::Value, k: &str| v[k].as_u64().unwrap();
    let outer = ItemId(id(s.execute("comp.new", json!({"name": "Outer", "width": 8, "height": 8, "duration": 1})).unwrap(), "comp"));
    let solid = id(s.execute("layer.newSolid", json!({"comp": outer.0, "color": "#ff0000"})).unwrap(), "layer");
    s.execute("prop.setExpression", json!({"comp": outer.0, "layer": solid, "path": "transform/opacity", "expression": "1"})).unwrap();
    let f = Frames::default();
    let at = |s: &Session| f.content_of(&s.project, s.revision, outer);
    let o0 = at(&s);
    s.execute("layer.addMarker", json!({"comp": outer.0, "layers": [solid], "time": 0.5, "comment": "beat"})).unwrap();
    assert_ne!(at(&s), o0, "an expression can read the marker, so the frames change");
}
