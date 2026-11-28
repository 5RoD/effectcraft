//! Time effects through the renderer: neighbouring frames via `EffectHost::self_at`, and the
//! layer cache staying correct while scrubbing.

use std::sync::Arc;

use effectcraft_color::Label;
use effectcraft_effects::plugin::{EffectPlugin, PluginFrame, PluginManifest, PluginParams, register_plugin};
use effectcraft_keyframe::{Keyframe, ShapePath, Value};
use effectcraft_project::build::{self, Ids};
use effectcraft_project::{Comp, ItemId, ItemKind, LayerSource, MaskMode, Project, Solid};
use effectcraft_time::{FrameRate, Tick};

/// The native effect host must retain exact temporal identity, even when seconds cannot
/// distinguish a boundary from one Tick before it. No codecs or large fixtures are needed.
#[test]
fn exact_effect_host_preserves_boundaries_neighbour_ticks_and_float_ulp_inputs() {
    use effectcraft_effects::EffectHost;
    use effectcraft_project::{BitDepth, Footage};
    use std::sync::{Arc, Mutex};
    struct Source(Mutex<Vec<Tick>>);
    impl crate::FootageSource for Source {
        fn frame(&self, _: ItemId, _: &Footage, time: Tick) -> Option<Arc<crate::Image>> {
            self.0.lock().unwrap().push(time);
            Some(Arc::new(crate::Image::filled(1, 1, [0.2, 0.3, 0.4, 1.0])))
        }
    }
    for rate in FrameRate::COMMON {
        let mut p = Project::default();
        p.settings.bit_depth = BitDepth::Bpc32;
        let comp = Comp::new(1, 1, rate, Tick::MAX);
        let cid = p.add_item("Exact host", Label::Sandstone, None, ItemKind::Comp(comp.clone().into()));
        let fid = p.add_item(
            "Generated frame",
            Label::Aqua,
            None,
            ItemKind::Footage(Footage { width: 1, height: 1, duration: Tick::MAX, has_video: true, frame_rate: rate, ..Default::default() }),
        );
        for name in ["self", "auxiliary"] {
            let mut layer = build::layer(&mut p, &comp, name, LayerSource::Footage { item: fid }, (1, 1), None);
            layer.start_time = rate.tick_of(-37);
            p.comp_mut(cid).unwrap().layers.push(layer);
        }
        let source = Source(Mutex::new(Vec::new()));
        let renderer = crate::Renderer::new(&p, &source, crate::RenderOpts::default());
        let comp = p.comp(cid).unwrap();
        for frame in [-31_000_003, -37, -1, 0, 1, 37, 31_000_003] {
            let boundary = rate.tick_of(frame);
            let mut times: Vec<_> = [-7, -1, 0, 1, 7].into_iter().map(|delta| Tick(boundary.0 + delta)).collect();
            let mut seconds = boundary.seconds();
            for _ in 0..4 {
                seconds = seconds.next_down();
            }
            for _ in 0..9 {
                times.push(Tick::from_seconds_f64(seconds));
                seconds = seconds.next_up();
            }
            for time in times {
                let ctx = crate::EvalCtx::new(&p, cid, comp, comp.layers[0].comp_time(time));
                let host = crate::FxHost { r: &renderer, ctx: &ctx, layer: &comp.layers[0], origin: [0.0; 2], index: 0, original: None };
                assert_eq!(host.time_ticks(), Some((time, ctx.time)));
                source.0.lock().unwrap().clear();
                assert!(host.self_at_tick(time, 0).is_some());
                assert!(host.layer_at_tick(comp.layers[1].id.0, comp.layers[1].comp_time(time), false).is_some());
                assert_eq!(*source.0.lock().unwrap(), vec![time, time], "rate={rate:?}, frame={frame}, time={time:?}");
                assert_eq!(rate.frame_at(source.0.lock().unwrap()[0]), rate.frame_at(time));
            }
        }
    }
}

fn render(p: &Project, cid: ItemId, t: f64, cache: Option<&crate::LayerCache>) -> crate::Image {
    let mut r = crate::Renderer::new(p, &crate::NoFootage, crate::RenderOpts::default());
    r.cache = cache;
    r.comp_frame(cid, Tick::from_seconds_f64(t))
}

