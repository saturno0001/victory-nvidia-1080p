//! Presented frames written to PNG files, to see what reaches the screen:
//! with `VICTORY_CAPTURE=<folder>`, every frame whose number is a power of
//! two (the frames the log reports) is saved as `frame-<n>.png`, at half
//! size. Only in builds with diagnostics.

use std::path::PathBuf;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// The folder frames go to, if capturing.
pub(crate) fn folder() -> Option<&'static PathBuf> {
    static FOLDER: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOLDER
        .get_or_init(|| std::env::var_os("VICTORY_CAPTURE").map(PathBuf::from))
        .as_ref()
}

/// Frames listed in `VICTORY_CAPTURE_FRAMES` (comma-separated): saved
/// too, and their draws traced at debug level.
pub(crate) fn listed(n: u64) -> bool {
    static LIST: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let named = LIST
        .get_or_init(|| {
            let list = std::env::var("VICTORY_CAPTURE_FRAMES").unwrap_or_default();
            list.split(',')
                .filter_map(|f| f.trim().parse().ok())
                .collect()
        })
        .contains(&n);
    // `VICTORY_CAPTURE_WORLD`: also the 2nd and the 6th frame after the first
    // one that ran 500 draws or more (a title's first 3D frames: their
    // numbers depend on how long the menus were shown), and the 30th and
    // the 80th (the title opens with a cutscene made in the
    // engine: later shots of it, in case the first is dark by design).
    //
    // `VICTORY_CAPTURE_WORLD_ALSO` (comma-separated): more frames counted
    // from that first one (the title's blue patches show from
    // about the 118th frame on, when the window's model has arrived and
    // the reflections hold values: none of the four above has them).
    static ALSO: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    let also = ALSO.get_or_init(|| {
        let list = std::env::var("VICTORY_CAPTURE_WORLD_ALSO").unwrap_or_default();
        list.split(',')
            .filter_map(|f| f.trim().parse().ok())
            .collect()
    });
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let after = n.wrapping_sub(first);
    named || first != u64::MAX && ([2, 6, 30, 80].contains(&after) || also.contains(&after))
}

#[cfg(feature = "diagnostics")]
struct FrameOps {
    frame: u64,
    index: u64,
    writer: std::io::BufWriter<std::fs::File>,
}

#[cfg(feature = "diagnostics")]
static FRAME_OPS: std::sync::Mutex<Option<FrameOps>> = std::sync::Mutex::new(None);

/// Keep only the pipeline and target IDs for draw operations in selected frames.
#[cfg(feature = "diagnostics")]
pub(crate) fn compact_ops() -> bool {
    static COMPACT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *COMPACT.get_or_init(|| std::env::var("VICTORY_CAPTURE_OPS").as_deref() == Ok("compact"))
}

/// With a capture folder, for the frames [`listed`]: `what` is added to
/// the frame's `frame-<n>-ops.txt`, one line per draw, dispatch, copy or
/// drop in the order recorded (the title records on several threads, so
/// lines of different lists interleave; each names its list). The file
/// says which pass writes which target, to find the pass whose output
/// stays empty.
#[cfg(feature = "diagnostics")]
pub(crate) fn op(list: usize, what: impl FnOnce() -> String) {
    use std::io::Write;
    // A world-frame capture can inspect textures without serializing all
    // the draw and dispatch arguments for those frames.
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_OPS").is_none_or(|v| v != "0")) {
        return;
    }
    let frame = crate::queue::presented() + 1;
    if !listed(frame) {
        // Before the world: the last lines are kept, and written out when
        // it starts (`before-world-ops.txt`): what the title drew just
        // before (the title shows a title card there, whose text
        // did not show).
        if !compact_ops() && world_on() && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX {
            // At most 300 lines of a frame: the world's first frame alone
            // (thousands of operations, recorded before it is known to be
            // the world's) pushed everything before it out.
            static IN_FRAME: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));
            {
                let mut in_frame = IN_FRAME.lock().unwrap_or_else(|e| e.into_inner());
                if in_frame.0 != frame {
                    *in_frame = (frame, 0);
                }
                in_frame.1 += 1;
                if in_frame.1 > 300 {
                    return;
                }
            }
            let what = what();
            let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
            if ring.len() >= RING_LINES {
                ring.pop_front();
            }
            ring.push_back(format!("frame {frame} list {list:#x} {what}"));
        }
        return;
    }
    let Some(folder) = folder() else {
        return;
    };
    let what = what();
    let mut file = FRAME_OPS.lock().unwrap_or_else(|e| e.into_inner());
    if file.as_ref().is_none_or(|f| f.frame != frame) {
        let Ok(made) = std::fs::File::create(folder.join(format!("frame-{frame}-ops.txt"))) else {
            return;
        };
        *file = Some(FrameOps { frame, index: 0, writer: std::io::BufWriter::new(made) });
    }
    if let Some(ops) = file.as_mut() {
        ops.index += 1;
        let _ = writeln!(ops.writer, "{} list {list:#x} {what}", ops.index);
    }
}

/// The last lines of [`op`] before the world.
#[cfg(feature = "diagnostics")]
static RING: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
#[cfg(feature = "diagnostics")]
const RING_LINES: usize = 6000;

/// DrawIndirect records read after the list's fence has completed.
pub(crate) struct DrawArguments {
    pub(crate) frame: u64,
    pub(crate) shader: String,
    pub(crate) title_argument: u64,
    pub(crate) readback: ID3D12Resource,
    pub(crate) count: usize,
}

/// Number of argument records in the material compaction pass's UAV.
pub(crate) const MATERIAL_DRAW_RECORDS: usize = 64;

pub(crate) fn material_arguments_requested(shader: &str) -> bool {
    static HASH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HASH.get_or_init(|| std::env::var("VICTORY_CAPTURE_MATERIAL_ARGUMENTS").ok())
        .as_deref() == Some(shader)
}

