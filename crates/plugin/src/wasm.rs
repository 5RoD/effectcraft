//! The wasmi-backed [`EffectPlugin`] (WebAssembly ABI v1 and v2, see the crate docs).

use std::sync::Mutex;

use wasmi::{Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc, WasmParams, WasmResults};

use crate::{EffectPlugin, MIN_WASM_API_VERSION, PluginFrame, PluginManifest, PluginParams, WASM_API_VERSION};
use effectcraft_effects::plugin::PluginHost;

/// Instruction budget per frame: a fixed allowance plus some per pixel. Generous for per-pixel
/// work, but a runaway loop stops instead of hanging the render.
const FUEL_BASE: u64 = 50_000_000;
const FUEL_PER_PIXEL: u64 = 20_000;
/// The most linear memory a plug-in instance may have (a 4K float frame is ~130 MB).
const MAX_MEMORY: usize = 1 << 30;
/// The most elements one table of a plug-in may hold.
const MAX_TABLE_ELEMENTS: usize = 1 << 16;
/// The longest manifest read.
const MAX_MANIFEST: i32 = 1 << 20;
const PIXEL_BYTES: usize = std::mem::size_of::<[f32; 4]>();
const MAX_IDLE_INSTANCES: usize = 2;
/// Cache one 1440p three-frame instance without letting two of them tie up RAM.
const MAX_IDLE_BYTES: usize = 256 << 20;

#[derive(Debug)]
struct TransferPlan {
    params_bytes: usize,
    frame_bytes: usize,
    total: usize,
    fuel: u64,
}

impl TransferPlan {
    fn new(pixels: usize, params: usize, temporal: bool) -> Result<Self, String> {
        let slots = if temporal { 3 } else { 1 };
        let params_bytes = params.checked_mul(8).ok_or("plug-in parameter byte count overflow")?;
        let frame_bytes = pixels.checked_mul(PIXEL_BYTES).ok_or("plug-in pixel byte count overflow")?;
        let total = frame_bytes.checked_mul(slots).and_then(|n| params_bytes.checked_add(n)).ok_or("plug-in transfer byte count overflow")?;
        let pixels = u64::try_from(pixels).map_err(|_| "plug-in pixel count exceeds its supported address space")?;
        if params > effectcraft_effects::plugin::MAX_PLUGIN_PARAMS * 4 || pixels > effectcraft_effects::plugin::MAX_PLUGIN_PIXELS || total > MAX_MEMORY {
            return Err(format!("plug-in transfer exceeds the {MAX_MEMORY}-byte guest memory limit"));
        }
        let fuel = pixels.checked_mul(FUEL_PER_PIXEL * slots as u64).and_then(|n| n.checked_add(FUEL_BASE)).ok_or("plug-in fuel count overflow")?;
        Ok(Self { params_bytes, frame_bytes, total, fuel })
    }
}

fn transfer_bytes(len: usize, limit: usize) -> Result<Vec<u8>, String> {
    if len > limit || len > isize::MAX as usize {
        return Err("plug-in host byte allocation exceeds its limit".into());
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|e| format!("cannot allocate {len} plug-in host bytes: {e}"))?;
    bytes.resize(len, 0);
    Ok(bytes)
}

/// ABI 1: one buffer.
type RenderFn = TypedFunc<(i32, i32, i32, i32, i32, f64, f64), i32>;
/// ABI 2: the same call plus the previous and next frame buffers and their layer times.
type Render2Fn = TypedFunc<(i32, i32, i32, i32, i32, f64, f64, i32, f64, i32, f64, i32), i32>;

enum Renderer {
    V1(RenderFn),
    V2(Render2Fn),
}

/// One instantiated module (renders running on several threads each take their own).
struct Inst {
    store: Store<StoreLimits>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    render: Renderer,
}

/// An instance whose ABI version (and so its render export) is not selected yet.
struct Pending {
    store: Store<StoreLimits>,
    instance: Instance,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
}

impl Pending {
    /// A typed export by name, reporting a missing or mistyped export like [`missing`].
    fn func<P: WasmParams, R: WasmResults>(&self, name: &str) -> Result<TypedFunc<P, R>, String> {
        self.instance.get_typed_func::<P, R>(&self.store, name).map_err(|_| missing(name))
    }