#[test]
fn timewarp_missing_precomp_samples_do_not_show_the_current_frame() {
    let mut project = Project::default();
    let source = Comp::new(8, 8, FrameRate::FPS_120, Tick::from_seconds_f64(1.0));
    let source_id = project.add_item("Source", Label::Aqua, None, ItemKind::Comp(source.clone().into()));
    let solid_id = project.add_item("Card", Label::Red, None, ItemKind::Solid(Solid { color: [0.8, 0.4, 0.2], width: 8, height: 8, pixel_aspect: 1.0 }));
    let card = build::layer(&mut project, &source, "Card", LayerSource::Solid { item: solid_id }, (8, 8), None);
    project.comp_mut(source_id).unwrap().layers.push(card);
    let main = Comp::new(8, 8, FrameRate::FPS_120, Tick::from_seconds_f64(1.0));
    let main_id = project.add_item("Retimed", Label::Sandstone, None, ItemKind::Comp(main.clone().into()));
    let mut layer = build::layer(&mut project, &main, "Source", LayerSource::Comp { item: source_id }, (8, 8), None);
    let spec = effectcraft_effects::find("ec.time.timewarp").unwrap();
    let mut next = project.next_id;
    let mut effect = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [8.0; 2]);
    effect.prop_mut("adjustTimeBy").unwrap().value = Value::Enum(1);
    layer.props.sub_mut("effects").unwrap().children.push(effect.into());
    project.next_id = next;
    project.comp_mut(main_id).unwrap().layers.push(layer);
    let cache = crate::LayerCache::default();
    for method in 0..=2 {
        project.comp_mut(main_id).unwrap().layers[0].props.prop_mut("effects/#1/method").unwrap().value = Value::Enum(method);
        // Before the source, after its end, then valid again: include repeated cached seeks.
        for frame in [-30.5, 150.5, 60.0, -30.5, 60.0] {
            project.comp_mut(main_id).unwrap().layers[0].props.prop_mut("effects/#1/sourceFrame").unwrap().value = Value::Scalar(frame);
            let image = render(&project, main_id, 0.5, Some(&cache));
            let expected = if frame == 60.0 { render(&project, source_id, 0.5, None) } else { crate::Image::new(8, 8) };
            assert_eq!(image.data, expected.data, "method={method}, sourceFrame={frame}");
        }
    }
}

/// A white 200×100 solid whose full-frame mask fades in (opacity 0 → 100 over 0..1 s), with
/// effect `fx` (and parameter overrides) applied.
fn scene(fx: Option<(&str, &[(&str, Value)])>) -> (Project, ItemId) {
    let mut p = Project::default();
    let comp = Comp::new(200, 100, FrameRate::FPS_30, Tick::from_seconds_f64(2.0));
    let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.clone().into()));
    let sid = p.add_item("Solid", Label::Red, None, ItemKind::Solid(Solid { color: [1.0, 1.0, 1.0], width: 200, height: 100, pixel_aspect: 1.0 }));
    let mut l = build::layer(&mut p, &comp, "Solid", LayerSource::Solid { item: sid }, (200, 100), None);
    let mut next = p.next_id;
    let mut m = build::mask(&mut Ids(&mut next), "Mask 1", ShapePath::rect([100.0, 50.0], 400.0, 200.0), MaskMode::Add, [255, 255, 0]);
    if let Some(o) = m.prop_mut("opacity") {
        o.keys = vec![Keyframe::new(Tick::ZERO, Value::Scalar(0.0)), Keyframe::new(Tick::from_seconds_f64(1.0), Value::Scalar(100.0))];
    }
    l.props.sub_mut("masks").unwrap().children.push(m.into());
    if let Some((id, vals)) = fx {
        let spec = effectcraft_effects::find(id).unwrap();
        let mut g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [200.0, 100.0]);
        for (k, v) in vals {
            g.prop_mut(k).unwrap().value = v.clone();
        }
        l.props.sub_mut("effects").unwrap().children.push(g.into());
    }
    p.next_id = next;
    p.comp_mut(cid).unwrap().layers.push(l);
    (p, cid)
}

fn alpha(img: &crate::Image) -> f32 {
    img.get(100, 50)[3]
}