/// A specific texture read or written by a compute pass.
pub(crate) struct ComputeTextureBinding {
    pub(crate) name: &'static str,
    pub(crate) table: u8,
    pub(crate) offset: u32,
    pub(crate) unordered: bool,
    pub(crate) read: ComputeTextureRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComputeTextureRead {
    Barriers,
    Full,
    Region([usize; 4]),
}

const MATERIAL_SHADER: &str = "f0c91b4d2578f5bf";
const MATERIAL_CONSUMER_SHADER: &str = "cb6adcc6da2613ff";

/// Texture inputs in table zero that feed the translated material mask at table one + 40.
pub(crate) fn material_input_offsets(shader: &str) -> Option<&'static [u32]> {
    const INPUTS: &[u32] = &[368, 432, 584, 664, 752, 872, 880, 992, 1000, 1016, 1168, 1264, 1312];
    (shader == MATERIAL_SHADER).then_some(INPUTS)
}

/// Full-size RGBA8 textures confirmed at the material mask's table-zero slots.
pub(crate) const MASK_RGBA_INPUTS: [(&str, u32); 6] = [
    ("mask-584", 584),
    ("mask-752", 752),
    ("mask-872", 872),
    ("mask-1000", 1000),
    ("mask-1168", 1168),
    ("mask-1264", 1264),
];

/// Samples once per four presents for a bounded number of frames.
pub(crate) fn mask_rgba_sample(shader: &str) -> Option<(u64, ComputeTextureRead)> {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static READ: std::sync::OnceLock<Option<ComputeTextureRead>> = std::sync::OnceLock::new();
    static FIRST: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST: AtomicU64 = AtomicU64::new(0);
    if shader != MATERIAL_SHADER {
        return None;
    }
    let read = (*READ.get_or_init(|| {
        material_flow_read(std::env::var_os("VICTORY_CAPTURE_MASK_RGBA").as_deref(), material_probe_rect())
    }))?;
    let frame = crate::queue::presented() + 1;
    let paired = folder().is_some();
    if paired && !listed(frame) {
        return None;
    }
    let first = FIRST.fetch_min(frame, Relaxed).min(frame);
    let offset = frame - first;
    if offset > 400 || (!paired && offset % 4 != 0) || LAST.fetch_max(frame, Relaxed) >= frame {
        return None;
    }
    tracing::info!(frame, "material mask regions scheduled");
    Some((frame, read))
}

/// Use the material probe's transitions without allocating a readback buffer.
pub(crate) fn material_barriers_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_CAPTURE_MATERIAL_BARRIERS_ONLY"))
}

fn material_probe_rect() -> Option<[usize; 4]> {
    static RECT: std::sync::OnceLock<Option<[usize; 4]>> = std::sync::OnceLock::new();
    *RECT.get_or_init(|| {
        let rect = parse_compute_texture_crop(&std::env::var("VICTORY_CAPTURE_MATERIAL_PROBE").ok()?)?;
        (rect[2] <= 256 && rect[3] <= 256).then_some(rect)
    })
}

/// Sample the same frame offsets with or without a texture read.
fn material_sample_frame(frame: u64, start: bool) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FIRST: AtomicU64 = AtomicU64::new(u64::MAX);
    let first = if start { FIRST.fetch_min(frame, Ordering::Relaxed).min(frame) } else { FIRST.load(Ordering::Relaxed) };
    frame.checked_sub(first).is_some_and(|offset| [2, 6, 12, 24, 42, 80, 122, 150].contains(&offset))
}

fn material_flow_read(mode: Option<&std::ffi::OsStr>, rect: Option<[usize; 4]>) -> Option<ComputeTextureRead> {
    match mode? {
        value if value == "barriers" => Some(ComputeTextureRead::Barriers),
        value if value != "0" => rect.map(ComputeTextureRead::Region),
        _ => None,
    }
}

fn configured_material_flow_read() -> Option<ComputeTextureRead> {
    static READ: std::sync::OnceLock<Option<ComputeTextureRead>> = std::sync::OnceLock::new();
    *READ.get_or_init(|| {
        material_flow_read(std::env::var_os("VICTORY_CAPTURE_MATERIAL_FLOW").as_deref(), material_probe_rect())
    })
}

fn material_flow_binding(shader: &str, after_dispatch: bool) -> Option<ComputeTextureBinding> {
    // The producer writes table 1 + 40; this consumer reads that texture at table 1 + 48.
    let (name, offset) = match (shader, after_dispatch) {
        (MATERIAL_SHADER, true) => ("material-output", 40),
        (MATERIAL_CONSUMER_SHADER, false) => ("material-consumer", 48),
        _ => return None,
    };
    Some(ComputeTextureBinding { name, table: 1, offset, unordered: after_dispatch, read: ComputeTextureRead::Barriers })
}

pub(crate) fn compute_material_flow(shader: &str, after_dispatch: bool) -> Option<(u64, ComputeTextureBinding)> {
    let mut binding = material_flow_binding(shader, after_dispatch)?;
    if folder().is_some() {
        return None;
    }
    binding.read = configured_material_flow_read()?;
    let frame = crate::queue::presented() + 1;
    material_sample_frame(frame, false).then_some((frame, binding))
}

pub(crate) fn compute_texture_input(shader: &str) -> Option<(u64, ComputeTextureBinding)> {
    static VISIBILITY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static BASE_COLOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let visibility = VISIBILITY.get_or_init(|| std::env::var("VICTORY_CAPTURE_WEATHERING_VISIBILITY").ok());
    let base_color = *BASE_COLOR.get_or_init(|| std::env::var("VICTORY_CAPTURE_MATERIAL_BASE_COLOR").as_deref() == Ok("1"));
    let standalone = shader == MATERIAL_SHADER && material_barriers_only() && folder().is_none();
    let mut input = if (base_color || standalone) && shader == MATERIAL_SHADER {
        let read = if material_barriers_only() { ComputeTextureRead::Barriers } else { ComputeTextureRead::Full };
        ComputeTextureBinding { name: "base-color", table: 0, offset: 584, unordered: false, read }
    } else if visibility.as_deref() == Some(shader) {
        ComputeTextureBinding { name: "visibility", table: 1, offset: 8, unordered: false, read: ComputeTextureRead::Full }
    } else {
        return None;
    };
    let frame = crate::queue::presented() + 1;
    if standalone {
        let rect = material_probe_rect();
        if (rect.is_some() || configured_material_flow_read().is_some())
            && material_sample_frame(frame, true)
            && let Some(rect) = rect
        {
            input.read = ComputeTextureRead::Region(rect);
        }
    }
    (standalone || listed(frame)).then_some((frame, input))
}

