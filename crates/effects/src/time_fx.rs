//! Time effects (Effect > Time): Echo, Posterize Time, Time Difference, Time Displacement,
//! Timewarp, Temporal Motion Blur, Temporal Blend and Pixel Motion Blur.
//!
//! These read the layer at *other* layer times through [`EffectHost::self_at`]: its source with
//! its masks and the effects applied before them, as After Effects renders them (SceneYard:
//! Echo after Particle Emitter 2D echoes the fireworks, not the black solid under them;
//! Posterize Time after Turbulent Displace steps the displacement). Timewarp is the exception:
//! it retimes the layer's source with its masks and ignores the effects above it (After
//! Effects 2026: a red solid with a Gradient Ramp and then Timewarp shows the red solid).
//! Without a host (tests, thumbnails) they pass their input through.
//!
//! Timewarp's Pixel Motion estimates block-matching optical flow between neighbouring frames
//! ([`effectcraft_raster::flow`]); Pixel Motion Blur averages synthesized sub-frame samples.
//!
//! [`EffectHost::self_at`]: crate::EffectHost::self_at

use effectcraft_keyframe::Value;
use effectcraft_project::ParamUi;
use effectcraft_raster::{Image, Px};
use rayon::prelude::*;

use effectcraft_raster::flow::Flow;

use crate::util::{fit_layer, unpremul};
use crate::{Buf, EffectCtx, EffectSpec, num, p, popup, slider};

fn spec(id: &'static str, name: &'static str, params: Vec<crate::ParamSpec>, render: crate::RenderFn) -> EffectSpec {
    EffectSpec { id, name, category: "Time", params, render: crate::EffectRender::Legacy(render), gpu: false, float: true }
}

fn checked_spec(id: &'static str, name: &'static str, params: Vec<crate::ParamSpec>, render: crate::CheckedRenderFn) -> EffectSpec {
    EffectSpec { id, name, category: "Time", params, render: crate::EffectRender::Checked(render), gpu: true, float: true }
}