#[test]
fn timewarp_animated_speed_accumulates_motion_independently_of_seek_order() {
    let (mut project, cid) = scene(Some(("ec.time.timewarp", &[("method", Value::Enum(1))])));
    project.settings.bit_depth = effectcraft_project::BitDepth::Bpc32;
    let rate = project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap();
    rate.keys = vec![Keyframe::new(Tick::ZERO, Value::Scalar(50.0)), Keyframe::new(Tick::from_seconds_f64(2.0), Value::Scalar(150.0))];
    let (mut reference, reference_cid) = scene(None);
    reference.settings.bit_depth = effectcraft_project::BitDepth::Bpc32;
    let cache = crate::LayerCache::default();
    for time in [1.0, 0.5, 0.9, 0.0, 0.5, 1.2, 0.9] {
        // Integral of (50 + 50*t)% from zero: 0.5*t + 0.25*t².
        let expected = alpha(&render(&reference, reference_cid, 0.5 * time + 0.25 * time * time, None));
        for cached in [None, Some(&cache)] {
            let actual = alpha(&render(&project, cid, time, cached));
            assert!((actual - expected).abs() < 2e-6, "time {time}: {actual} != {expected}");
        }
    }
    // Freeze then reverse: a zero/negative current speed must not discard prior travel.
    let speed = project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap();
    speed.keys = vec![
        Keyframe::new(Tick::ZERO, Value::Scalar(100.0)).hold(),
        Keyframe::new(Tick::from_seconds_f64(0.5), Value::Scalar(0.0)).hold(),
        Keyframe::new(Tick::from_seconds_f64(1.0), Value::Scalar(-100.0)).hold(),
    ];
    for (time, source) in [(0.75, 0.5), (1.25, 0.25), (0.75, 0.5)] {
        let expected = alpha(&render(&reference, reference_cid, source, None));
        let actual = alpha(&render(&project, cid, time, Some(&cache)));
        assert!((actual - expected).abs() < 2e-6, "freeze/reverse at {time}: {actual} != {expected}");
    }
}

#[test]
fn timewarp_integral_cache_reuses_curves_but_never_holds_old_property_trees() {
    use std::sync::Arc;
    let (mut project, cid) = scene(Some(("ec.time.timewarp", &[])));
    let speed = project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap();
    speed.keys = vec![Keyframe::new(Tick::ZERO, Value::Scalar(50.0)), Keyframe::new(Tick::from_seconds_f64(1.0), Value::Scalar(100.0))];
    let cache = crate::LayerCache::default();
    let tree = &project.comp(cid).unwrap().layers[0].props;
    let weak = tree.downgrade();
    let first = cache.scalar_integral(tree, tree.prop("effects/#1/speed").unwrap()).unwrap();
    for _ in 0..100 {
        assert!(Arc::ptr_eq(&first, &cache.scalar_integral(tree, tree.prop("effects/#1/speed").unwrap()).unwrap()));
    }
    project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap().keys[1].value = Value::Scalar(200.0);
    assert!(weak.upgrade().is_none(), "prepared curves must not retain document trees");
    let tree = &project.comp(cid).unwrap().layers[0].props;
    let next = cache.scalar_integral(tree, tree.prop("effects/#1/speed").unwrap()).unwrap();
    assert!(!Arc::ptr_eq(&first, &next));
    assert!(next.between(Tick::ZERO, Tick::from_seconds_f64(1.0)).unwrap() > first.between(Tick::ZERO, Tick::from_seconds_f64(1.0)).unwrap());
}

#[test]
fn timewarp_shutter_samples_follow_a_speed_change_inside_the_exposure() {
    let (mut project, cid) = scene(Some((
        "ec.time.timewarp",
        &[
            ("method", Value::Enum(1)),
            ("motionBlur/enableMotionBlur", Value::Bool(true)),
            ("motionBlur/shutterSamples", Value::Scalar(3.0)),
            ("motionBlur/shutterControl", Value::Enum(1)),
            ("motionBlur/shutterAngle", Value::Scalar(180.0)),
        ],
    )));
    project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap().keys =
        vec![Keyframe::new(Tick::ZERO, Value::Scalar(100.0)).hold(), Keyframe::new(Tick::from_seconds_f64(0.5), Value::Scalar(0.0)).hold()];
    project.settings.bit_depth = effectcraft_project::BitDepth::Bpc32;
    let actual = alpha(&render(&project, cid, 0.49, Some(&crate::LayerCache::default())));
    let expected = (0.49 + 0.49 + 0.5 / 30.0 / 2.0 + 0.5) / 3.0;
    assert!((actual - expected).abs() < 2e-6, "shutter must freeze at source 0.5: {actual} != {expected}");
}