pub(crate) fn rgba8_bytes(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_R8G8B8A8_TYPELESS | DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB)
}

/// Selected pixels from a texture, recorded around the compute dispatch.
pub(crate) struct ComputeTextureReadback {
    pub(crate) name: &'static str,
    pub(crate) frame: u64,
    pub(crate) resource: usize,
    pub(crate) buffer: ID3D12Resource,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) probe: Option<[usize; 4]>,
}

fn parse_compute_texture_crop(value: &str) -> Option<[usize; 4]> {
    let mut fields = value.split(',').map(|field| field.trim().parse::<usize>().ok());
    let [left, top, width, height] = [fields.next()??, fields.next()??, fields.next()??, fields.next()??];
    if fields.next().is_some() || width == 0 || height == 0 {
        return None;
    }
    left.checked_add(width)?;
    top.checked_add(height)?;
    Some([left, top, width, height])
}

impl ComputeTextureReadback {
    pub(crate) fn report(&self) {
        // Optional x, y, width, height in raw texture pixels. The default samples the kitchen ceiling.
        static RECT: std::sync::OnceLock<[usize; 4]> = std::sync::OnceLock::new();
        let [left, top, width, height] = if let Some([_, _, width, height]) = self.probe {
            [0, 0, width, height]
        } else {
            *RECT.get_or_init(|| {
                std::env::var("VICTORY_CAPTURE_TEXTURE_RECT").ok()
                    .and_then(|value| parse_compute_texture_crop(&value))
                    .unwrap_or([394, 26, 56, 42])
            })
        };
        let f = self.footprint.Footprint;
        if !rgba8_bytes(f.Format)
            || (f.Width as usize) < left + width || (f.Height as usize) < top + height
        {
            return;
        }
        let pitch = f.RowPitch as usize;
        let start = self.footprint.Offset as usize;
        let end = start + (top + height - 1) * pitch + (left + width) * 4;
        let range = D3D12_RANGE { Begin: start + top * pitch + left * 4, End: end };
        let mut ptr = std::ptr::null_mut();
        // SAFETY: the fence passed, and the D3D12 copy footprint covers this rectangle.
        let bytes = unsafe {
            if self.buffer.Map(0, Some(&range), Some(&mut ptr)).is_err() {
                return;
            }
            let mut bytes = Vec::with_capacity(width * height * 4);
            if !ptr.is_null() {
                for y in top..top + height {
                    let from = ptr.cast::<u8>().add(start + y * pitch + left * 4);
                    bytes.extend_from_slice(std::slice::from_raw_parts(from, width * 4));
                }
            }
            self.buffer.Unmap(0, Some(&D3D12_RANGE::default()));
            bytes
        };
        if bytes.is_empty() {
            return;
        }
        if let Some(rect) = self.probe {
            let mut levels: Vec<_> = bytes.chunks_exact(4).map(|p| {
                (54 * u32::from(p[0]) + 183 * u32::from(p[1]) + 19 * u32::from(p[2])) >> 8
            }).collect();
            let black = bytes.chunks_exact(4).filter(|p| p[..3] == [0, 0, 0]).count();
            let pixels = levels.len();
            let (_, median, _) = levels.select_nth_unstable(pixels / 2);
            let digest = blake3::hash(&bytes);
            let rgba: [u8; 4] = std::array::from_fn(|channel| {
                let mut values: Vec<_> = bytes.chunks_exact(4).map(|p| p[channel]).collect();
                *values.select_nth_unstable(pixels / 2).1
            });
            tracing::info!(input = self.name, frame = self.frame, resource = self.resource,
                ?rect, pixels, black, median = *median, digest = %digest, ?rgba,
                "material input region read after fence");
            return;
        }
        let Some(folder) = folder() else { return };
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!("{}-{}-{:#x}-{serial}.rgba", self.name, self.frame, self.resource));
        match std::fs::write(&path, bytes) {
            Ok(()) => tracing::info!(input = self.name, frame = self.frame, resource = self.resource, ?path, "compute texture input saved"),
            Err(error) => tracing::warn!(input = self.name, ?path, %error, "compute texture input could not be saved"),
        }
    }
}

/// Exact pixel-shader hashes to inspect on frames selected for capture.
pub(crate) fn indirect_draw_requested(frame: u64, shader: &str) -> bool {
    static HASHES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        std::env::var("VICTORY_CAPTURE_INDIRECT_SHADERS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|hash| hash.len() == 16 && hash.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
            .collect()
    });
    !hashes.is_empty() && hashes.iter().any(|hash| hash == shader) && listed(frame)
}

impl DrawArguments {
    pub(crate) fn report(&self) {
        let mut ptr = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: self.count * size_of::<D3D12_DRAW_ARGUMENTS>() };
        // SAFETY: the list has completed and the readback holds `count` draw records.
        unsafe {
            if self.readback.Map(0, Some(&range), Some(&mut ptr)).is_err() {
                return;
            }
            if !ptr.is_null() {
                let draws = std::slice::from_raw_parts(ptr.cast::<D3D12_DRAW_ARGUMENTS>(), self.count);
                self.log_draws(draws);
            }
            self.readback.Unmap(0, Some(&D3D12_RANGE::default()));
        }
    }

    fn log_draws(&self, draws: &[D3D12_DRAW_ARGUMENTS]) {
        let [args] = draws else {
            let instances: Vec<u32> = draws.iter().map(|args| args.InstanceCount).collect();
            let vertices: Vec<u32> = draws.iter().map(|args| args.VertexCountPerInstance).collect();
            tracing::info!(
                frame = self.frame,
                shader = self.shader,
                title_argument = format_args!("{:#x}", self.title_argument),
                ?vertices, ?instances,
                "captured material argument producer"
            );
            return;
        };
        tracing::info!(
            frame = self.frame,
            shader = self.shader,
            title_argument = format_args!("{:#x}", self.title_argument),
            vertices = args.VertexCountPerInstance,
            instances = args.InstanceCount,
            first_vertex = args.StartVertexLocation,
            first_instance = args.StartInstanceLocation,
            "captured indirect draw arguments"
        );
    }
}