    /// Select the render export for `abi`.
    fn finish(self, abi: u32) -> Result<Inst, String> {
        let render = match abi {
            1 => Renderer::V1(self.instance.get_typed_func::<_, i32>(&self.store, "ec_render").map_err(|_| missing("ec_render"))?),
            2 => Renderer::V2(self.instance.get_typed_func::<_, i32>(&self.store, "ec_render2").map_err(|_| missing("ec_render2"))?),
            v => return Err(unsupported(v as i32)),
        };
        Ok(Inst { store: self.store, memory: self.memory, alloc: self.alloc, render })
    }
}

/// The error for a missing or mistyped export.
fn missing(name: &str) -> String {
    format!("the module exports no `{name}` (or with the wrong signature)")
}

/// The error for an ABI this build does not implement.
fn unsupported(v: i32) -> String {
    format!("the module implements WebAssembly ABI {v}, this build implements ABI {MIN_WASM_API_VERSION} to {WASM_API_VERSION}")
}

/// The module's `ec_api_version`, when this build implements it.
fn abi_of(v: i32) -> Result<u32, String> {
    match u32::try_from(v) {
        Ok(v) if (MIN_WASM_API_VERSION..=WASM_API_VERSION).contains(&v) => Ok(v),
        _ => Err(unsupported(v)),
    }
}

/// The error for a wasmi or trap failure.
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Instantiate `module` in a fresh, limited store and read its memory and allocator.
fn begin(engine: &Engine, module: &Module) -> Result<Pending, String> {
    // One memory and a few small tables: a module declaring many of them would otherwise make
    // the host allocate and initialise each before an export or fuel check could refuse it.
    let limits = StoreLimitsBuilder::new().memory_size(MAX_MEMORY).memories(1).tables(4).table_elements(MAX_TABLE_ELEMENTS).instances(1).build();
    let mut store = Store::new(engine, limits);
    store.limiter(|l| l);
    store.set_fuel(FUEL_BASE).map_err(err)?;
    let linker = Linker::<StoreLimits>::new(engine);
    let instance = linker.instantiate_and_start(&mut store, module).map_err(|e| format!("instantiation failed: {e}"))?;
    let memory = instance.get_memory(&store, "memory").ok_or("the module exports no `memory`")?;
    let alloc = instance.get_typed_func::<i32, i32>(&store, "ec_alloc").map_err(|_| missing("ec_alloc"))?;
    Ok(Pending { store, instance, memory, alloc })
}

/// Instantiate `module` and select the render export for `abi`.
fn instantiate(engine: &Engine, module: &Module, abi: u32) -> Result<Inst, String> {
    begin(engine, module)?.finish(abi)
}

/// A loaded WebAssembly effect plug-in.
pub struct WasmPlugin {
    manifest: PluginManifest,
    source: String,
    /// The WebAssembly ABI the module implements (`ec_api_version`).
    abi: u32,
    engine: Engine,
    module: Module,
    /// Idle instances.
    pool: Mutex<Vec<Inst>>,
}