#[test]
fn timewarp_native_rate_integration_keeps_ticks_and_evaluates_expressions_in_layer_time() {
    use effectcraft_effects::EffectHost;
    use effectcraft_project::Expression;
    struct Rate;
    impl crate::eval::ExprHost for Rate {
        fn eval(&self, ctx: &crate::EvalCtx, layer: &effectcraft_project::Layer, _: &effectcraft_project::Property, _: &Value) -> Result<Value, String> {
            Ok(Value::Scalar(50.0 + 50.0 * layer.layer_time(ctx.time).seconds()))
        }
    }
    let (mut project, cid) = scene(Some(("ec.time.timewarp", &[])));
    let layer = &mut project.comp_mut(cid).unwrap().layers[0];
    layer.start_time = Tick::from_seconds_f64(0.2);
    layer.stretch = 200.0;
    layer.props.prop_mut("effects/#1/speed").unwrap().keys =
        vec![Keyframe::new(Tick::ZERO, Value::Scalar(100.0)).eased(), Keyframe::new(Tick::from_seconds_f64(1.0), Value::Scalar(100.0)).eased()];
    let cache = crate::LayerCache::default();
    let run = |project: &Project, expr: Option<&dyn crate::eval::ExprHost>, at: Tick| {
        let mut r = crate::Renderer::new(project, &crate::NoFootage, crate::RenderOpts::default());
        r.cache = Some(&cache);
        r.expr = expr;
        let comp = project.comp(cid).unwrap();
        let layer = &comp.layers[0];
        let ctx = crate::EvalCtx { expr, ..crate::EvalCtx::new(project, cid, comp, layer.comp_time(at)) };
        let host = crate::FxHost { r: &r, ctx: &ctx, layer, origin: [0.0; 2], index: 0, original: None };
        host.integrated_time("speed", 100.0, at).unwrap()
    };
    for at in [Tick(FrameRate::FPS_120.tick_of(31_000_003).0 - 1), Tick::from_seconds_f64(-0.5)] {
        assert_eq!(run(&project, None, at).unwrap(), at, "constant keyed 100% retains individual Ticks");
    }
    for key in &mut project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap().keys {
        key.value = Value::Scalar(-100.0);
    }
    for delta in [-1, 0, 1] {
        let at = Tick(FrameRate::FPS_120.tick_of(31_000_003).0 + delta);
        let actual = run(&project, None, at).unwrap();
        assert_eq!(actual, Tick(-at.0), "constant keyed reverse playback retains individual Ticks");
        assert_eq!(FrameRate::FPS_120.frame_at(actual), FrameRate::FPS_120.frame_at(Tick(-at.0)));
    }
    assert!(run(&project, None, Tick::MIN).unwrap_err().contains("supported source-time range"));
    assert_eq!(run(&project, None, Tick::MAX).unwrap(), Tick(-Tick::MAX.0));
    for key in &mut project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap().keys {
        key.value = Value::Scalar(0.0);
    }
    assert_eq!(run(&project, None, Tick::MIN).unwrap(), Tick::ZERO);
    assert_eq!(run(&project, None, Tick::MAX).unwrap(), Tick::ZERO);
    project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap().expr = Some(Expression { text: "50+time*50".into(), enabled: true });
    for seconds in [0.5, 1.0, -0.5] {
        let expected = Tick::from_seconds_f64(0.5 * seconds + 0.25 * seconds * seconds);
        let actual = run(&project, Some(&Rate), Tick::from_seconds_f64(seconds)).unwrap();
        assert!((actual.0 - expected.0).abs() <= 2, "expression area {seconds}: {actual:?} != {expected:?}");
    }
    assert!(run(&project, None, Tick::from_seconds_f64(1.0)).unwrap_err().contains("expression evaluator"));

    let rate = project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap();
    rate.expr = None;
    let tick = Tick::from_seconds_f64;
    rate.keys = vec![
        Keyframe::new(tick(-2.0), Value::Scalar(50.0)).hold(),
        Keyframe::new(tick(-1.03), Value::Scalar(100.0)).hold(),
        Keyframe::new(tick(1.03), Value::Scalar(50.0)).hold(),
    ];
    for (at, expected) in [(-2.0, -1.515), (1.2, 1.115), (2.0, 1.515)] {
        assert_eq!(run(&project, None, tick(at)).unwrap(), tick(expected));
    }
    let rate = project.comp_mut(cid).unwrap().layers[0].props.prop_mut("effects/#1/speed").unwrap();
    rate.keys[0].value = Value::Scalar(f64::NAN);
    assert!(run(&project, None, tick(-2.0)).is_err(), "non-finite keyed Speed must return an error");
}