/// Whether `VICTORY_CAPTURE_WORLD` is set.
fn world_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_WORLD").is_some())
}

/// The first frame that ran 500 draws or more (`VICTORY_CAPTURE_WORLD`).
static WORLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// At the present of `frame`: the draws run on the host so far.
pub(crate) fn frame_drew(frame: u64, drawn: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let before = LAST.swap(drawn, Relaxed);
    if world_on()
        && drawn.saturating_sub(before) >= 500
        && WORLD.compare_exchange(u64::MAX, frame, Relaxed, Relaxed).is_ok()
    {
        tracing::info!(frame, "the first frame of 500 draws or more: frames {} and {} are captured", frame + 2, frame + 6);
        #[cfg(feature = "diagnostics")]
        if let Some(folder) = folder() {
            let lines: Vec<String> = std::mem::take(&mut *RING.lock().unwrap_or_else(|e| e.into_inner())).into();
            let _ = std::fs::write(folder.join("before-world-ops.txt"), lines.join("
"));
        }
    }
}

/// Whether frame `n` is saved.
pub(crate) fn wanted(n: u64) -> bool {
    // Before the world, with `VICTORY_CAPTURE_WORLD`: every 16th frame too
    // (small pictures of menus, loading screens and title cards).
    // `VICTORY_CAPTURE_WORLD_BEFORE=0` omits that periodic readback.
    static BEFORE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let before_world = world_on()
        && n.is_multiple_of(16)
        && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX
        && *BEFORE.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_WORLD_BEFORE").is_none_or(|v| v != "0"));
    // In the world: every 8th frame's picture, a timeline of the opening
    // cutscene (its shots do not fall on the same frame numbers from run to
    // run, so single frames cannot be compared between runs).
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let in_world = world_on() && first != u64::MAX && n > first && (n - first).is_multiple_of(8);
    folder().is_some() && (n.is_power_of_two() || listed(n) || before_world || in_world)
}

/// Saves 8-bit RGBA or BGRA rows (`pitch` bytes apart) as frame `n`.
pub(crate) fn save(n: u64, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    #[cfg(feature = "diagnostics")]
    if listed(n) {
        use std::io::Write;
        let mut file = FRAME_OPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ops) = file.as_mut().filter(|ops| ops.frame == n)
            && let Err(error) = ops.writer.flush()
        {
            tracing::warn!(frame = n, %error, "frame operations could not be flushed");
        }
    }
    save_as(&format!("frame-{n}"), width, height, pitch, bgra, rows);
}

/// Saves 8-bit RGBA or BGRA rows as `<name>.png`, at half size.
fn save_as(name: &str, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    let Some(folder) = folder() else { return };
    let (w, h) = ((width / 2).max(1), (height / 2).max(1));
    // Filter byte 0 per row, then RGB of every other pixel of every other row.
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let row = &rows[(2 * y).min(height as usize - 1) * pitch..];
        for x in 0..w as usize {
            let p = &row[(2 * x).min(width as usize - 1) * 4..][..3];
            if bgra {
                raw.extend([p[2], p[1], p[0]]);
            } else {
                raw.extend_from_slice(p);
            }
        }
    }
    let png = encode(w, h, &raw);
    let path = folder.join(format!("{name}.png"));
    match std::fs::write(&path, png) {
        Ok(()) => tracing::info!(path = %path.display(), "frame saved"),
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "frame not saved"),
    }
}

/// A PNG of `width * height` pixels of 8-bit RGB.
pub(crate) fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let row = width as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in rgb.chunks_exact(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    encode(width, height, &raw)
}

/// A PNG of rows of RGB, each behind its filter byte.
fn encode(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, rc) = zlib_rs::compress_slice(&mut compressed, raw, zlib_rs::DeflateConfig::new(3));
    debug_assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let crc = crc32(&png[start..]);
    png.extend(crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Records a copy of `texture` (in the copy-source state) into a
/// readback buffer.
pub(crate) fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    read_back_of(device, list, texture, 0, None)
}

/// Records a readback covering only a rectangle of the first RGBA8 subresource.
pub(crate) fn read_back_region(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    rect: [usize; 4],
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    read_back_of(device, list, texture, 0, Some(rect))
}

fn readback_region(
    desc: D3D12_RESOURCE_DESC,
    [left, top, width, height]: [usize; 4],
) -> Option<(D3D12_RESOURCE_DESC, D3D12_BOX)> {
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.SampleDesc.Count != 1
        || !rgba8_bytes(desc.Format) || width == 0 || height == 0
    {
        return None;
    }
    let right = u32::try_from(left.checked_add(width)?).ok()?;
    let bottom = u32::try_from(top.checked_add(height)?).ok()?;
    if u64::from(right) > desc.Width || bottom > desc.Height {
        return None;
    }
    let cropped = D3D12_RESOURCE_DESC {
        Width: width as u64,
        Height: height as u32,
        DepthOrArraySize: 1,
        MipLevels: 1,
        ..desc
    };
    let region = D3D12_BOX { left: left as u32, top: top as u32, front: 0, right, bottom, back: 1 };
    Some((cropped, region))
}

/// As [`read_back`], of subresource `sub`, or a crop of the first subresource.
fn read_back_of(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
    rect: Option<[usize; 4]>,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    let (desc, region) = if let Some(rect) = rect {
        let (cropped, region) = readback_region(desc, rect)?;
        (cropped, Some(region))
    } else {
        (desc, None)
    };
    // SAFETY: outputs for one subresource.
    unsafe {
        device.GetCopyableFootprints(
            &desc,
            sub,
            1,
            0,
            Some(&mut footprint),
            None,
            None,
            Some(&mut total),
        );
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub,
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, region.as_ref().map(std::ptr::from_ref));
        Some((buffer, footprint))
    }
}