pub fn specs() -> Vec<EffectSpec> {
    vec![
        spec(
            "ec.time.echo",
            "Echo",
            vec![
                p("echoTime", "Echo Time (seconds)", num(-1.0 / 30.0), slider(-30.0, 30.0, -5.0, 5.0, 3)),
                p("numberOfEchoes", "Number Of Echoes", num(1.0), slider(0.0, 255.0, 0.0, 30.0, 0)),
                p("startingIntensity", "Starting Intensity", num(1.0), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("decay", "Decay", num(1.0), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p(
                    "echoOperator",
                    "Echo Operator",
                    Value::Enum(0),
                    popup(&["Add", "Maximum", "Minimum", "Screen", "Composite In Back", "Composite In Front", "Blend"]),
                ),
            ],
            echo,
        ),
        spec("ec.time.posterizetime", "Posterize Time", vec![p("frameRate", "Frame Rate", num(12.0), slider(0.1, 99.0, 1.0, 60.0, 1))], posterize_time),
        spec(
            "ec.time.timedifference",
            "Time Difference",
            vec![
                p("targetLayer", "Target", Value::Layer(None), ParamUi::Layer),
                p("timeOffset", "Time Offset (sec)", num(0.0), slider(-30.0, 30.0, -5.0, 5.0, 3)),
                p("contrast", "Contrast", num(0.0), slider(0.0, 100.0, 0.0, 100.0, 1)),
                p("absoluteDifference", "Absolute Difference", Value::Bool(true), ParamUi::Checkbox),
                p(
                    "alphaChannel",
                    "Alpha Channel",
                    Value::Enum(0),
                    popup(&[
                        "Original",
                        "Target",
                        "Blend",
                        "Max",
                        "Full On",
                        "Lightness Of Result",
                        "Max Of Result",
                        "Alpha Difference",
                        "Alpha Difference Only",
                    ]),
                ),
            ],
            time_difference,
        ),
        spec(
            "ec.time.timedisplacement",
            "Time Displacement",
            vec![
                p("displacementMapLayer", "Time Displacement Layer", Value::Layer(None), ParamUi::Layer),
                p("maxDisplacementTime", "Max Displacement Time (sec)", num(1.0), slider(-30.0, 30.0, -5.0, 5.0, 2)),
                p("timeResolution", "Time Resolution (fps)", num(60.0), slider(1.0, 999.0, 1.0, 120.0, 1)),
                p("stretchMap", "Stretch Map To Fit", Value::Bool(true), ParamUi::Checkbox),
            ],
            time_displacement,
        ),
        checked_spec(
            "ec.time.timewarp",
            "Timewarp",
            vec![
                p("method", "Method", Value::Enum(2), popup(&["Whole Frames", "Frame Mix", "Pixel Motion"])),
                p("adjustTimeBy", "Adjust Time By", Value::Enum(0), popup(&["Speed", "Source Frame"])),
                p("speed", "Speed", num(50.0), slider(-10000.0, 10000.0, 0.0, 200.0, 1)),
                p("sourceFrame", "Source Frame", num(0.0), slider(-100000.0, 100000.0, 0.0, 300.0, 1)),
                p("processPreviousEffects", "Process Previous Effects", Value::Bool(false), ParamUi::Checkbox),
                p("tuning/vectorDetail", "Vector Detail", num(20.0), slider(0.0, 100.0, 0.0, 100.0, 1)),
                p("tuning/smoothing/globalSmoothness", "Global Smoothness", num(0.5), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("tuning/smoothing/localSmoothness", "Local Smoothness", num(0.5), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("tuning/smoothing/smoothingIterations", "Smoothing Iterations", num(20.0), slider(0.0, 200.0, 0.0, 100.0, 0)),
                p("tuning/buildFromOneImage", "Build From One Image", Value::Bool(false), ParamUi::Checkbox),
                p("tuning/correctLuminanceChanges", "Correct Luminance Changes", Value::Bool(false), ParamUi::Checkbox),
                p("tuning/filtering", "Filtering", Value::Enum(0), popup(&["Normal", "Extreme"])),
                p("tuning/errorThreshold", "Error Threshold", num(10.0), slider(0.0, 100.0, 0.0, 100.0, 1)),
                p("tuning/blockSize", "Block Size", num(8.0), slider(4.0, 64.0, 4.0, 32.0, 0)),
                p("tuning/weighting/redWeighting", "Red Weighting", num(0.3), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("tuning/weighting/greenWeighting", "Green Weighting", num(0.59), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("tuning/weighting/blueWeighting", "Blue Weighting", num(0.11), slider(0.0, 1.0, 0.0, 1.0, 2)),
                p("motionBlur/enableMotionBlur", "Enable Motion Blur", Value::Bool(false), ParamUi::Checkbox),
                p("motionBlur/shutterControl", "Shutter Control", Value::Enum(0), popup(&["Automatic", "Manual"])),
                p("motionBlur/shutterAngle", "Shutter Angle", num(180.0), slider(0.0, 720.0, 0.0, 360.0, 1)),
                p("motionBlur/shutterSamples", "Shutter Samples", num(5.0), slider(1.0, 64.0, 1.0, 32.0, 0)),
                p("matteLayer", "Matte Layer", Value::Layer(None), ParamUi::Layer),
                p("matteChannel", "Matte Channel", Value::Enum(0), popup(&TW_MATTE_CHANNELS)),
                p("warpLayer", "Warp Layer", Value::Layer(None), ParamUi::Layer),
                p("show", "Show", Value::Enum(0), popup(&TW_SHOW)),
                p("sourceCrops/leftCrop", "Left Crop", num(0.0), slider(0.0, 4000.0, 0.0, 100.0, 0)),
                p("sourceCrops/rightCrop", "Right Crop", num(0.0), slider(0.0, 4000.0, 0.0, 100.0, 0)),
                p("sourceCrops/bottomCrop", "Bottom Crop", num(0.0), slider(0.0, 4000.0, 0.0, 100.0, 0)),
                p("sourceCrops/topCrop", "Top Crop", num(0.0), slider(0.0, 4000.0, 0.0, 100.0, 0)),
            ],
            crate::timewarp::render_checked,
        ),
        spec(
            "ec.time.ccforcemotionblur",
            "Temporal Motion Blur",
            vec![
                p("motionBlurLevels", "Motion Blur Levels", num(8.0), slider(2.0, 64.0, 2.0, 32.0, 0)),
                p("overrideShutterAngle", "Override Shutter Angle", Value::Bool(true), ParamUi::Checkbox),
                p("shutterAngle", "Shutter Angle", num(180.0), slider(0.0, 3600.0, 0.0, 360.0, 1)),
                p("nativeMotionBlur", "Native Motion Blur", Value::Enum(0), popup(&["Off", "On"])),
            ],
            force_motion_blur,
        ),
        spec(
            "ec.time.ccwidetime",
            "Temporal Blend",
            vec![
                p("forwardSteps", "Forward Steps", num(3.0), slider(0.0, 45.0, 0.0, 15.0, 0)),
                p("backwardSteps", "Backward Steps", num(3.0), slider(0.0, 45.0, 0.0, 15.0, 0)),
                p("nativeMotionBlur", "Native Motion Blur", Value::Enum(0), popup(&["Off", "On"])),
            ],
            wide_time,
        ),
        checked_spec(
            "ec.time.pixelmotionblur",
            "Pixel Motion Blur",
            vec![
                p("shutterControl", "Shutter Control", Value::Enum(0), popup(&["Automatic", "Manual"])),
                p("shutterAngle", "Shutter Angle", num(180.0), slider(0.0, 720.0, 0.0, 360.0, 1)),
                p("shutterSamples", "Shutter Samples", num(16.0), slider(1.0, 64.0, 1.0, 32.0, 0)),
                p("vectorDetail", "Vector Detail", num(20.0), slider(0.0, 100.0, 0.0, 100.0, 1)),
            ],
            crate::timewarp::pmb_render_checked,
        ),
    ]
}

// ---------------------------------------------------------------- frame access

/// Frames of the layer at several layer times, resampled onto one common pixel grid.
struct Frames {
    /// Template buffer (geometry of the output: offset/scale/size).
    grid: Buf,
    imgs: Vec<Image>,
}

/// Fetch the layer (source + masks + the effects before this one) at layer times `times`.
/// `None` without a host.
fn fetch(ctx: &EffectCtx, times: &[f64]) -> Option<Frames> {
    fetch_with(ctx, times, usize::MAX)
}

/// [`fetch`] with the first `effects` effects of the stack only (0: source and masks).
fn fetch_with(ctx: &EffectCtx, times: &[f64], effects: usize) -> Option<Frames> {
    let host = ctx.env.host?;
    // Dedupe times (sub-microsecond differences are the same frame).
    let mut uniq: Vec<i64> = times.iter().map(|t| (t * 1e6).round() as i64).collect();
    uniq.sort_unstable();
    uniq.dedup();
    // Every effect before this one (the host bounds the count to them).
    let bufs: Vec<(i64, Option<Buf>)> = uniq.iter().map(|&k| (k, host.self_at(k as f64 / 1e6, effects))).collect();
    let first = bufs.iter().find_map(|(_, b)| b.as_ref())?;
    let scale = first.scale;
    // Union of every frame's extent in layer pixels (offset = where layer (0,0) sits).
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for b in bufs.iter().filter_map(|(_, b)| b.as_ref()) {
        let k = scale / b.scale.max(1e-9);
        x0 = x0.min(-b.offset[0] * k);
        y0 = y0.min(-b.offset[1] * k);
        x1 = x1.max((b.img.width as f64 - b.offset[0]) * k);
        y1 = y1.max((b.img.height as f64 - b.offset[1]) * k);
    }
    let (x0, y0) = (x0.floor(), y0.floor());
    let w = ((x1.ceil() - x0) as u32).clamp(1, 16384);
    let h = ((y1.ceil() - y0) as u32).clamp(1, 16384);
    let grid = Buf { img: Image::new(w, h), offset: [-x0, -y0], scale };
    let place = |b: &Buf| -> Image {
        if (b.scale - scale).abs() < 1e-9 && b.img.width == w && b.img.height == h && (b.offset[0] + x0).abs() < 1e-6 && (b.offset[1] + y0).abs() < 1e-6 {
            return b.img.clone();
        }
        let k = b.scale / scale;
        let same_scale = (k - 1.0).abs() < 1e-9;
        let dx = b.offset[0] + x0;
        let dy = b.offset[1] + y0;
        let mut out = Image::new(w, h);
        let ow = w as usize;
        out.data.par_chunks_mut(ow).enumerate().for_each(|(y, row)| {
            for (x, px) in row.iter_mut().enumerate() {
                *px = if same_scale && dx.fract() == 0.0 && dy.fract() == 0.0 {
                    b.img.get(x as i64 + dx as i64, y as i64 + dy as i64)
                } else {
                    let sx = (x as f64 + 0.5) * k + dx - 0.5;
                    let sy = (y as f64 + 0.5) * k + dy - 0.5;
                    b.img.sample_bilinear(sx + 0.5, sy + 0.5)
                };
            }
        });
        out
    };
    let placed: Vec<(i64, Image)> = bufs.iter().map(|(k, b)| (*k, b.as_ref().map(place).unwrap_or_else(|| Image::new(w, h)))).collect();
    let imgs = times
        .iter()
        .map(|t| {
            let k = (t * 1e6).round() as i64;
            placed.iter().find(|(q, _)| *q == k).map(|(_, i)| i.clone()).unwrap_or_else(|| Image::new(w, h))
        })
        .collect();
    Some(Frames { grid, imgs })
}

/// The layer's frames at layer times `times` placed on one grid (the GPU Echo / Posterize Time,
/// effectcraft-gpu `fx_noise`): (grid buffer, one image per time). `None` without a host.
pub fn time_frames(ctx: &EffectCtx, times: &[f64]) -> Option<(Buf, Vec<Image>)> {
    fetch(ctx, times).map(|f| (f.grid, f.imgs))
}

fn with_img(grid: Buf, img: Image) -> Buf {
    Buf { img, ..grid }
}

/// Weighted average of frames (weights sum to 1 for a plain average).
fn average(frames: &[Image], weights: &[f32]) -> Image {
    let w = frames[0].width;
    let h = frames[0].height;
    let mut out = Image::new(w, h);
    out.data.par_iter_mut().enumerate().for_each(|(i, o)| {
        let mut acc = [0.0f32; 4];
        for (f, k) in frames.iter().zip(weights) {
            let p = f.data[i];
            for c in 0..4 {
                acc[c] += p[c] * k;
            }
        }
        *o = acc;
    });
    out
}

fn mean_of(ctx: &EffectCtx, b: Buf, times: &[f64]) -> Buf {
    if times.is_empty() {
        return b;
    }
    let Some(fr) = fetch(ctx, times) else { return b };
    let k = 1.0 / times.len() as f32;
    let img = average(&fr.imgs, &vec![k; times.len()]);
    with_img(fr.grid, img)
}

// ---------------------------------------------------------------- Echo

/// Echo: the layer at the current time and `numberOfEchoes` earlier (or later) times
/// `echoTime` apart, each weighted Starting Intensity × Decay^i and combined by the Echo Operator
/// (Add, Maximum, Minimum, Screen, Composite In Back, Composite In Front, Blend).
fn echo(ctx: &EffectCtx, b: Buf) -> Buf {
    let n = ctx.params.f("numberOfEchoes").round().clamp(0.0, 255.0) as usize;
    let dt = ctx.params.f("echoTime");
    let start = ctx.params.f("startingIntensity").clamp(0.0, 1.0) as f32;
    let decay = ctx.params.f("decay").clamp(0.0, 1.0) as f32;
    let op = ctx.params.e("echoOperator");
    let times: Vec<f64> = (0..=n).map(|i| ctx.time + i as f64 * dt).collect();
    let Some(fr) = fetch(ctx, &times) else { return b };
    let weights: Vec<f32> = (0..=n).map(|i| start * decay.powi(i as i32)).collect();
    let w = fr.grid.img.width;
    let h = fr.grid.img.height;
    let mut out = Image::new(w, h);
    let imgs = &fr.imgs;
    out.data.par_iter_mut().enumerate().for_each(|(i, o)| {
        let mut acc: Px = match op {
            2 => [f32::MAX; 4],
            _ => [0.0; 4],
        };
        for (f, &k) in imgs.iter().zip(&weights) {
            let p = f.data[i];
            let q = [p[0] * k, p[1] * k, p[2] * k, p[3] * k];
            match op {
                // Maximum / Minimum
                1 => (0..4).for_each(|c| acc[c] = acc[c].max(q[c])),
                2 => (0..4).for_each(|c| acc[c] = acc[c].min(q[c])),
                // Screen
                3 => (0..4).for_each(|c| acc[c] = acc[c] + q[c] - acc[c] * q[c]),
                // Composite In Back: the layer goes in back, each echo is composited over what
                // is there, the oldest on top, with its weight as opacity (After Effects 2026,
                // opaque layer, one and three echoes). Whether the weight scales the alpha of a
                // transparent layer's echo or fades it is not measured.
                4 => {
                    let ia = 1.0 - q[3];
                    (0..4).for_each(|c| acc[c] = q[c] + acc[c] * ia);
                }
                // Composite In Front: the layer stays in front, each echo goes behind what is
                // there (After Effects 2026: an opaque layer hides its echo).
                5 => {
                    let ia = 1.0 - acc[3];
                    (0..4).for_each(|c| acc[c] += q[c] * ia);
                }
                // Add, and Blend: After Effects 2026 sums the weighted frames for Blend as well,
                // with no normalisation (3 echoes at intensity 1 give 4x the layer; intensity
                // 0.5, decay 0.5 and 2 echoes give alpha 0.875).
                _ => (0..4).for_each(|c| acc[c] += q[c]),
            }
        }
        if op == 2 && acc[0] == f32::MAX {
            acc = [0.0; 4];
        }
        acc[3] = acc[3].clamp(0.0, 1.0);
        for c in 0..3 {
            acc[c] = acc[c].max(0.0);
        }
        *o = acc;
    });
    with_img(fr.grid, out)
}

// ---------------------------------------------------------------- Posterize Time

/// The layer time Posterize Time holds at `t` for `rate` frames per second.
pub fn posterized_time(t: f64, rate: f64) -> f64 {
    if rate <= 0.0 {
        return t;
    }
    ((t * rate) + 1e-6).floor() / rate
}

fn posterize_time(ctx: &EffectCtx, b: Buf) -> Buf {
    let tt = posterized_time(ctx.time, ctx.params.f("frameRate"));
    if ctx.env.host.is_none() {
        return b;
    }
    match fetch(ctx, &[tt]) {
        Some(mut fr) => {
            let img = fr.imgs.pop().unwrap_or_default();
            with_img(fr.grid, img)
        }
        None => b,
    }
}

// ---------------------------------------------------------------- Time Difference

fn time_difference(ctx: &EffectCtx, b: Buf) -> Buf {
    let Some(host) = ctx.env.host else { return b };
    let off = ctx.params.f("timeOffset");
    let gain = 1.0 + ctx.params.f("contrast") as f32 / 25.0;
    let abs = ctx.params.b("absoluteDifference");
    let amode = ctx.params.e("alphaChannel");
    let target_id = ctx.params.get("targetLayer").and_then(Value::as_layer);
    let (cur, target) = match target_id.and_then(|id| host.layer_at(id, ctx.env.comp_time + off, false)) {
        Some(other) => {
            let Some(mut fr) = fetch(ctx, &[ctx.time]) else { return b };
            let cur = fr.imgs.pop().unwrap_or_default();
            let tgt = fit_layer(ctx, &with_img(fr.grid.clone(), cur.clone()), &other, true);
            (with_img(fr.grid, cur), tgt)
        }
        None => {
            let Some(mut fr) = fetch(ctx, &[ctx.time, ctx.time + off]) else { return b };
            let tgt = fr.imgs.pop().unwrap_or_default();
            let cur = fr.imgs.pop().unwrap_or_default();
            (with_img(fr.grid, cur), tgt)
        }
    };
    let mut out = cur.img.clone();
    out.data.par_iter_mut().zip(target.data.par_iter()).for_each(|(o, t)| {
        let (c, ca) = unpremul(*o);
        let (d, da) = unpremul(*t);
        let mut rgb = [0.0f32; 3];
        for i in 0..3 {
            let diff = c[i] - d[i];
            rgb[i] = if abs { (diff.abs() * gain).clamp(0.0, 1.0) } else { (0.5 + diff * 0.5 * gain).clamp(0.0, 1.0) };
        }
        let light = (rgb[0].max(rgb[1]).max(rgb[2]) + rgb[0].min(rgb[1]).min(rgb[2])) * 0.5;
        let a = match amode {
            1 => da,
            2 => (ca + da) * 0.5,
            3 => ca.max(da),
            4 => 1.0,
            5 => light,
            6 => rgb[0].max(rgb[1]).max(rgb[2]),
            7 => (ca - da).abs() * gain,
            8 => {
                let a = ((ca - da).abs() * gain).clamp(0.0, 1.0);
                rgb = [1.0; 3];
                a
            }
            _ => ca,
        }
        .clamp(0.0, 1.0);
        *o = [rgb[0] * a, rgb[1] * a, rgb[2] * a, a];
    });
    Buf { img: out, ..cur }
}

// ---------------------------------------------------------------- Time Displacement

fn time_displacement(ctx: &EffectCtx, b: Buf) -> Buf {
    if ctx.env.host.is_none() {
        return b;
    }
    let max = ctx.params.f("maxDisplacementTime");
    let res = ctx.params.f("timeResolution").clamp(1.0, 999.0);
    let stretch = ctx.params.b("stretchMap");
    let Some(mut cur) = fetch(ctx, &[ctx.time]) else { return b };
    let cur_img = cur.imgs.pop().unwrap_or_default();
    let grid = with_img(cur.grid, cur_img);
    let map = match ctx.layer_param("displacementMapLayer", true) {
        Some(o) => fit_layer(ctx, &grid, &o, stretch),
        None => grid.img.clone(),
    };
    // Per pixel: luminance 0..1 → offset −max..+max, quantised to the time resolution. Keep at
    // most 64 distinct sample times (coarser steps for huge ranges).
    let span = 2.0 * max.abs() * res;
    let step = if span > 63.0 { 2.0 * max.abs() / 63.0 } else { 1.0 / res };
    let idx: Vec<i32> = map
        .data
        .par_iter()
        .map(|p| {
            let (c, a) = unpremul(*p);
            let l = if a > 0.0 { effectcraft_color::luminance(c[0], c[1], c[2]) } else { 0.5 };
            let off = (l as f64 - 0.5) * 2.0 * max;
            (off / step).round() as i32
        })
        .collect();
    let mut keys: Vec<i32> = idx.clone();
    keys.sort_unstable();
    keys.dedup();
    if keys == [0] {
        return grid;
    }
    let times: Vec<f64> = keys.iter().map(|k| ctx.time + *k as f64 * step).collect();
    let Some(fr) = fetch(ctx, &times) else { return grid };
    // Frames come back on the union grid; map the current grid into it.
    let dx = (fr.grid.offset[0] - grid.offset[0]).round() as i64;
    let dy = (fr.grid.offset[1] - grid.offset[1]).round() as i64;
    let w = grid.img.width as usize;
    let mut out = grid.img.clone();
    out.data.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let k = idx[y * w + x];
            let fi = keys.binary_search(&k).unwrap_or(0);
            *o = fr.imgs[fi].get(x as i64 + dx, y as i64 + dy);
        }
    });
    with_img(grid, out)
}

// ---------------------------------------------------------------- Timewarp

/// Timewarp's Pixel Motion settings (the Tuning group and Source Crops).
#[derive(Clone, Copy, Debug)]
pub struct PixelMotion {
    /// Vector spacing in pixels (from Vector Detail).
    pub tile: u32,
    /// Matching block size in pixels.
    pub window: u32,
    pub global_smoothness: f32,
    pub local_smoothness: f32,
    pub iterations: u32,
    pub build_from_one: bool,
    pub correct_luminance: bool,
    pub extreme: bool,
    /// Error Threshold (0..1), with a narrow continuous transition to a frame mix.
    pub error_threshold: f32,
    pub weights: [f32; 3],
    /// Left, right, top, bottom crops in pixels.
    pub crops: [u32; 4],
}

impl PixelMotion {
    pub(super) fn from(ctx: &EffectCtx, scale: f64) -> PixelMotion {
        let pr = ctx.params;
        let g = |id: &str, d: f64| pr.get(id).map(Value::as_f64).unwrap_or(d);
        let detail = g("tuning/vectorDetail", 20.0).clamp(0.0, 100.0) / 100.0;
        // Vector Detail 0 → one vector per 32 px, 100 → one per 2 px (exponential).
        let tile = (32.0 * (1.0f64 / 16.0).powf(detail) * scale).round().max(2.0) as u32;
        let px = |id: &str| (g(id, 0.0).max(0.0) * scale).round() as u32;
        PixelMotion {
            tile,
            // Block Size is declared 4..64; a project can store any number.
            window: ((g("tuning/blockSize", 8.0).clamp(4.0, 64.0)) * scale).round().max(4.0) as u32,
            global_smoothness: g("tuning/smoothing/globalSmoothness", 0.5).clamp(0.0, 1.0) as f32,
            local_smoothness: g("tuning/smoothing/localSmoothness", 0.5).clamp(0.0, 1.0) as f32,
            iterations: g("tuning/smoothing/smoothingIterations", 20.0).clamp(0.0, 200.0) as u32,
            build_from_one: pr.b("tuning/buildFromOneImage"),
            correct_luminance: pr.b("tuning/correctLuminanceChanges"),
            extreme: pr.e("tuning/filtering") == 1,
            error_threshold: (g("tuning/errorThreshold", 10.0) / 100.0).clamp(0.0, 1.0) as f32,
            weights: [g("tuning/weighting/redWeighting", 0.3), g("tuning/weighting/greenWeighting", 0.59), g("tuning/weighting/blueWeighting", 0.11)]
                .map(|v| v.max(0.0) as f32),
            crops: [px("sourceCrops/leftCrop"), px("sourceCrops/rightCrop"), px("sourceCrops/topCrop"), px("sourceCrops/bottomCrop")],
        }
    }
}

/// Replace the cropped edges of `img` with the nearest kept pixel (Source Crops: edge garbage
/// must not drive or smear the motion).
fn crop_edges(img: &Image, [l, r, t, b]: [u32; 4]) -> std::borrow::Cow<'_, Image> {
    if l == 0 && r == 0 && t == 0 && b == 0 {
        return std::borrow::Cow::Borrowed(img);
    }
    let (w, h) = (img.width as i64, img.height as i64);
    let (x0, x1) = ((l as i64).min(w - 1), (w - 1 - r as i64).max(0));
    let (y0, y1) = ((t as i64).min(h - 1), (h - 1 - b as i64).max(0));
    let mut out = img.clone();
    out.rows_mut().for_each(|(y, row)| {
        for (x, px) in row.iter_mut().enumerate() {
            *px = img.get((x as i64).clamp(x0, x1.max(x0)), (y as i64).clamp(y0, y1.max(y0)));
        }
    });
    std::borrow::Cow::Owned(out)
}

/// Source-crop a frame for GPU upload. Zero-crop CPU motion borrows its source directly.
pub fn timewarp_crop(img: &Image, pm: &PixelMotion) -> Image {
    crop_edges(img, pm.crops).into_owned()
}

/// Weighted grey (R·wr + G·wg + B·wb in every colour channel) that the motion is estimated on.
fn motion_grey(img: &Image, wt: [f32; 3], gain: f32) -> Image {
    let sum = (wt[0] + wt[1] + wt[2]).max(1e-6);
    let mut out = img.clone();
    out.data.par_iter_mut().for_each(|p| {
        let g = (p[0] * wt[0] + p[1] * wt[1] + p[2] * wt[2]) / sum * gain;
        *p = [g, g, g, p[3]];
    });
    out
}

fn mean_grey(img: &Image) -> f32 {
    let n = img.data.len().max(1) as f32;
    img.data.par_iter().map(|p| p[0]).sum::<f32>() / n
}

/// Smooth a motion field: `iterations` passes pulling each vector towards its 3×3 mean by
/// Local Smoothness, then a blend towards a wide average by Global Smoothness.
fn smooth_flow(flow: &mut Flow, pm: &PixelMotion) {
    let (c, r) = (flow.cols, flow.rows);
    if c * r <= 1 {
        return;
    }
    let mean = |v: &[[f32; 2]], rad: i64| -> Vec<[f32; 2]> {
        (0..c * r)
            .into_par_iter()
            .map(|i| {
                let (x, y) = ((i % c) as i64, (i / c) as i64);
                let mut s = [0.0f32; 2];
                let mut n = 0.0;
                for dy in -rad..=rad {
                    for dx in -rad..=rad {
                        let (nx, ny) = (x + dx, y + dy);
                        if nx >= 0 && ny >= 0 && (nx as usize) < c && (ny as usize) < r {
                            let q = v[ny as usize * c + nx as usize];
                            s[0] += q[0];
                            s[1] += q[1];
                            n += 1.0;
                        }
                    }
                }
                [s[0] / n, s[1] / n]
            })
            .collect()
    };
    if pm.local_smoothness > 0.0 {
        for _ in 0..pm.iterations {
            let m = mean(&flow.v, 1);
            for (v, q) in flow.v.iter_mut().zip(m) {
                v[0] += (q[0] - v[0]) * pm.local_smoothness * 0.5;
                v[1] += (q[1] - v[1]) * pm.local_smoothness * 0.5;
            }
        }
    }
    if pm.global_smoothness > 0.0 {
        let m = mean(&flow.v, 3);
        for (v, q) in flow.v.iter_mut().zip(m) {
            v[0] += (q[0] - v[0]) * pm.global_smoothness * 0.5;
            v[1] += (q[1] - v[1]) * pm.global_smoothness * 0.5;
        }
    }
}

/// The motion field from frame `a` to frame `b` (or from the warp layer's frames).
pub fn timewarp_flow(a: &Image, b: &Image, pm: &PixelMotion) -> Result<Flow, String> {
    timewarp_flow_search(a, b, pm, 4)
}

/// [`timewarp_flow`] with an explicit coarse search radius: Timewarp's own resampling needs
/// little (motion between adjacent source frames at near-100% speed), but Pixel Motion Blur
/// must find fast full-frame displacements (#535).
pub(super) fn timewarp_flow_search(a: &Image, b: &Image, pm: &PixelMotion, radius: i32) -> Result<Flow, String> {
    let ga = motion_grey(&crop_edges(a, pm.crops), pm.weights, 1.0);
    let gain = if pm.correct_luminance {
        let (ma, mb) = (mean_grey(&ga), mean_grey(&motion_grey(b, pm.weights, 1.0)));
        if !ma.is_finite() || !mb.is_finite() {
            return Err("Timewarp: non-finite luminance mean".into());
        }
        // A computed bound is required here: a long f32 reduction can round more
        // than its individual source pixels. This bounds the ratio without
        // changing ordinary finite matching or adding another image scan.
        if ma.abs().max(mb.abs()) > 2.0 * crate::timewarp::MAX_CHANNEL_MAGNITUDE {
            return Err("Timewarp: luminance mean exceeds the supported +/-2e12 range".into());
        }
        if mb > 1e-4 { ma / mb } else { 1.0 }
    } else {
        1.0
    };
    if !gain.is_finite() {
        return Err("Timewarp: non-finite luminance correction gain".into());
    }
    let gb = motion_grey(&crop_edges(b, pm.crops), pm.weights, gain);
    let mut flow = effectcraft_raster::flow::block_flow_window_checked(&ga, &gb, pm.tile, pm.window, radius).map_err(|error| format!("Timewarp: {error}"))?;
    smooth_flow(&mut flow, pm);
    Ok(flow)
}

/// Pixel Motion: the frame at fraction `w` between `a` and `b` built by warping along `flow`
/// (Build From One Image: from the nearer frame only), falling back to a mix where the two
/// warped frames disagree. A narrow smooth transition around the Error Threshold avoids
/// a large output jump when CPU/GPU sampling differs by a few floating-point ULPs.
pub fn timewarp_interpolate(a: &Image, b: &Image, w: f32, flow: &Flow, pm: &PixelMotion) -> Image {
    let (a, b) = (crop_edges(a, pm.crops), crop_edges(b, pm.crops));
    let mut out = Image::new(a.width, a.height);
    let wd = w as f64;
    let sample = |img: &Image, x: f64, y: f64| if pm.extreme { img.sample_bicubic(x, y) } else { img.sample_bilinear_clamped(x, y) };
    out.rows_mut().for_each(|(y, row)| {
        let cy = y as f64 + 0.5;
        for (x, px) in row.iter_mut().enumerate() {
            let cx = x as f64 + 0.5;
            let f = flow.at(cx, cy);
            let (fx, fy) = (f[0] as f64, f[1] as f64);
            let pa = sample(&a, cx - wd * fx, cy - wd * fy);
            let pb = sample(&b, cx + (1.0 - wd) * fx, cy + (1.0 - wd) * fy);
            if pm.build_from_one {
                *px = if w < 0.5 { pa } else { pb };
                continue;
            }
            let fallback = motion_fallback(pa, pb, pm.error_threshold);
            if fallback == 0.0 || fallback == 1.0 {
                let (pa, pb) = if fallback == 1.0 { (a.get(x as i64, y as i64), b.get(x as i64, y as i64)) } else { (pa, pb) };
                for c in 0..4 {
                    px[c] = pa[c] + (pb[c] - pa[c]) * w;
                }
                continue;
            }
            let (plain_a, plain_b) = (a.get(x as i64, y as i64), b.get(x as i64, y as i64));
            for c in 0..4 {
                let warped = pa[c] + (pb[c] - pa[c]) * w;
                let plain = plain_a[c] + (plain_b[c] - plain_a[c]) * w;
                px[c] = warped + (plain - warped) * fallback;
            }
        }
    });
    out
}

// Shared with ftm_fallback in fx_time.wgsl. Keep exact warped/plain output outside
// the band; 0 and 1 retain the historical disabled-fallback behavior. The half-band
// is 0.00015 times the larger RGBA magnitude (at least 1), capped at 0.001 and half
// the threshold. CPU coordinates and bicubic weights remain f64.
fn motion_fallback(a: [f32; 4], b: [f32; 4], threshold: f32) -> f32 {
    if threshold <= 0.0 || threshold >= 1.0 {
        return 0.0;
    }
    let error = a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    let magnitude = a.iter().chain(b.iter()).map(|value| value.abs()).fold(1.0f32, f32::max);
    let band = (0.00015 * magnitude).min(0.001).min(threshold * 0.5);
    // A subnormal threshold can underflow its half-band. The original comparison
    // is safe here and equal warped frames still stay warped.
    if band == 0.0 {
        return if error > threshold { 1.0 } else { 0.0 };
    }
    if error <= threshold - band {
        return 0.0;
    }
    if error >= threshold + band {
        return 1.0;
    }
    let t = ((error - (threshold - band)) / (2.0 * band)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Timewarp's Matte Channel options.
const TW_MATTE_CHANNELS: [&str; 4] = ["Alpha", "Inverted Alpha", "Luminance", "Inverted Luminance"];
/// Timewarp's Show options.
const TW_SHOW: [&str; 4] = ["Normal", "Foreground Only", "Background Only", "Matte"];

/// A matte plane (foreground = 1) from a matte layer frame.
pub(super) fn matte_of(img: &Image, channel: u32) -> Vec<f32> {
    img.data
        .par_iter()
        .map(|p| {
            let (c, a) = unpremul(*p);
            let l = (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]) * a;
            match channel {
                1 => 1.0 - a,
                2 => l,
                3 => 1.0 - l,
                _ => a,
            }
            .clamp(0.0, 1.0)
        })
        .collect()
}

pub(super) fn times_mask(img: &Image, m: &[f32], invert: bool) -> Image {
    let mut out = img.clone();
    out.data.par_iter_mut().zip(m.par_iter()).for_each(|(p, &k)| {
        let k = if invert { 1.0 - k } else { k };
        p.iter_mut().for_each(|v| *v *= k);
    });
    out
}

/// Pixel Motion with a Matte Layer: the foreground and background frames built on their own
/// vectors, shown as Show asks (0 Normal: foreground over background).
pub(super) fn layered(fg: Image, bg: Image, show: u32) -> Image {
    match show {
        1 => fg,
        2 => bg,
        3 => matte_image(&fg.data.iter().map(|p| p[3]).collect::<Vec<_>>(), &fg),
        _ => {
            let mut o = bg;
            o.data.par_iter_mut().zip(fg.data.par_iter()).for_each(|(p, q)| {
                let k = 1.0 - q[3];
                for c in 0..4 {
                    p[c] = q[c] + p[c] * k;
                }
            });
            o
        }
    }
}

/// A matte shown as opaque grey.
pub(super) fn matte_image(m: &[f32], like: &Image) -> Image {
    let mut out = Image::new(like.width, like.height);
    out.data.par_iter_mut().zip(m.par_iter()).for_each(|(p, &k)| *p = [k, k, k, 1.0]);
    out
}

// ---------------------------------------------------------------- Temporal Motion Blur / Temporal Blend / Pixel Motion Blur

fn force_motion_blur(ctx: &EffectCtx, b: Buf) -> Buf {
    let n = ctx.params.f("motionBlurLevels").round().clamp(2.0, 64.0) as usize;
    let angle = if ctx.params.b("overrideShutterAngle") { ctx.params.f("shutterAngle") } else { 180.0 };
    let span = angle.clamp(0.0, 3600.0) / 360.0 / ctx.fps();
    let times: Vec<f64> = (0..n).map(|i| ctx.time + span * i as f64 / n as f64).collect();
    mean_of(ctx, b, &times)
}

fn wide_time(ctx: &EffectCtx, b: Buf) -> Buf {
    let fwd = ctx.params.f("forwardSteps").round().clamp(0.0, 45.0) as i64;
    let back = ctx.params.f("backwardSteps").round().clamp(0.0, 45.0) as i64;
    let fd = 1.0 / ctx.fps();
    let times: Vec<f64> = (-back..=fwd).map(|k| ctx.time + k as f64 * fd).collect();
    mean_of(ctx, b, &times)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EffectEnv, EffectHost, LayerPixels, run_fx};

    #[test]
    fn timewarp_fallback_is_continuous_and_preserves_the_outside_branches() {
        for (a, channel, threshold, band) in [
            ([0.0; 4], 0, 0.01, 0.00015),
            ([-2.0, 4.0, 0.0, 0.25], 1, 0.25, 0.0006),
            ([16.0, -12.0, 0.0, 0.25], 0, 0.25, 0.001),
            ([0.1, 0.2, 0.3, 0.4], 3, 0.1, 0.00015),
            ([0.0; 4], 0, 0.00001, 0.000005),
        ] {
            let pixels = |error| {
                let mut b = a;
                b[channel] -= error;
                b
            };
            assert_eq!(motion_fallback(a, pixels(threshold * 2.0), 0.0), 0.0);
            assert_eq!(motion_fallback(a, pixels(threshold * 2.0), 1.0), 0.0);
            assert_eq!(motion_fallback(a, pixels(threshold - band * 1.01), threshold), 0.0);
            assert_eq!(motion_fallback(a, pixels(threshold + band * 1.01), threshold), 1.0);
            let mut previous = 0.0;
            for step in 0..=100 {
                let error = threshold - band * 1.01 + band * 2.02 * step as f32 / 100.0;
                let weight = motion_fallback(a, pixels(error), threshold);
                assert!(weight.is_finite() && (0.0..=1.0).contains(&weight));
                assert!(weight >= previous, "non-monotonic transition at {error}: {weight} < {previous}");
                assert!(weight - previous < 0.032, "transition jumped at {error}");
                previous = weight;
            }
            assert!((motion_fallback(a, pixels(threshold), threshold) - 0.5).abs() < 0.001);
        }
        assert_eq!(motion_fallback([0.0; 4], [0.0; 4], f32::from_bits(1)), 0.0);
        assert_eq!(motion_fallback([0.0; 4], [0.1; 4], f32::from_bits(1)), 1.0);
    }

    #[test]
    fn timewarp_fallback_blends_only_inside_the_documented_band() {
        let a = Image { width: 5, height: 1, data: [0.0, 0.25, 0.5, 0.75, 1.0].map(|r| [r, 0.0, 0.0, 1.0]).to_vec() };
        let b = Image { width: 5, height: 1, data: [0.75, 0.5, 0.25, 0.0, 0.0].map(|r| [r, 0.0, 0.0, 1.0]).to_vec() };
        let flow = Flow { width: 5, height: 1, block: 2, cols: 3, rows: 1, v: vec![[1.3, 0.0]; 3] };
        let w = 0.9f32;
        let pa = a.sample_bilinear_clamped(2.5 - w as f64 * 1.3f32 as f64, 0.5);
        let pb = b.sample_bilinear_clamped(2.5 + (1.0 - w as f64) * 1.3f32 as f64, 0.5);
        let error = (pa[0] - pb[0]).abs();
        let warped = pa[0] + (pb[0] - pa[0]) * w;
        let plain = 0.5 + (0.25 - 0.5) * w;
        let mut pm = PixelMotion {
            tile: 2,
            window: 4,
            global_smoothness: 0.0,
            local_smoothness: 0.0,
            iterations: 0,
            build_from_one: false,
            correct_luminance: false,
            extreme: false,
            error_threshold: 0.0,
            weights: [0.3, 0.59, 0.11],
            crops: [0; 4],
        };
        for threshold in [0.0, 1.0, error + 0.0002] {
            pm.error_threshold = threshold;
            assert_eq!(timewarp_interpolate(&a, &b, w, &flow, &pm).data[2][0], warped);
        }
        pm.error_threshold = error - 0.0002;
        assert_eq!(timewarp_interpolate(&a, &b, w, &flow, &pm).data[2][0], plain);
        for threshold in [error.next_down(), error, error.next_up()] {
            pm.error_threshold = threshold;
            let pixel = timewarp_interpolate(&a, &b, w, &flow, &pm).data[2];
            assert!((pixel[0] - (warped + plain) * 0.5).abs() < 1e-5);
            assert_eq!(pixel[3], 1.0);
        }
        pm.build_from_one = true;
        pm.error_threshold = error - 0.0002;
        assert_eq!(timewarp_interpolate(&a, &b, w, &flow, &pm).data[2], pb);
    }

    /// A layer whose every pixel at layer time `t` is grey `t` (clamped), alpha 1, on a 6×4 grid.
    struct Clock {
        static_layer: bool,
        expected_effects: usize,
    }
    impl EffectHost for Clock {
        fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
            None
        }
        fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
            None
        }
        fn self_at(&self, t: f64, effects: usize) -> Option<Buf> {
            assert_eq!(effects, self.expected_effects);
            let v = if self.static_layer { 0.4 } else { t as f32 };
            Some(Buf { img: Image::filled(6, 4, [v, v, v, 1.0]), offset: [0.0; 2], scale: 1.0 })
        }
    }

    fn run(id: &str, vals: &[(&str, Value)], t: f64, host: &Clock) -> Buf {
        let env = EffectEnv { host: Some(host), frame_rate: 10.0, comp_time: t, ..Default::default() };
        run_fx(id, vals, Image::filled(6, 4, [0.9, 0.0, 0.0, 1.0]), t, env)
    }

    /// After Effects 2026: Timewarp retimes the layer's source (with masks) and ignores the
    /// effects above it; Echo keeps them.
    #[test]
    fn timewarp_reads_the_source_without_the_effects_above_it() {
        struct Asked(std::sync::Mutex<Vec<usize>>);
        impl EffectHost for Asked {
            fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
                None
            }
            fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
                None
            }
            fn self_at(&self, _: f64, effects: usize) -> Option<Buf> {
                self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(effects);
                // The source (effects 0) is red, the layer with its effects green.
                let c = if effects == 0 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0, 1.0] };
                Some(Buf { img: Image::filled(6, 4, c), offset: [0.0; 2], scale: 1.0 })
            }
        }
        let host = Asked(std::sync::Mutex::new(vec![]));
        let env = EffectEnv { host: Some(&host), frame_rate: 10.0, comp_time: 1.0, ..Default::default() };
        let out = run_fx("ec.time.timewarp", &[("speed", num(25.0))], Image::filled(6, 4, [0.0, 1.0, 0.0, 1.0]), 1.0, env);
        assert_eq!(out.img.get(2, 2), [1.0, 0.0, 0.0, 1.0]);
        assert!(host.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().all(|&e| e == 0));
    }

    #[test]
    fn posterize_time_holds_frames() {
        let h = Clock { static_layer: false, expected_effects: usize::MAX };
        for (t, held) in [(0.0, 0.0), (0.1, 0.0), (0.24, 0.0), (0.25, 0.25), (0.49, 0.25), (0.5, 0.5)] {
            let out = run("ec.time.posterizetime", &[("frameRate", num(4.0))], t, &h);
            assert!((out.img.data[0][0] - held).abs() < 1e-5, "t={t}: {}", out.img.data[0][0]);
        }
    }

    #[test]
    fn echo_blends_known_frames_with_decay() {
        let h = Clock { static_layer: false, expected_effects: usize::MAX };
        let vals = [("echoTime", num(-0.1)), ("numberOfEchoes", num(2.0)), ("startingIntensity", num(1.0)), ("decay", num(0.5))];
        let out = run("ec.time.echo", &vals, 0.8, &h);
        // Add: f(0.8) + 0.5 f(0.7) + 0.25 f(0.6)
        let want = 0.8 + 0.5 * 0.7 + 0.25 * 0.6;
        assert!((out.img.data[0][0] - want as f32).abs() < 1e-4, "{}", out.img.data[0][0]);
        assert_eq!(out.img.data[0][3], 1.0);
        // Maximum picks the brightest weighted frame; Blend sums like Add (#3124).
        let mut v = vals.to_vec();
        v.push(("echoOperator", Value::Enum(1)));
        let out = run("ec.time.echo", &v, 0.8, &h);
        assert!((out.img.data[0][0] - 0.8).abs() < 1e-5);
        v.pop();
        v.push(("echoOperator", Value::Enum(6)));
        let out = run("ec.time.echo", &v, 0.8, &h);
        assert!((out.img.data[0][0] - want as f32).abs() < 1e-4, "{}", out.img.data[0][0]);
    }

    /// Row y = 130, x = 60..111 of the importer sample's SRC test card (#3124): a black-to-white
    /// ramp across 320 px under an opaque white 30 px square whose centre moves from x = 20 at
    /// 0 s to x = 300 at 2 s.
    struct MovingSquare;
    impl EffectHost for MovingSquare {
        fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
            None
        }
        fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
            None
        }
        fn self_at(&self, t: f64, _: usize) -> Option<Buf> {
            let centre = 20.0 + 140.0 * t;
            let (s0, s1) = (centre - 15.0, centre + 15.0);
            let mut img = Image::new(52, 1);
            for (i, px) in img.data.iter_mut().enumerate() {
                let x = 60.0 + i as f64;
                let cover = ((x + 1.0).min(s1) - x.max(s0)).clamp(0.0, 1.0) as f32;
                let ramp = ((x + 0.5) / 320.0) as f32;
                let v = cover + (1.0 - cover) * ramp;
                *px = [v, v, v, 1.0];
            }
            Some(Buf { img, offset: [0.0; 2], scale: 1.0 })
        }
    }

    /// After Effects 2026 renders of that row at 0.5 s, Echo Time −1/30 s, one echo, Starting
    /// Intensity 1, Decay 1 (renders/echo-00 ... echo-10 of the 2026-11-05 importer sample, 32 bpc,
    /// saved as 8-bit PNGs that hold floor(value × 25.5)).
    #[rustfmt::skip]
    const AE_ECHO_ROW: [(u32, &str, [u8; 52]); 6] = [
        (0, "Add", [9, 9, 9, 10, 10, 10, 10, 10, 10, 11, 24, 31, 31, 31, 31, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 51, 39, 33, 33, 33, 33, 16, 16, 17, 17, 17, 17, 17]),
        (1, "Maximum", [4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 18, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 8, 8, 8, 8, 8, 8, 8]),
        (2, "Minimum", [4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 13, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8]),
        (3, "Screen", [8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 20, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 14, 14, 14, 14, 14, 14, 14]),
        (4, "Composite In Back", [4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 18, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 13, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8]),
        (5, "Composite In Front", [4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 8, 8, 8, 8, 8, 8, 8]),
    ];

    /// #3124: every operator but Blend against the After Effects row. Composite In Back puts
    /// the echo over the layer (the trailing echo hides the square's leading edge), In Front
    /// keeps the layer on top (the output is the current frame).
    #[test]
    fn echo_operators_match_after_effects_at_the_moving_edge() {
        let h = MovingSquare;
        for (op, name, ae) in AE_ECHO_ROW {
            let vals = [("echoTime", num(-1.0 / 30.0)), ("numberOfEchoes", num(1.0)), ("echoOperator", Value::Enum(op))];
            let env = EffectEnv { host: Some(&h), frame_rate: 25.0, comp_time: 0.5, ..Default::default() };
            let out = run_fx("ec.time.echo", &vals, Image::new(52, 1), 0.5, env);
            for (x, want) in ae.iter().enumerate() {
                let got = (out.img.data[x][0] * 25.5).floor();
                assert!((got - f32::from(*want)).abs() <= 1.0, "{name}: x = {} got {got}, After Effects {want}", 60 + x);
                assert_eq!(out.img.data[x][3], 1.0, "{name}: alpha at x = {}", 60 + x);
            }
        }
    }

    /// Row y = 130, x = 36..111 of the same test card as read back from 16-bit renders: there the
    /// ramp is x / 320 at the pixel's left edge (the 8-bit row above cannot tell that apart).
    struct MovingSquareRow16;
    impl EffectHost for MovingSquareRow16 {
        fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
            None
        }
        fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
            None
        }
        fn self_at(&self, t: f64, _: usize) -> Option<Buf> {
            let centre = 20.0 + 140.0 * t;
            let (s0, s1) = (centre - 15.0, centre + 15.0);
            let mut img = Image::new(76, 1);
            for (i, px) in img.data.iter_mut().enumerate() {
                let x = 36.0 + i as f64;
                let cover = ((x + 1.0).min(s1) - x.max(s0)).clamp(0.0, 1.0);
                let v = (cover + (1.0 - cover) * x / 320.0) as f32;
                *px = [v, v, v, 1.0];
            }
            Some(Buf { img, offset: [0.0; 2], scale: 1.0 })
        }
    }

    /// After Effects 2026 renders of that row at 0.5 s (renders/echo-13 ... echo-16 of the
    /// 2026-11-05 importer sample, group 1110-extra, 32 bpc, 16-bit PNGs holding value × 6553.5):
    /// operator, Echo Time, Number Of Echoes, Starting Intensity, Decay, alpha code, row codes.
    #[rustfmt::skip]
    const AE_ECHO_ROW16: [(u32, f64, f64, f64, f64, u16, [u16; 76]); 4] = [
        (6, -1.0 / 30.0, 3.0, 1.0, 1.0, 65535, [2949, 3031, 3111, 3193, 3275, 3357, 3439, 3521, 3603, 3685, 3767, 3849, 3931, 4013, 4095, 4177, 4259, 4341, 4423, 4505, 4587, 4669, 4751, 4833, 4915, 10301, 10361, 10423, 10485, 12293, 15809, 15851, 15891, 15933, 19369, 21113, 21135, 21155, 21175, 26205, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 26213, 21523, 21543, 21565, 21585, 20063, 17039, 17079, 17121, 17161, 14215, 12759, 12819, 12881, 12943, 8607, 8683, 8765, 8847, 8929, 9011, 9093]),
        (6, -1.0 / 30.0, 2.0, 0.5, 0.5, 57343, [643, 661, 679, 697, 715, 733, 751, 769, 787, 805, 823, 839, 859, 877, 895, 911, 929, 949, 965, 983, 1001, 1021, 1037, 1055, 1073, 1091, 1109, 1127, 1145, 1381, 1831, 1847, 1861, 1877, 2743, 3183, 3193, 3203, 3213, 5727, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5733, 5541, 5159, 5163, 5165, 5167, 4423, 4051, 4059, 4065, 4073, 1883, 1897, 1917, 1933, 1951, 1969, 1987]),
        (4, -0.08, 3.0, 1.0, 0.5, 65535, [737, 757, 777, 797, 819, 1267, 1571, 1589, 1607, 1625, 1643, 1661, 1679, 1697, 1715, 1733, 2229, 2965, 2977, 2991, 3005, 3017, 3031, 3045, 3059, 3071, 3085, 3443, 4833, 4839, 4845, 4853, 4859, 4865, 4873, 4497, 4251, 4261, 4269, 5923, 5927, 5931, 5933, 5935, 5939, 5941, 5517, 4885, 4891, 4899, 4905, 4913, 4919, 4927, 4933, 4941, 4947, 4649, 3443, 3457, 3471, 3485, 3497, 3511, 3525, 3539, 3553, 3567, 3581, 2151, 2169, 2191, 2211, 2231, 2251, 2273]),
        (5, -0.08, 3.0, 1.0, 0.5, 65535, [737, 757, 777, 797, 819, 839, 859, 879, 901, 921, 941, 961, 983, 1003, 1023, 1043, 1063, 1085, 1105, 1125, 1145, 1167, 1187, 1207, 1227, 1249, 1269, 1289, 1309, 1331, 1351, 1371, 1391, 1413, 1433, 1453, 1473, 1495, 1515, 6545, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 6553, 2157, 2169, 2191, 2211, 2231, 2251, 2273]),
    ];

    /// #3124: Blend sums the weighted frames like Add (no normalisation, Starting Intensity weights
    /// the current frame too), and with three echoes Composite In Back stacks the oldest echo on
    /// top while In Front leaves the opaque current frame alone. The alpha is checked as measured.
    /// The RGB comparison of the half-transparent Blend row reads the PNG as premultiplied colour
    /// (`saveFrameToPng` does not document which it writes); the opaque rows do not depend on it.
    #[test]
    fn echo_blend_and_three_echo_composites_match_after_effects() {
        let h = MovingSquareRow16;
        for (op, dt, n, start, decay, alpha, ae) in AE_ECHO_ROW16 {
            let vals = [
                ("echoTime", num(dt)),
                ("numberOfEchoes", num(n)),
                ("startingIntensity", num(start)),
                ("decay", num(decay)),
                ("echoOperator", Value::Enum(op)),
            ];
            let env = EffectEnv { host: Some(&h), frame_rate: 25.0, comp_time: 0.5, ..Default::default() };
            let out = run_fx("ec.time.echo", &vals, Image::new(76, 1), 0.5, env);
            // Pixels a square edge passes through: After Effects anti-aliases the card's square a
            // little differently from the box coverage above, so they get 24 codes (0.4 %).
            let edges: Vec<f64> = (0..=n as usize)
                .flat_map(|i| {
                    let c = 20.0 + 140.0 * (0.5 + i as f64 * dt);
                    [(c - 15.0).floor(), (c + 15.0).floor()]
                })
                .collect();
            for (x, want) in ae.iter().enumerate() {
                let px = out.img.data[x];
                let got = px[0] * 6553.5;
                let tol = if edges.contains(&(36.0 + x as f64)) { 24.0 } else { 4.0 };
                assert!((got - f32::from(*want)).abs() <= tol, "op {op}, n {n}: x = {} got {got}, After Effects {want}", 36 + x);
                let a = px[3] * 65535.0;
                assert!((a - f32::from(alpha)).abs() <= 2.0, "op {op}, n {n}: alpha at x = {} got {a}, After Effects {alpha}", 36 + x);
            }
        }
    }

    #[test]
    fn time_difference_of_static_layer_is_black() {
        let h = Clock { static_layer: true, expected_effects: usize::MAX };
        let out = run("ec.time.timedifference", &[("timeOffset", num(-0.5))], 1.0, &h);
        assert!(out.img.data.iter().all(|p| p[0] == 0.0 && p[1] == 0.0 && p[2] == 0.0 && p[3] == 1.0));
        // A changing layer is not black: |1.0 - 0.5| = 0.5.
        let h = Clock { static_layer: false, expected_effects: usize::MAX };
        let out = run("ec.time.timedifference", &[("timeOffset", num(-0.5))], 1.0, &h);
        assert!((out.img.data[0][0] - 0.5).abs() < 1e-5, "{}", out.img.data[0][0]);
    }

    /// Texture `x − dx` (smooth, non-repeating).
    fn texture(w: u32, h: u32, dx: f64) -> Image {
        let mut img = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let (u, v) = (x as f64 - dx, y as f64);
                let s = (0.5 + 0.2 * (u * 0.21 + v * 0.07).sin() + 0.15 * (u * 0.05 - v * 0.19).cos() + 0.1 * (u * 0.031 + v * 0.017).sin()) as f32;
                img.set(x, y, [s, s * 0.8, 1.0 - s, 1.0]);
            }
        }
        img
    }

    /// A textured layer moving right 3 px per frame (10 fps); layer 7 (a "warp" / matte layer)
    /// is the same texture standing still, layer 8 a matte that is white on the left half.
    struct Moving;
    impl EffectHost for Moving {
        fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
            None
        }
        fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
            None
        }
        fn self_at(&self, t: f64, _: usize) -> Option<Buf> {
            Some(Buf { img: texture(96, 64, (t * 10.0).round() * 3.0), offset: [0.0; 2], scale: 1.0 })
        }
        fn layer_at(&self, id: u64, _: f64, _: bool) -> Option<LayerPixels> {
            let img = match id {
                7 => texture(96, 64, 0.0),
                _ => {
                    let mut m = Image::new(96, 64);
                    for y in 0..64 {
                        for x in 0..48 {
                            m.set(x, y, [1.0, 1.0, 1.0, 1.0]);
                        }
                    }
                    m
                }
            };
            Some(LayerPixels { buf: Buf { img, offset: [0.0; 2], scale: 1.0 }, size: [96.0, 64.0] })
        }
    }

    fn mae(a: &Image, b: &Image, margin: i64) -> f32 {
        let (w, h) = (a.width as i64, a.height as i64);
        let mut s = 0.0;
        let mut n = 0.0;
        for y in margin..h - margin {
            for x in margin..w - margin {
                let (p, q) = (a.get(x, y), b.get(x, y));
                s += (0..3).map(|c| (p[c] - q[c]).abs()).sum::<f32>();
                n += 3.0;
            }
        }
        s / n
    }

    fn run_moving(vals: &[(&str, Value)], t: f64) -> Image {
        let env = EffectEnv { host: Some(&Moving), frame_rate: 10.0, comp_time: t, ..Default::default() };
        run_fx("ec.time.timewarp", vals, Image::new(96, 64), t, env).img
    }

    #[test]
    fn timewarp_pixel_motion_follows_the_motion() {
        // Speed 50 % at layer time 1.1 s: source 0.55 s, halfway between frames 5 and 6 (15 and
        // 18 px), so the true in-between frame is the texture at 16.5 px.
        let want = texture(96, 64, 16.5);
        let pm = run_moving(&[("method", Value::Enum(2)), ("tuning/vectorDetail", num(60.0))], 1.1);
        let mix = run_moving(&[("method", Value::Enum(1))], 1.1);
        let (e_pm, e_mix) = (mae(&pm, &want, 8), mae(&mix, &want, 8));
        assert!(e_pm < e_mix * 0.5, "pixel motion {e_pm} vs frame mix {e_mix}");
        // Deterministic and seek-consistent (same time → same pixels).
        assert_eq!(pm.data, run_moving(&[("method", Value::Enum(2)), ("tuning/vectorDetail", num(60.0))], 1.1).data);
        // Build From One Image warps the nearer frame alone: still close to the truth.
        let one = run_moving(&[("method", Value::Enum(2)), ("tuning/buildFromOneImage", Value::Bool(true)), ("tuning/vectorDetail", num(60.0))], 1.1);
        assert!(mae(&one, &want, 8) < e_mix * 0.5);
        // A Warp Layer standing still supplies zero motion: the result is a plain mix.
        let warped = run_moving(&[("method", Value::Enum(2)), ("warpLayer", Value::Layer(Some(7))), ("tuning/errorThreshold", num(100.0))], 1.1);
        assert!(mae(&warped, &mix, 0) < 1e-3, "{}", mae(&warped, &mix, 0));
        // Show Matte displays the matte layer; Foreground Only keeps the matte's left half.
        let m = run_moving(&[("method", Value::Enum(2)), ("matteLayer", Value::Layer(Some(8))), ("show", Value::Enum(3))], 1.1);
        assert!(m.get(10, 10)[0] > 0.99 && m.get(80, 10)[0] < 0.01);
        let fg = run_moving(&[("method", Value::Enum(2)), ("matteLayer", Value::Layer(Some(8))), ("show", Value::Enum(1))], 1.1);
        assert!(fg.get(10, 30)[3] > 0.99 && fg.get(85, 30)[3] < 0.01);
        let normal = run_moving(&[("method", Value::Enum(2)), ("matteLayer", Value::Layer(Some(8))), ("tuning/vectorDetail", num(60.0))], 1.1);
        assert!(mae(&normal, &want, 12) < e_mix, "{} {e_mix}", mae(&normal, &want, 12));
        // Source Crops: a crop replicates the kept edge into the cropped band.
        let c = run_moving(&[("method", Value::Enum(2)), ("sourceCrops/leftCrop", num(10.0))], 1.1);
        assert_eq!(c.get(0, 20), c.get(5, 20));
    }

    #[test]
    fn timewarp_and_wide_time() {
        let h = Clock { static_layer: false, expected_effects: 0 };
        // Speed 50 % at t = 1 s shows source 0.5 s (frame-aligned at 10 fps).
        let out = run("ec.time.timewarp", &[("method", Value::Enum(0))], 1.0, &h);
        assert!((out.img.data[0][0] - 0.5).abs() < 1e-5);
        // Frame Mix between 0.5 and 0.6 at source 0.55.
        let out = run("ec.time.timewarp", &[("method", Value::Enum(1))], 1.1, &h);
        assert!((out.img.data[0][0] - 0.55).abs() < 1e-4, "{}", out.img.data[0][0]);
        // Build From One Image: the nearest source frame alone (0.57 → 0.6).
        let out = run("ec.time.timewarp", &[("method", Value::Enum(1)), ("tuning/buildFromOneImage", Value::Bool(true))], 1.14, &h);
        assert!((out.img.data[0][0] - 0.6).abs() < 1e-4, "{}", out.img.data[0][0]);
        // Motion blur (in its twirl-down) averages over the shutter.
        let out = run("ec.time.timewarp", &[("method", Value::Enum(1)), ("motionBlur/enableMotionBlur", Value::Bool(true))], 1.0, &h);
        assert!(out.img.data[0][0] > 0.5 + 1e-3, "{}", out.img.data[0][0]);
        // Source Frame mode: frame 3 at 10 fps.
        let out = run("ec.time.timewarp", &[("method", Value::Enum(0)), ("adjustTimeBy", Value::Enum(1)), ("sourceFrame", num(3.0))], 2.0, &h);
        assert!((out.img.data[0][0] - 0.3).abs() < 1e-5);
        // Shutter effects include preceding effects; native Timewarp above reads the source.
        let h = Clock { static_layer: false, expected_effects: usize::MAX };
        // Wide Time is symmetric around t: mean of t-0.3..t+0.3 = t.
        let out = run("ec.time.ccwidetime", &[], 1.0, &h);
        assert!((out.img.data[0][0] - 1.0).abs() < 1e-4);
        // Pixel Motion Blur is centred too.
        let out = run("ec.time.pixelmotionblur", &[], 1.0, &h);
        assert!((out.img.data[0][0] - 1.0).abs() < 1e-4);
        // Force Motion Blur looks forward over the shutter.
        let out = run("ec.time.ccforcemotionblur", &[], 1.0, &h);
        assert!(out.img.data[0][0] > 1.0);
    }

    #[test]
    fn time_displacement_uses_luma_as_offset() {
        // Static map from a bright self frame: luminance 1.0 → +max seconds.
        let h = Clock { static_layer: true, expected_effects: usize::MAX };
        let out = run("ec.time.timedisplacement", &[], 0.0, &h);
        assert!((out.img.data[0][0] - 0.4).abs() < 1e-5);
    }
}