#[test]
fn posterize_time_holds_frames() {
    let (p, cid) = scene(Some(("ec.time.posterizetime", &[("frameRate", Value::Scalar(4.0))])));
    for (t, want) in [(0.3, 0.25), (0.45, 0.25), (0.5, 0.5), (0.74, 0.5), (0.8, 0.75)] {
        let a = alpha(&render(&p, cid, t, None));
        assert!((a - want).abs() < 0.01, "t={t}: {a}");
    }
    let (plain, cid) = scene(None);
    assert!((alpha(&render(&plain, cid, 0.3, None)) - 0.3).abs() < 0.01);
}

#[test]
fn echo_blends_neighbouring_frames() {
    let vals = [("echoTime", Value::Scalar(-0.1)), ("numberOfEchoes", Value::Scalar(2.0)), ("decay", Value::Scalar(0.5))];
    let (p, cid) = scene(Some(("ec.time.echo", &vals)));
    let a = alpha(&render(&p, cid, 0.3, None));
    let want = 0.3 + 0.5 * 0.2 + 0.25 * 0.1;
    assert!((a - want).abs() < 0.01, "{a} vs {want}");
}

/// Time effects see the effects applied before them, as After Effects renders them (SceneYard
/// "Task Preparation UI": Echo after CC Particle Systems II echoed the black solid under the
/// fireworks and blacked out the white page). Fill (red) then Echo: the echoes are red.
#[test]
fn time_effects_see_the_effects_before_them() {
    let (mut p, cid) = scene(Some(("ec.generate.fill", &[])));
    let spec = effectcraft_effects::find("ec.time.echo").unwrap();
    let mut next = p.next_id;
    let mut g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [200.0, 100.0]);
    g.prop_mut("numberOfEchoes").unwrap().value = Value::Scalar(0.0);
    p.next_id = next;
    p.comp_mut(cid).unwrap().layers[0].props.sub_mut("effects").unwrap().children.push(g.into());
    let c = render(&p, cid, 1.5, None).get(100, 50);
    assert!(c[0] > 0.99 && c[1] < 0.01 && c[2] < 0.01 && c[3] > 0.99, "{c:?}");
}

#[test]
fn time_difference_of_static_layer_is_black() {
    let mut p = Project::default();
    let comp = Comp::new(64, 32, FrameRate::FPS_30, Tick::from_seconds_f64(2.0));
    let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.clone().into()));
    let sid = p.add_item("Solid", Label::Red, None, ItemKind::Solid(Solid { color: [0.8, 0.4, 0.2], width: 64, height: 32, pixel_aspect: 1.0 }));
    let mut l = build::layer(&mut p, &comp, "Solid", LayerSource::Solid { item: sid }, (64, 32), None);
    let spec = effectcraft_effects::find("ec.time.timedifference").unwrap();
    let mut next = p.next_id;
    let mut g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [64.0, 32.0]);
    g.prop_mut("timeOffset").unwrap().value = Value::Scalar(-0.5);
    p.next_id = next;
    l.props.sub_mut("effects").unwrap().children.push(g.into());
    p.comp_mut(cid).unwrap().layers.push(l);
    let img = render(&p, cid, 1.0, None);
    assert!(img.data.iter().all(|px| px[0] == 0.0 && px[1] == 0.0 && px[2] == 0.0 && px[3] == 1.0), "{:?}", img.get(10, 10));
}