/// Saves a frame read back by [`read_back`] (8-bit color only).
pub(crate) fn save_read_back(
    frame: u64,
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    let f = footprint.Footprint;
    let bgra = match f.Format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => false,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => true,
        other => {
            tracing::warn!(format = other.0, "frame not saved: not 8-bit color");
            return;
        }
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished (every submission is waited for); the
    // mapping spans the footprint's rows.
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let len = f.RowPitch as usize * f.Height as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), len);
        save(frame, f.Width, f.Height, f.RowPitch as usize, bgra, rows);
        buffer.Unmap(0, None);
    }
}

/// With `VICTORY_DUMP_TARGETS` set: title textures the frames listed in
/// `VICTORY_CAPTURE_FRAMES` render to or write, in first-use order, saved
/// at that frame's present as `frame-<n>-<i>-<resource>-<w>x<h>-f<format>.png`
/// (what each holds at the end of the frame; formats normalized to show
/// structure: floats scaled by their largest value, depth by its range).
/// The host copies are held: the title may release a target before the
/// frame is presented.
static TARGETS: std::sync::Mutex<Vec<(usize, std::sync::Arc<crate::resource::HostTexture>)>> =
    std::sync::Mutex::new(Vec::new());

fn dump_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| folder().is_some() && (crate::switch::on("VICTORY_DUMP_TARGETS") || material_grid()))
}

/// The material classifiers use 32-bit words, which lose their values in the PNG view.
/// This capture mode saves only 40 by 23 word targets, with no GPU row padding.
fn material_grid() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_CAPTURE_MATERIAL_GRID"))
}

/// Notes a title texture the frame being built renders to or writes.
pub(crate) fn note_target(resource: crate::object::This) {
    if resource.is_null() || !dump_on() || !listed(crate::queue::presented() + 1) {
        return;
    }
    let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if !targets.iter().any(|&(r, _)| r == resource as usize)
        && let Some(copy) = crate::resource::host_copy(resource)
    {
        if material_grid() {
            // SAFETY: the host copy owns the texture.
            let d = unsafe { copy.texture.GetDesc() };
            if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
                || d.Format != DXGI_FORMAT_R32_UINT || d.Width != 40 || d.Height != 23
            {
                return;
            }
        }
        targets.push((resource as usize, copy));
    }
}

/// At the present of frame `frame`: saves the noted targets.
pub(crate) fn dump_targets(frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let targets = std::mem::take(&mut *TARGETS.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(host) = crate::host::host() else { return };
    for (i, (resource, copy)) in targets.iter().enumerate() {
        let texture = &copy.texture;
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        if d.SampleDesc.Count > 1 || d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
            continue;
        }
        // Every submission has run; the dump's list moves it there and back.
        let state = copy.state.load(Relaxed);
        dump_one(host, texture, state, frame, i, *resource as crate::object::This, &d);
    }
}

fn dump_one(
    host: &crate::host::Host,
    texture: &ID3D12Resource,
    state: u32,
    frame: u64,
    i: usize,
    resource: crate::object::This,
    d: &D3D12_RESOURCE_DESC,
) {
    let grid = material_grid();
    let Ok(list) = host.new_list() else { return };
    let state = D3D12_RESOURCE_STATES(crate::host::legal_state(texture, state) as i32);
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    // SAFETY: an open list of ours and a live texture.
    let read = unsafe {
        if state != copy {
            list.list
                .ResourceBarrier(&[crate::host::transition(texture, state, copy)]);
        }
        let read = read_back(&host.device, &list.list, texture);
        // The stencil plane of a depth-stencil target, which the title's
        // lighting reads (material class in the low bits; 0x08 "inside a
        // room", which the lamps of a room are multiplied by): the plane
        // after the depth plane of a one-level, one-slice texture.
        let stencil = (matches!(d.Format.0, 19..=22 | 44..=47)
            && d.MipLevels == 1
            && d.DepthOrArraySize == 1)
            .then(|| read_back_of(&host.device, &list.list, texture, 1, None))
            .flatten();
        if state != copy {
            list.list
                .ResourceBarrier(&[crate::host::transition(texture, copy, state)]);
        }
        (read, stencil)
    };
    let (read, stencil) = read;
    list.close();
    host.execute(&[&list]);
    if let Some((buffer, footprint)) = stencil {
        stencil_values(&buffer, &footprint, frame, resource);
    }
    let Some((buffer, footprint)) = read else { return };
    let f = footprint.Footprint;
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished; the mapping spans the footprint's rows.
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let pitch = f.RowPitch as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * f.Height as usize);
        if grid {
            let bytes: Vec<u8> = rows.chunks_exact(pitch)
                .flat_map(|row| &row[..f.Width as usize * size_of::<u32>()])
                .copied()
                .collect();
            let name = format!("frame-{frame}-{i:02}-{resource:?}-{}x{}-f{}.bin", d.Width, d.Height, d.Format.0);
            if let Some(folder) = folder() {
                let path = folder.join(name);
                match std::fs::write(&path, bytes) {
                    Ok(()) => tracing::info!(?path, "material grid saved"),
                    Err(error) => tracing::warn!(?path, %error, "material grid could not be saved"),
                }
            }
            buffer.Unmap(0, None);
            return;
        }
        // A 24-bit depth plane comes back as 32-bit words: which depth values
        // (low 24 bits) and which top bytes it holds, the most common first.
        if matches!(d.Format.0, 44..=47) {
            let mut depths = std::collections::HashMap::<u32, u32>::new();
            let mut tops = std::collections::HashMap::<u32, u32>::new();
            for y in 0..f.Height as usize {
                for x in 0..f.Width as usize {
                    let at = y * pitch + x * 4;
                    let w = u32::from_le_bytes(rows[at..at + 4].try_into().unwrap_or([0; 4]));
                    *depths.entry(w & 0xff_ffff).or_default() += 1;
                    *tops.entry(w >> 24).or_default() += 1;
                }
            }
            let most = |m: std::collections::HashMap<u32, u32>| {
                let mut v: Vec<(u32, u32)> = m.into_iter().collect();
                v.sort_by_key(|e| std::cmp::Reverse(e.1));
                (v.len(), v.into_iter().take(12).collect::<Vec<_>>())
            };
            tracing::info!(?resource, depths = ?most(depths), top_bytes = ?most(tops), "24-bit depth plane values (value, texels)");
        }
        if let Some(rgba) = to_rgba(f.Format.0 as u32, f.Width as usize, f.Height as usize, pitch, rows) {
            let name = format!(
                "frame-{frame}-{i:02}-{resource:?}-{}x{}-f{}",
                d.Width, d.Height, d.Format.0
            );
            save_as(&name, f.Width, f.Height, f.Width as usize * 4, false, &rgba);
        } else {
            tracing::info!(format = f.Format.0, ?resource, "target not dumped: format");
        }
        buffer.Unmap(0, None);
    }
}