impl WasmPlugin {
    /// Load `bytes` and its manifest; errors on imports, a bad manifest or a missing export.
    pub fn new(bytes: &[u8], source: &str) -> Result<WasmPlugin, String> {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes).map_err(|e| format!("not a valid WebAssembly module: {e}"))?;
        if let Some(i) = module.imports().next() {
            return Err(format!("plug-ins can't import anything (the module imports `{}.{}`)", i.module(), i.name()));
        }
        let mut pending = begin(&engine, &module)?;
        let version = pending.func::<(), i32>("ec_api_version")?;
        let abi = abi_of(version.call(&mut pending.store, ()).map_err(err)?)?;
        let ptr = pending.func::<(), i32>("ec_manifest_ptr")?.call(&mut pending.store, ()).map_err(err)?;
        let len = pending.func::<(), i32>("ec_manifest_len")?.call(&mut pending.store, ()).map_err(err)?;
        if !(0..=MAX_MANIFEST).contains(&len) {
            return Err(format!("bad manifest length {len}"));
        }
        let mut text = transfer_bytes(len as usize, MAX_MANIFEST as usize)?;
        pending.memory.read(&pending.store, ptr as u32 as usize, &mut text).map_err(|e| format!("manifest out of bounds: {e}"))?;
        let manifest: PluginManifest = serde_json::from_slice(&text).map_err(|e| format!("bad manifest JSON: {e}"))?;
        manifest.validate()?;
        if let Some(p) = manifest.params.iter().find(|p| p.kind.needs_v2()) {
            return Err(format!("parameter `{}`: WebAssembly plug-ins use plug-in API 1 parameter types (no point3, layer, text or hidden)", p.id));
        }
        let inst = pending.finish(abi)?;
        Ok(WasmPlugin { manifest, source: source.to_string(), abi, engine, module, pool: Mutex::new(vec![inst]) })
    }

    /// An idle instance, or a fresh one when the pool is empty.
    fn take(&self) -> Result<Inst, String> {
        if let Some(i) = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pop() {
            return Ok(i);
        }
        instantiate(&self.engine, &self.module, self.abi)
    }

    /// Return a working instance to the pool.
    fn give_back(&self, inst: Inst) {
        let mut p = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // An idle-instance cache is optional; allocation failure safely drops this instance.
        let idle_bytes: usize = p.iter().map(|i| i.memory.data(&i.store).len()).sum();
        if p.len() < MAX_IDLE_INSTANCES && inst.memory.data(&inst.store).len() <= MAX_IDLE_BYTES.saturating_sub(idle_bytes) && p.try_reserve(1).is_ok() {
            p.push(inst);
        }
    }

    /// Serialise directly into the interpreter's checked memory range. Do not retain a second
    /// full byte copy of the input frames alongside the guest's linear memory.
    fn render_frame(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: Option<&dyn PluginHost>) -> Result<(), String> {
        frame.validate(params, time)?;
        let temporal = self.abi == 2;
        let plan = TransferPlan::new(frame.pixels.len(), params.flat.len(), temporal)?;
        let mut inst = self.take()?;
        inst.store.set_fuel(plan.fuel).map_err(err)?;
        let base = inst.alloc.call(&mut inst.store, plan.total as i32).map_err(|e| format!("ec_alloc trapped: {e}"))? as u32 as usize;
        let end = base.checked_add(plan.total).ok_or("ec_alloc returned an overflowing buffer address")?;
        if end > inst.memory.data(&inst.store).len() {
            return Err("ec_alloc returned a buffer out of bounds".into());
        }
        if !base.is_multiple_of(8) {
            return Err("ec_alloc returned a buffer that is not 8-byte aligned".into());
        }
        let input_end = plan.params_bytes + plan.frame_bytes;
        let next_offset = input_end + plan.frame_bytes;
        let data = inst.memory.data_mut(&mut inst.store).get_mut(base..end).ok_or("ec_alloc returned a buffer out of bounds")?;
        let param_bytes = data.get_mut(..plan.params_bytes).ok_or("invalid plug-in parameter range")?;
        for (bytes, value) in param_bytes.as_chunks_mut::<8>().0.iter_mut().zip(params.flat) {
            *bytes = value.to_le_bytes();
        }
        write_pixels(data.get_mut(plan.params_bytes..input_end).ok_or("invalid plug-in input range")?, frame.pixels);
        let input = ((base + plan.params_bytes) as i32, frame.width as i32, frame.height as i32, base as i32, params.flat.len() as i32, time, frame.scale);
        let code = match &inst.render {
            Renderer::V1(f) => f.call(&mut inst.store, input).map_err(|e| format!("ec_render trapped: {e}"))?,
            Renderer::V2(f) => {
                let (prev_time, next_time) = neighbour_times(time, host.map_or(30.0, |host| host.frame_rate()));
                let prev = write_neighbour(data.get_mut(input_end..next_offset).ok_or("invalid previous plug-in frame range")?, host, prev_time, frame)?;
                let next = write_neighbour(data.get_mut(next_offset..).ok_or("invalid next plug-in frame range")?, host, next_time, frame)?;
                let (px, w, h, p, n, t, scale) = input;
                f.call(
                    &mut inst.store,
                    (
                        px,
                        w,
                        h,
                        p,
                        n,
                        t,
                        scale,
                        (base + input_end) as i32,
                        prev.unwrap_or(0.0),
                        (base + next_offset) as i32,
                        next.unwrap_or(0.0),
                        i32::from(prev.is_some()) | (i32::from(next.is_some()) << 1),
                    ),
                )
                .map_err(|e| format!("ec_render2 trapped: {e}"))?
            }
        };
        if code != 0 {
            let export = if temporal { "ec_render2" } else { "ec_render" };
            return Err(format!("{export} returned error {code}"));
        }
        let out = inst.memory.data(&inst.store).get(base + plan.params_bytes..base + input_end).ok_or("plug-in output out of bounds")?;
        for (px, b) in frame.pixels.iter_mut().zip(out.as_chunks::<16>().0) {
            for (c, v) in px.iter_mut().zip(b.as_chunks::<4>().0) {
                *c = f32::from_le_bytes(*v);
            }
        }
        self.give_back(inst);
        Ok(())
    }
}