/// Scrubbing back and forth with the layer cache gives exactly the uncached frames (Echo's
/// output depends on neighbouring frames, so its key must include the layer time), and an edit
/// to the animation is picked up.
#[test]
fn cache_correct_while_scrubbing() {
    let vals = [("echoTime", Value::Scalar(-0.2)), ("numberOfEchoes", Value::Scalar(3.0)), ("decay", Value::Scalar(0.6)), ("echoOperator", Value::Enum(6))];
    let (mut p, cid) = scene(Some(("ec.time.echo", &vals)));
    let cache = crate::LayerCache::default();
    for t in [0.3, 0.5, 0.3, 1.2, 0.8, 0.5, 0.3, 1.5] {
        let a = render(&p, cid, t, Some(&cache));
        let b = render(&p, cid, t, None);
        assert_eq!(a.data, b.data, "t={t}");
    }
    let st = cache.stats();
    assert!(st.hits > 0, "{st:?}");
    // Re-key the fade (0 → 100 over 0..0.5 s): cached frames must not be served.
    p.comp_mut(cid).unwrap().layers[0].props.prop_mut("masks/#1/opacity").unwrap().keys[1].time = Tick::from_seconds_f64(0.5);
    for t in [0.3, 0.5, 0.8] {
        assert_eq!(render(&p, cid, t, Some(&cache)).data, render(&p, cid, t, None).data, "edited t={t}");
    }
}

/// A layer's input up to an effect keys only the effects before it: editing a later effect (a
/// Puppet pin being dragged, #212) keeps the input cached; editing an earlier one doesn't.
#[test]
fn input_keys_ignore_later_effects() {
    let (mut p, cid) = scene(Some(("ec.blur.gaussian", &[("blurriness", Value::Scalar(4.0))])));
    {
        let spec = effectcraft_effects::find("ec.stylize.mosaic").unwrap();
        let mut next = p.next_id;
        let g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [200.0, 100.0]);
        p.next_id = next;
        p.comp_mut(cid).unwrap().layers[0].props.sub_mut("effects").unwrap().children.push(g.into());
    }
    let key = |p: &Project| {
        let comp = p.comp(cid).unwrap();
        let ctx = crate::EvalCtx {
            project: p,
            comp_id: cid,
            comp,
            time: Tick::from_seconds_f64(0.5),
            expr: None,
            footage: None,
            property_overrides: &[],
            media_overrides: &[],
            reads: None,
        };
        let l = &comp.layers[0];
        (crate::cache::input_key(&ctx, l, 1.0, false, false, 1), crate::cache::input_key(&ctx, l, 1.0, false, false, 2))
    };
    let (one, two) = key(&p);
    assert!(one.is_some() && one != two);
    let set = |p: &mut Project, path: &str, v: f64| p.comp_mut(cid).unwrap().layers[0].props.prop_mut(path).unwrap().value = Value::Scalar(v);
    set(&mut p, "effects/#2/horizontal", 30.0);
    assert_eq!(key(&p).0, one, "the second effect doesn't change the input to it");
    assert_ne!(key(&p).1, two);
    set(&mut p, "effects/#1/blurriness", 8.0);
    assert_ne!(key(&p).0, one);
}

#[test]
fn timewarp_processed_input_retains_preceding_effects_and_applies_later_effects_once() {
    for method in 0..=2 {
        for processed in [false, true] {
            let mut project = Project::default();
            project.settings.bit_depth = effectcraft_project::BitDepth::Bpc32;
            let comp = Comp::new(16, 16, FrameRate::FPS_30, Tick::from_seconds_f64(2.0));
            let cid = project.add_item("Input processing", Label::Sandstone, None, ItemKind::Comp(comp.clone().into()));
            let sid =
                project.add_item("Red source", Label::Red, None, ItemKind::Solid(Solid { color: [1.0, 0.0, 0.0], width: 16, height: 16, pixel_aspect: 1.0 }));
            let mut layer = build::layer(&mut project, &comp, "Retimed", LayerSource::Solid { item: sid }, (16, 16), None);
            for (id, values) in [
                ("ec.generate.fill", vec![("color", Value::Color([0.0, 0.0, 1.0, 1.0]))]),
                (
                    "ec.time.timewarp",
                    vec![("method", Value::Enum(method)), ("speed", Value::Scalar(100.0)), ("processPreviousEffects", Value::Bool(processed))],
                ),
                ("ec.color.exposure", vec![("master/exposure", Value::Scalar(-1.0)), ("bypassLinearLight", Value::Bool(true))]),
            ] {
                let spec = effectcraft_effects::find(id).unwrap();
                let mut effect = effectcraft_effects::instantiate(spec, &mut Ids(&mut project.next_id), spec.name, [16.0; 2]);
                for (name, value) in values {
                    effect.prop_mut(name).unwrap().value = value;
                }
                layer.props.sub_mut("effects").unwrap().children.push(effect.into());
            }
            project.comp_mut(cid).unwrap().layers.push(layer);
            // A fractional source frame exercises Whole, Mix and Motion planning. The
            // later Exposure halves the retained red/blue prefix; applying it twice would quarter it.
            let image = crate::Renderer::new(&project, &crate::NoFootage, crate::RenderOpts::default()).comp_frame_cpu(cid, Tick::from_seconds_f64(0.51));
            let expected = if processed { [0.0, 0.0, 0.5, 1.0] } else { [0.5, 0.0, 0.0, 1.0] };
            assert!(
                image.data.iter().all(|pixel| pixel.iter().zip(expected).all(|(actual, expected)| (actual - expected).abs() < 1e-6)),
                "method={method}, processed={processed}: {:?}",
                image.get(8, 8)
            );
        }
    }
}