/// Logs which values a stencil plane read back by [`read_back_of`] holds
/// (the most common first), how many texels have each of its bits, and the
/// box of the texels with bit 3 (0x08).
fn stencil_values(
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    frame: u64,
    resource: crate::object::This,
) {
    let f = footprint.Footprint;
    let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished; the mapping spans the footprint's rows of
    // one byte a texel, the last row without its padding.
    unsafe {
        if h == 0 || w == 0 || buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * (h - 1) + w);
        let mut values = [0u32; 256];
        let mut bits = [0u32; 8];
        // Left, top, right, bottom of the texels with bit 3.
        let mut inside = [u32::MAX, u32::MAX, 0, 0];
        for y in 0..h {
            for (x, &v) in rows[y * pitch..y * pitch + w].iter().enumerate() {
                values[usize::from(v)] += 1;
                for (bit, count) in bits.iter_mut().enumerate() {
                    *count += u32::from(v >> bit & 1);
                }
                if v & 8 != 0 {
                    inside = [
                        inside[0].min(x as u32),
                        inside[1].min(y as u32),
                        inside[2].max(x as u32),
                        inside[3].max(y as u32),
                    ];
                }
            }
        }
        let mut most: Vec<(usize, u32)> = values
            .iter()
            .copied()
            .enumerate()
            .filter(|v| v.1 != 0)
            .collect();
        most.sort_by_key(|v| std::cmp::Reverse(v.1));
        most.truncate(16);
        tracing::info!(
            frame,
            ?resource,
            width = w,
            height = h,
            values = ?most,
            texels_with_bit = ?bits,
            bit3_box = ?inside,
            "stencil plane values (value, texels)"
        );
        buffer.Unmap(0, None);
    }
}

fn half(h: u16) -> f32 {
    let (sign, exp, man) = ((h >> 15) as u32, ((h >> 10) & 0x1f) as i32, (h & 0x3ff) as f32);
    let v = match exp {
        0 => man * 2f32.powi(-24),
        31 => f32::INFINITY,
        e => (1.0 + man / 1024.0) * 2f32.powi(e - 15),
    };
    if sign == 1 { -v } else { v }
}

/// A float packed in `bits` with a 5-bit exponent and `man` mantissa bits
/// (the 11- and 10-bit floats of R11G11B10).
fn small_float(bits: u32, man: u32) -> f32 {
    let (exp, m) = ((bits >> man) & 0x1f, (bits & ((1 << man) - 1)) as f32);
    match exp {
        0 => m / (1 << man) as f32 * 2f32.powi(-14),
        31 => f32::INFINITY,
        e => (1.0 + m / (1 << man) as f32) * 2f32.powi(e as i32 - 15),
    }
}