fn write_pixels(out: &mut [u8], pixels: &[[f32; 4]]) {
    for (bytes, pixel) in out.as_chunks_mut::<16>().0.iter_mut().zip(pixels) {
        for (bytes, channel) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(pixel) {
            *bytes = channel.to_le_bytes();
        }
    }
}

fn write_neighbour(out: &mut [u8], host: Option<&dyn PluginHost>, t: f64, frame: &PluginFrame) -> Result<Option<f64>, String> {
    let Some(img) = host.filter(|_| t.is_finite()).and_then(|host| host.input_at(t)) else {
        out.fill(0);
        return Ok(None);
    };
    let pixels = img.into_grid(frame.width, frame.height, frame.origin, frame.scale)?;
    write_pixels(out, &pixels);
    Ok(Some(t))
}

/// The layer times of the frames around `time` on a `fps` grid: the frame before and after it
/// at a frame boundary, the two frames that bracket it between frames.
fn neighbour_times(time: f64, fps: f64) -> (f64, f64) {
    if !fps.is_finite() || fps <= 0.0 {
        return (time - 1.0 / 30.0, time + 1.0 / 30.0);
    }
    let step = 1.0 / fps;
    let at = time * fps;
    // Frame times are not exact in floating point: at NTSC rates `time * fps` often lands a few
    // ulps above or below an integer. Treat a near-integer as a frame boundary, so the current
    // frame is never handed back as its own neighbour.
    if (at - at.round()).abs() < 1e-6 { (time - step, time + step) } else { (at.floor() / fps, at.ceil() / fps) }
}

impl EffectPlugin for WasmPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn source(&self) -> String {
        self.source.clone()
    }

    fn reads_other_times(&self) -> bool {
        self.abi >= 2
    }

    fn render(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64) -> Result<(), String> {
        self.render_frame(frame, params, time, None)
    }

    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        self.render_frame(frame, params, time, Some(host))
    }
}

#[cfg(test)]
mod tests {
    use super::neighbour_times;

    /// NTSC frame times do not multiply back exactly; every frame boundary must still get the
    /// frames either side of it, never the frame itself.
    #[test]
    fn frame_boundaries_get_their_neighbours_at_ntsc_rates() {
        let fps = 24000.0 / 1001.0;
        for n in 0..2400 {
            // 24000/1001 fps at 254 016 000 000 ticks/s, as `Tick` stores it.
            let time = (n * 10_594_584_000_i64) as f64 / 254_016_000_000.0;
            let (prev, next) = neighbour_times(time, fps);
            assert!((prev - (time - 1.0 / fps)).abs() < 1e-9, "frame {n}: prev {prev}, current {time}");
            assert!((next - (time + 1.0 / fps)).abs() < 1e-9, "frame {n}: next {next}, current {time}");
        }
    }

    #[test]
    fn plugin_transfer_plan_rejects_capacity_overflow_without_allocating() {
        use super::*;
        assert!(TransferPlan::new(usize::MAX, 0, false).unwrap_err().contains("overflow"));
        assert!(TransferPlan::new(0, usize::MAX, false).unwrap_err().contains("overflow"));
        assert!(TransferPlan::new(32 * 1024 * 1024 + 1, 0, false).is_err());
        assert!(TransferPlan::new(1, MAX_MEMORY, false).is_err());
        assert!(TransferPlan::new(32 * 1024 * 1024, 1024, true).is_err());
        assert!(TransferPlan::new(3840 * 2160, 1024, true).is_ok());
        assert!(transfer_bytes(usize::MAX, MAX_MANIFEST as usize).is_err());
        let small = TransferPlan::new(8, 6, false).unwrap();
        assert_eq!(small.params_bytes, 48);
        assert_eq!(small.total, 48 + 128);
        assert_eq!(small.fuel, FUEL_BASE + 8 * FUEL_PER_PIXEL);
        let temporal = TransferPlan::new(8, 6, true).unwrap();
        assert_eq!(temporal.frame_bytes, 128);
        assert_eq!(temporal.total, 48 + 3 * 128);
        assert_eq!(temporal.fuel, FUEL_BASE + 24 * FUEL_PER_PIXEL);
    }
}