/// A plug-in that reads the layer's neighbouring frames (WebAssembly ABI 2) makes its layer's
/// cache key depend on the layer time, even when the source and every property are static. A
/// plug-in that does not keeps the old key (#1977: a static layer stays cached across a scrub).
#[test]
fn abi2_plugin_layers_key_on_layer_time() {
    struct NeighbourReader {
        m: PluginManifest,
    }

    impl EffectPlugin for NeighbourReader {
        fn manifest(&self) -> &PluginManifest {
            &self.m
        }

        fn render(&self, _frame: &mut PluginFrame, _params: &PluginParams, _time: f64) -> Result<(), String> {
            Ok(())
        }

        fn reads_other_times(&self) -> bool {
            true
        }
    }

    struct Plain {
        m: PluginManifest,
    }

    impl EffectPlugin for Plain {
        fn manifest(&self) -> &PluginManifest {
            &self.m
        }

        fn render(&self, _frame: &mut PluginFrame, _params: &PluginParams, _time: f64) -> Result<(), String> {
            Ok(())
        }
    }

    /// A static white solid with one plug-in effect, registered by `plugin`.
    fn plugin_scene(plugin: Arc<dyn EffectPlugin>) -> (Project, ItemId) {
        let mut p = Project::default();
        let comp = Comp::new(200, 100, FrameRate::FPS_30, Tick::from_seconds_f64(2.0));
        let cid = p.add_item("Comp", Label::Sandstone, None, ItemKind::Comp(comp.clone().into()));
        let sid = p.add_item("Solid", Label::Red, None, ItemKind::Solid(Solid { color: [1.0, 1.0, 1.0], width: 200, height: 100, pixel_aspect: 1.0 }));
        let mut l = build::layer(&mut p, &comp, "Solid", LayerSource::Solid { item: sid }, (200, 100), None);
        let spec = register_plugin(plugin).unwrap();
        let mut next = p.next_id;
        let g = effectcraft_effects::instantiate(spec, &mut Ids(&mut next), spec.name, [200.0, 100.0]);
        p.next_id = next;
        l.props.sub_mut("effects").unwrap().children.push(g.into());
        p.comp_mut(cid).unwrap().layers.push(l);
        (p, cid)
    }

    fn key(p: &Project, cid: ItemId, t: f64) -> Option<u64> {
        let comp = p.comp(cid).unwrap();
        let ctx = crate::EvalCtx {
            project: p,
            comp_id: cid,
            comp,
            time: Tick::from_seconds_f64(t),
            expr: None,
            footage: None,
            property_overrides: &[],
            media_overrides: &[],
            reads: None,
        };
        crate::cache::layer_key(&ctx, &comp.layers[0], 1.0, false, false)
    }

    let manifest = |id: &str| PluginManifest {
        api: 2,
        id: id.into(),
        name: "Key".into(),
        category: "Test Plug-ins".into(),
        version: "1".into(),
        author: String::new(),
        description: String::new(),
        params: vec![],
    };

    let (plain, c1) = plugin_scene(Arc::new(Plain { m: manifest("org.test.render.time-key.plain") }));
    assert_eq!(key(&plain, c1, 0.25), key(&plain, c1, 0.5), "a plain plug-in keeps the old key");
    let (reader, c2) = plugin_scene(Arc::new(NeighbourReader { m: manifest("org.test.render.time-key.reader") }));
    assert_ne!(key(&reader, c2, 0.25), key(&reader, c2, 0.5), "an ABI 2 plug-in keys on the layer time");
}