/// Rows of a host format as 8-bit RGBA: 8-bit color as is, everything else
/// as channel values scaled so the largest finite one is white (single
/// channels: lowest black, highest white, as grey). `None` for formats not
/// handled.
fn to_rgba(format: u32, w: usize, h: usize, pitch: usize, rows: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(w * h * 4);
    let px = |x: usize, y: usize, n: usize| &rows[y * pitch + x * n..][..n];
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap_or([0; 4]));
    // Channel values as floats, then scaled.
    type Decode = Box<dyn Fn(&[u8]) -> [f32; 3]>;
    let (n, decode): (usize, Decode) = match format {
        27..=32 => {
            for y in 0..h {
                for x in 0..w {
                    let p = px(x, y, 4);
                    out.extend([p[0], p[1], p[2], 255]);
                }
            }
            return Some(out);
        }
        // B8G8R8A8 and B8G8R8X8 (89 is R10G10B10_XR_BIAS_A2, below).
        87 | 88 | 90..=93 => {
            for y in 0..h {
                for x in 0..w {
                    let p = px(x, y, 4);
                    out.extend([p[2], p[1], p[0], 255]);
                }
            }
            return Some(out);
        }
        23..=25 | 89 => (4, Box::new(move |b| {
            let v = u32_at(b, 0);
            [(v & 0x3ff) as f32, (v >> 10 & 0x3ff) as f32, (v >> 20 & 0x3ff) as f32]
        })),
        26 => (4, Box::new(move |b| {
            let v = u32_at(b, 0);
            [small_float(v & 0x7ff, 6), small_float(v >> 11 & 0x7ff, 6), small_float(v >> 22, 5)]
        })),
        9..=10 => (8, Box::new(move |b| [half(u16_at(b, 0)), half(u16_at(b, 1)), half(u16_at(b, 2))])),
        11..=14 => (8, Box::new(move |b| [0, 1, 2].map(|i| f32::from(u16_at(b, i))))),
        33..=34 => (4, Box::new(move |b| [half(u16_at(b, 0)), half(u16_at(b, 1)), 0.0])),
        1..=2 => (16, Box::new(move |b| {
            [0, 1, 2].map(|i| f32::from_bits(u32_at(b, i)))
        })),
        15..=16 => (8, Box::new(move |b| [f32::from_bits(u32_at(b, 0)), f32::from_bits(u32_at(b, 1)), 0.0])),
        35..=38 => (4, Box::new(move |b| [f32::from(u16_at(b, 0)), f32::from(u16_at(b, 1)), 0.0])),
        48..=52 => (2, Box::new(move |b| [f32::from(b[0]), f32::from(b[1]), 0.0])),
        // Single channels (and depth planes): shown as grey.
        39..=43 => (4, Box::new(move |b| [f32::from_bits(u32_at(b, 0)); 3])),
        19..=22 => (8, Box::new(move |b| [f32::from_bits(u32_at(b, 0)); 3])),
        44..=47 => (4, Box::new(move |b| [(u32_at(b, 0) & 0xff_ffff) as f32; 3])),
        53..=54 => (2, Box::new(move |b| [half(u16_at(b, 0)); 3])),
        55..=59 => (2, Box::new(move |b| [f32::from(u16_at(b, 0)); 3])),
        60..=65 => (1, Box::new(move |b| [f32::from(b[0]); 3])),
        _ => return None,
    };
    let values: Vec<[f32; 3]> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| decode(px(x, y, n)))
        .collect();
    let grey = matches!(format, 19..=22 | 39..=47 | 53..=65);
    let finite = values.iter().flatten().copied().filter(|v| v.is_finite());
    let (low, high) = if grey {
        finite.fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(v), h.max(v)))
    } else {
        (0.0, finite.fold(0.0f32, f32::max))
    };
    let range = (high - low).max(1e-20);
    // How much of the target holds anything: a lit scene and one bright
    // lamp on black have the same highest value.
    let above = values.iter().filter(|v| v.iter().any(|c| c.is_finite() && *c > low)).count();
    let nonzero_percent = above as f32 * 100.0 / values.len().max(1) as f32;
    tracing::info!(format, low, high, nonzero_percent, "target values");
    // Small float colour targets (the 1x1 luminance and exposure targets):
    // every texel's four channels as numbers. The picture has no alpha and
    // eight bits a channel.
    if matches!(format, 1..=2 | 9..=10) && w * h <= 16 {
        for y in 0..h {
            for x in 0..w {
                let b = px(x, y, n);
                let texel: [f32; 4] = if n == 16 {
                    [0, 1, 2, 3].map(|i| f32::from_bits(u32_at(b, i)))
                } else {
                    [0, 1, 2, 3].map(|i| half(u16_at(b, i)))
                };
                tracing::info!(format, x, y, ?texel, "target texel");
            }
        }
    }
    // R32_UINT targets hold packed light (the title reads them back as
    // R9G9B9E5): as floats their low, high and share above the lowest say
    // nothing. How many texels hold any bit, and the highest channel value
    // of the packed reading.
    if format == 42 {
        let (mut set, mut packed_high) = (0usize, 0f32);
        for y in 0..h {
            for x in 0..w {
                let v = u32_at(px(x, y, 4), 0);
                set += usize::from(v != 0);
                let scale = 2f32.powi((v >> 27) as i32 - 24);
                for k in 0..3 {
                    packed_high = packed_high.max((v >> (9 * k) & 0x1ff) as f32 * scale);
                }
            }
        }
        let nonzero_bits_percent = set as f32 * 100.0 / (w * h).max(1) as f32;
        tracing::info!(format, nonzero_bits_percent, packed_high, "target values as packed light");
        // The same words as plain numbers, by class. Tables of indices and
        // masks say nothing as floats or as packed light: in the title's
        // shadow-mask table 0 is a block in full shadow, a word up to 255
        // one value for the block, above that a block of the atlas, and all
        // ones a texel never written.
        let mut classes = [0usize; 6];
        let mut highest_below_ones = 0u32;
        for y in 0..h {
            for x in 0..w {
                let v = u32_at(px(x, y, 4), 0);
                classes[match v {
                    0 => 0,
                    1..=15 => 1,
                    16..=255 => 2,
                    256..=0x00ff_ffff => 3,
                    u32::MAX => 5,
                    _ => 4,
                }] += 1;
                if v != u32::MAX {
                    highest_below_ones = highest_below_ones.max(v);
                }
            }
        }
        tracing::info!(
            format,
            width = w,
            height = h,
            zero = classes[0],
            one_to_15 = classes[1],
            to_255 = classes[2],
            to_24_bits = classes[3],
            larger = classes[4],
            all_ones = classes[5],
            highest_below_ones,
            "target values as words"
        );
    }
    // Float colours (scene light) go through a cube root: scaled linearly,
    // a night scene under one lamp of 50 units came out all black.
    let curved = matches!(format, 1..=2 | 9..=10 | 26);
    for v in values {
        let c = v.map(|c| {
            let t = ((c - low) / range).clamp(0.0, 1.0);
            ((if curved { t.cbrt() } else { t }) * 255.0) as u8
        });
        out.extend([c[0], c[1], c[2], 255]);
    }
    Some(out)
}

/// Pixels per side of the grid [`probe`] reads.
const GRID: u32 = 4;
/// Bytes between the grid's pixels in the readback buffer (placement
/// alignment).
const SLOT: u64 = 512;

/// Records copies of a grid of pixels of `texture` (8-bit color, in the
/// copy-source state) into a readback buffer, to tell black frames.
pub(crate) fn probe(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<ID3D12Resource> {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    if !matches!(d.Format.0, 27..=29 | 87 | 90 | 91) {
        return None;
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: SLOT * u64::from(GRID * GRID),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        for i in 0..GRID * GRID {
            let (x, y) = (
                (2 * (i % GRID) + 1) * d.Width as u32 / (2 * GRID),
                (2 * (i / GRID) + 1) * d.Height / (2 * GRID),
            );
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffer),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: SLOT * u64::from(i),
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: d.Format,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: 256,
                        },
                    },
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let pixel = D3D12_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + 1,
                bottom: y + 1,
                back: 1,
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&pixel));
        }
        Some(buffer)
    }
}

/// Whether every pixel [`probe`] read is (near) black.
pub(crate) fn black(buffer: &ID3D12Resource) -> bool {
    let mut data = std::ptr::null_mut();
    // SAFETY: the copies finished (every submission is waited for).
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return false;
        }
        let bytes =
            std::slice::from_raw_parts(data.cast::<u8>(), (SLOT * u64::from(GRID * GRID)) as usize);
        let level = bytes
            .chunks(SLOT as usize)
            .flat_map(|pixel| pixel[..3].iter().copied())
            .max()
            .unwrap_or(0);
        buffer.Unmap(0, None);
        let mut levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
        if levels.len() == 12 {
            levels.pop_front();
        }
        levels.push_back(level);
        level < 8
    }
}

/// The brightest probed channel of the last frames, oldest first: a fade
/// darkens over several, a glitch drops at once.
static LEVELS: std::sync::Mutex<std::collections::VecDeque<u8>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

pub(crate) fn recent_levels() -> Vec<u8> {
    let levels = LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    levels.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn material_flow_barriers_do_not_configure_a_readback() {
        use super::{ComputeTextureRead, material_flow_read};
        use std::ffi::OsStr;

        let rect = Some([572, 558, 87, 10]);
        assert_eq!(material_flow_read(Some(OsStr::new("barriers")), None), Some(ComputeTextureRead::Barriers));
        assert_eq!(material_flow_read(Some(OsStr::new("barriers")), rect), Some(ComputeTextureRead::Barriers));
        assert_eq!(material_flow_read(Some(OsStr::new("1")), rect), rect.map(ComputeTextureRead::Region));
        assert_eq!(material_flow_read(Some(OsStr::new("1")), None), None);
        assert_eq!(material_flow_read(Some(OsStr::new("0")), rect), None);
        assert_eq!(material_flow_read(None, rect), None);
    }

    #[test]
    fn material_flow_reads_the_written_view_and_its_first_consumer() {
        use super::material_flow_binding;

        let producer = "f0c91b4d2578f5bf";
        let consumer = "cb6adcc6da2613ff";
        let out = material_flow_binding(producer, true).unwrap();
        assert_eq!((out.name, out.table, out.offset, out.unordered), ("material-output", 1, 40, true));
        let input = material_flow_binding(consumer, false).unwrap();
        assert_eq!((input.name, input.table, input.offset, input.unordered), ("material-consumer", 1, 48, false));
        assert!(material_flow_binding(producer, false).is_none());
        assert!(material_flow_binding(consumer, true).is_none());
    }

    #[test]
    fn compute_texture_readback_region_bounds_the_copy_and_footprint() {
        use super::*;

        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 1280,
            Height: 720,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Format: DXGI_FORMAT_R8G8B8A8_TYPELESS,
            ..Default::default()
        };
        let (crop, source) = readback_region(desc, [572, 558, 87, 10]).unwrap();
        assert_eq!((crop.Width, crop.Height, crop.Format), (87, 10, desc.Format));
        assert_eq!(
            (source.left, source.top, source.front, source.right, source.bottom, source.back),
            (572, 558, 0, 659, 568, 1),
        );
        assert!(readback_region(desc, [1279, 719, 1, 1]).is_some());
        assert!(readback_region(desc, [1279, 719, 2, 1]).is_none());
        assert!(readback_region(desc, [1279, 719, 1, 2]).is_none());
        assert!(readback_region(desc, [usize::MAX, 0, 2, 1]).is_none());
        assert!(readback_region(desc, [0, 0, 0, 1]).is_none());
        let multisampled = D3D12_RESOURCE_DESC { SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 }, ..desc };
        assert!(readback_region(multisampled, [572, 558, 87, 10]).is_none());
    }

    #[test]
    fn compute_texture_crop_checks_the_rectangle() {
        use super::parse_compute_texture_crop;

        assert_eq!(parse_compute_texture_crop("520, 465,170,120"), Some([520, 465, 170, 120]));
        assert_eq!(parse_compute_texture_crop("0,0,1,1"), Some([0, 0, 1, 1]));
        for invalid in ["", "0,0,1", "0,0,1,1,2", "-1,0,1,1", "0,0,0,1", "0,0,1,0"] {
            assert_eq!(parse_compute_texture_crop(invalid), None, "{invalid}");
        }
        assert_eq!(parse_compute_texture_crop(&format!("{},0,1,1", usize::MAX)), None);
        assert_eq!(parse_compute_texture_crop(&format!("0,{},1,1", usize::MAX)), None);
    }

    #[test]
    fn crc_matches_the_png_check_value() {
        assert_eq!(super::crc32(b"IEND"), 0xae42_6082);
    }

    /// R16G16B16A16_UNORM is integers, not half floats; 89 is 10:10:10:2,
    /// not B8G8R8A8.
    #[test]
    fn unorm16_and_xr_bias_targets_decode_as_their_formats() {
        // Red 0x8000 (a half-float -0), green 0x4000, blue 0.
        let unorm16 = [0x00, 0x80, 0x00, 0x40, 0, 0, 0xff, 0xff];
        assert_eq!(super::to_rgba(11, 1, 1, 8, &unorm16), Some(vec![255, 127, 0, 255]));
        // Red 0x3ff, green 0x1ff, blue 0, alpha 3.
        let xr = (0x3ffu32 | 0x1ff << 10 | 3 << 30).to_le_bytes();
        assert_eq!(super::to_rgba(89, 1, 1, 4, &xr), Some(vec![255, 127, 0, 255]));
        // B8G8R8A8 still swaps to RGBA.
        assert_eq!(super::to_rgba(87, 1, 1, 4, &[1, 2, 3, 4]), Some(vec![3, 2, 1, 255]));
    }
}

#[cfg(test)]
mod material_input_tests {
    #[test]
    fn material_trace_matches_the_translated_mask_inputs() {
        assert_eq!(
            super::material_input_offsets("f0c91b4d2578f5bf"),
            Some(&[368, 432, 584, 664, 752, 872, 880, 992, 1000, 1016, 1168, 1264, 1312][..])
        );
        assert_eq!(super::material_input_offsets("cb6adcc6da2613ff"), None);
    }
}

#[cfg(test)]
mod mask_pixel_tests {
    #[test]
    fn sampled_mask_slots_are_the_rgba8_subset_of_the_translated_inputs() {
        let all = super::material_input_offsets("f0c91b4d2578f5bf").unwrap();
        assert_eq!(
            super::MASK_RGBA_INPUTS.map(|(_, offset)| offset),
            [584, 752, 872, 1000, 1168, 1264]
        );
        assert!(super::MASK_RGBA_INPUTS.iter().all(|(_, offset)| all.contains(offset)));
    }
}
