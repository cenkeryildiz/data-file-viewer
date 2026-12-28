//! Bounded raster requests through the pinned pdfcraft-render single-worker pool; a running
//! search also has a small pool of its own for page text.
//! Cancellation retires and waits for that worker before another native call proceeds.
//! Long native operators may delay retirement; this is cooperative, not a hard kill.
use dfv_pdf_protocol::errors::{
    ErrorBody, INTERNAL, INVALID_ARGUMENT, NOT_FOUND, RESOURCE_LIMIT, UNAVAILABLE, VERSION_GONE,
};
use dfv_pdf_protocol::{BinaryResult, ExecutionControl};
use pdfcraft_cos::Document;
use pdfcraft_render::{
    PageText, RenderConfig, RenderPool, RenderRequest, RenderedPage, RequestKind, Tile,
    device_pixels,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_DPI: u32 = 100;
/// 800% on a 2x display (1536). A whole page is still held to MAX_PIXELS and MAX_SIDE; past them it is drawn in tiles.
pub const MAX_DPI: u32 = 1600;
pub const MAX_PIXELS: u64 = 40_000_000;
pub const MAX_SIDE: u32 = 8192;
pub const TILE_SIDE: u32 = 1024;
pub const MAX_PNG_BYTES: usize = 64 << 20;
/// Retained encoded PNG payload only; active rasters, returned buffers and upstream
/// parser/font/image caches are outside this per-session budget.
pub const MAX_CACHE_BYTES: usize = 32 << 20;
pub const MAX_CACHE_ENTRIES: usize = 16;
/// Text workers of a running search: extraction is its slowest stage, and pages are independent.
const SEARCH_WORKERS: usize = 2;
/// Pages a search has in hand: the one it is matching and those read ahead of it.
pub const SEARCH_WINDOW: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheKey {
    page: usize,
    dpi: u32,
    tile: Option<Tile>,
    thumb: bool,
    version: String,
}

#[derive(Default)]
struct PngCache {
    entries: VecDeque<(CacheKey, Vec<u8>)>,
    bytes: usize,
    hits: u64,
    misses: u64,
}

fn copy_png(bytes: &[u8]) -> Result<Vec<u8>, ErrorBody> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(bytes.len())
        .map_err(|_| limit("The encoded raster copy could not be allocated."))?;
    copy.extend_from_slice(bytes);
    Ok(copy)
}

impl PngCache {
    fn get(&mut self, key: &CacheKey) -> Result<Option<Vec<u8>>, ErrorBody> {
        if let Some(position) = self.entries.iter().position(|(stored, _)| stored == key)
            && let Some(entry) = self.entries.remove(position)
        {
            let data = copy_png(&entry.1);
            self.entries.push_back(entry);
            self.hits = self.hits.saturating_add(1);
            return data.map(Some);
        }
        self.misses = self.misses.saturating_add(1);
        Ok(None)
    }

    fn put(&mut self, key: CacheKey, bytes: &[u8]) {
        if bytes.len() > MAX_CACHE_BYTES {
            return;
        }
        // Cache allocation is optional: inability to retain a second copy must not
        // turn an already complete, bounded image into a failed render.
        let Ok(copy) = copy_png(bytes) else { return };
        if let Some(position) = self.entries.iter().position(|(stored, _)| stored == &key)
            && let Some((_, previous)) = self.entries.remove(position)
        {
            self.bytes = self.bytes.saturating_sub(previous.len());
        }
        while self.entries.len() >= MAX_CACHE_ENTRIES
            || bytes.len() > MAX_CACHE_BYTES.saturating_sub(self.bytes)
        {
            if let Some((_, previous)) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(previous.len());
            } else {
                return;
            }
        }
        self.bytes += copy.len();
        self.entries.push_back((key, copy));
    }
}

pub fn cache_report(renderer: &Option<Renderer>) -> Value {
    let cache = renderer.as_ref().map(|owned| &owned.cache);
    serde_json::json!({
        "max_entries":MAX_CACHE_ENTRIES, "max_retained_png_bytes":MAX_CACHE_BYTES,
        "entries":cache.map_or(0, |cache| cache.entries.len()),
        "retained_png_bytes":cache.map_or(0, |cache| cache.bytes),
        "hits":cache.map_or(0, |cache| cache.hits),
        "misses":cache.map_or(0, |cache| cache.misses),
        "accounting":"encoded_png_payload_only"
    })
}

fn limit(message: &'static str) -> ErrorBody {
    ErrorBody::new(RESOURCE_LIMIT, message)
}

struct Encoded<'a> {
    bytes: Vec<u8>,
    control: Option<&'a ExecutionControl>,
}
impl Write for Encoded<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.control.is_some_and(|control| control.check().is_err()) {
            // Interrupted is retried by write_all; cancellation must be a terminal IO error.
            return Err(io::Error::other("raster encoding cancelled"));
        }
        if bytes.len() > MAX_PNG_BYTES.saturating_sub(self.bytes.len()) {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "encoded raster limit",
            ));
        }
        self.bytes
            .try_reserve_exact(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "encoded raster allocation"))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The pool of a running search and the pages it read before their turn.
struct Reader {
    pool: RenderPool,
    held: HashMap<usize, RenderedPage>,
    trace: Option<crate::glyph_repair::Ahead>,
}

/// Owns one upstream raster worker, plus a search's while it runs. No replacement worker is permitted, and retirement
/// finishes before session close/cancellation returns, so abandoned work cannot overlap
/// a later native operation. The upstream parser and image decoders are not hard-killable.
pub struct Renderer {
    pool: Option<RenderPool>,
    cache: PngCache,
    /// The same bytes in the system's renderer; `Some(None)` once it declined them.
    system: Option<Option<dfv_pdf_quartz::Document>>,
    search: Option<Reader>,
}

fn pool(document: &Document, threads: usize) -> Result<RenderPool, ErrorBody> {
    let mut pool = RenderPool::new(
        Arc::clone(document.bytes()),
        threads,
        RenderConfig {
            reject_oversize: true,
            ..RenderConfig::default()
        },
    )
    .without_replacements();
    // Protocol controls own read deadlines. Disable the pool watchdog, whose normal
    // policy can publish a timeout while a native operator is still retiring.
    pool.set_stuck_after(Duration::MAX);
    if pool.is_inline() {
        return Err(
            ErrorBody::new(UNAVAILABLE, "The raster worker could not be started.")
                .reason("render_worker_unavailable"),
        );
    }
    Ok(pool)
}

fn retire(pool: RenderPool) {
    let retired = pool.retire();
    while !retired.exited() {
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl Renderer {
    fn new(document: &Document) -> Result<Self, ErrorBody> {
        Ok(Self {
            pool: Some(pool(document, 1)?),
            cache: PngCache::default(),
            system: None,
            search: None,
        })
    }

    /// The search is over: its workers and unread pages go.
    pub fn end_search(&mut self) {
        if let Some(reader) = self.search.take() {
            retire(reader.pool);
        }
    }

    fn retire(&mut self) {
        self.end_search();
        if let Some(pool) = self.pool.take() {
            retire(pool);
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.retire();
    }
}

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    if let Some(control) = control {
        control.check()?;
    }
    Ok(())
}

fn encoding_error(control: Option<&ExecutionControl>, message: &'static str) -> ErrorBody {
    match checkpoint(control) {
        Err(error) => error,
        Ok(()) => limit(message),
    }
}

fn dpi(params: &Map<String, Value>) -> u32 {
    params
        .get("dpi")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| n.min(u64::from(MAX_DPI)) as u32)
        .unwrap_or(DEFAULT_DPI)
}

fn request(
    width: f64,
    height: f64,
    page: usize,
    params: &Map<String, Value>,
) -> Result<RenderRequest, ErrorBody> {
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || width > f64::from(f32::MAX)
        || height > f64::from(f32::MAX)
    {
        return Err(limit("The page has no finite positive displayed bounds."));
    }
    let scale = dpi(params) as f32 / 72.0;
    // The upstream helper maps a non-finite f32 product to one pixel. Reject it here,
    // before a hostile box can appear to fit the raster budget or tile coordinate API.
    let scaled_width = width * f64::from(scale);
    let scaled_height = height * f64::from(scale);
    if !scaled_width.is_finite()
        || !scaled_height.is_finite()
        || scaled_width > f64::from(u32::MAX)
        || scaled_height > f64::from(u32::MAX)
    {
        return Err(limit(
            "The scaled page exceeds the renderer coordinate range.",
        ));
    }
    let full_width = device_pixels(width as f32, scale);
    let full_height = device_pixels(height as f32, scale);
    // Tile origin arithmetic is checked before converting to the upstream u32 coordinate API.
    let tile = match params.get("tile").filter(|v| !v.is_null()) {
        None => {
            if full_width > MAX_SIDE
                || full_height > MAX_SIDE
                || u64::from(full_width) * u64::from(full_height) > MAX_PIXELS
            {
                return Err(limit(
                    "The full-page raster exceeds this build's pixel budget; request tiles.",
                ));
            }
            None
        }
        Some(value) => {
            let xy = value
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "A tile is [column, row]."))?;
            let x = xy
                .first()
                .and_then(Value::as_u64)
                .and_then(|n| n.checked_mul(u64::from(TILE_SIDE)));
            let y = xy
                .get(1)
                .and_then(Value::as_u64)
                .and_then(|n| n.checked_mul(u64::from(TILE_SIDE)));
            let (x, y) = match (x, y) {
                (Some(x), Some(y)) if x < u64::from(full_width) && y < u64::from(full_height) => {
                    (x as u32, y as u32)
                }
                _ => return Err(ErrorBody::new(NOT_FOUND, "No such tile.")),
            };
            Some(Tile {
                x,
                y,
                w: TILE_SIDE.min(full_width - x),
                h: TILE_SIDE.min(full_height - y),
            })
        }
    };
    Ok(RenderRequest {
        page,
        scale,
        tile,
        preview: false,
        ..RenderRequest::default()
    })
}

fn execute_request(
    document: &Document,
    renderer: &mut Option<Renderer>,
    request: RenderRequest,
    control: Option<&ExecutionControl>,
) -> Result<RenderedPage, ErrorBody> {
    checkpoint(control)?;
    if renderer.is_none() {
        *renderer = Some(Renderer::new(document)?);
    }
    let owned = renderer
        .as_mut()
        .ok_or_else(|| ErrorBody::new(INTERNAL, "No raster worker exists."))?;
    let pool = owned
        .pool
        .as_ref()
        .ok_or_else(|| ErrorBody::new(INTERNAL, "The raster worker was retired."))?;
    pool.set_queue(vec![request]);
    let began = std::time::Instant::now();
    let result = loop {
        if let Err(error) = checkpoint(control) {
            // set_queue cancels at upstream content-operator checkpoints. Retire/wait
            // also covers parsing and one long decode that has not reached a checkpoint.
            owned.retire();
            *renderer = None;
            return Err(error);
        }
        if let Some(result) = pool.try_recv() {
            break result;
        }
        // An eighth of the time taken so far: a short page is not held up, a long one costs no polling.
        std::thread::sleep((began.elapsed() / 8).clamp(Duration::from_micros(50), Duration::from_millis(2)));
    };
    checkpoint(control)?;
    if result.request != request {
        owned.retire();
        *renderer = None;
        return Err(
            ErrorBody::new(INTERNAL, "The native worker returned a different request.")
                .reason("render_request_mismatch"),
        );
    }
    Ok(result)
}

/// Extract through the same owned worker as raster requests; cancellation retires
/// and joins it before returning. No unbounded text-result cache is added here.
pub fn extract_text(
    document: &Document,
    renderer: &mut Option<Renderer>,
    page: usize,
    control: Option<&ExecutionControl>,
) -> Result<Arc<PageText>, ErrorBody> {
    let result = execute_request(document, renderer, text_request(page), control)?;
    page_text(result)
}

fn text_request(page: usize) -> RenderRequest {
    RenderRequest {
        page,
        kind: RequestKind::Text,
        ..RenderRequest::default()
    }
}

fn page_text(result: RenderedPage) -> Result<Arc<PageText>, ErrorBody> {
    if result.error.is_some() || !result.warnings.is_empty() {
        return Err(ErrorBody::new(
            INTERNAL,
            "The native renderer could not extract complete page text.",
        )
        .reason("text_extraction_failed"));
    }
    result.text.ok_or_else(|| {
        ErrorBody::new(INTERNAL, "The native renderer returned no text layer.")
            .reason("text_extraction_failed")
    })
}

/// The text of `pages[0]` for a search; the later pages are read meanwhile and held until a call
/// asks for them first.
pub fn search_text(
    document: &Document,
    renderer: &mut Option<Renderer>,
    pages: &[usize],
    control: Option<&ExecutionControl>,
) -> Result<Arc<PageText>, ErrorBody> {
    checkpoint(control)?;
    let owned = match renderer {
        Some(owned) => owned,
        None => renderer.insert(Renderer::new(document)?),
    };
    let reader = match &mut owned.search {
        Some(reader) => reader,
        none => none.insert(Reader {
            pool: pool(document, SEARCH_WORKERS)?,
            held: HashMap::new(),
            trace: None,
        }),
    };
    let Some(&wanted) = pages.first() else {
        return Err(ErrorBody::new(INTERNAL, "No page to read."));
    };
    reader.held.retain(|page, _| pages.contains(page));
    reader.pool.set_queue(
        pages
            .iter()
            .filter(|page| !reader.held.contains_key(page))
            .map(|&page| text_request(page))
            .collect(),
    );
    let began = std::time::Instant::now();
    let result = loop {
        // Every request preempts the step, so the workers carry on: they only read the opened bytes,
        // and the resumed step finds their pages. A search that ended is retired by the session.
        checkpoint(control)?;
        if let Some(result) = reader.held.remove(&wanted) {
            break result;
        }
        if let Some(result) = reader.pool.try_recv() {
            reader.held.insert(result.request.page, result);
        } else {
            std::thread::sleep((began.elapsed() / 8).clamp(Duration::from_micros(50), Duration::from_millis(2)));
        }
    };
    checkpoint(control)?;
    page_text(result)
}

/// Where a running search keeps the glyph trace it has begun ahead; it ends with the workers.
pub fn search_trace(renderer: &mut Option<Renderer>) -> Option<&mut Option<crate::glyph_repair::Ahead>> {
    renderer.as_mut()?.search.as_mut().map(|reader| &mut reader.trace)
}

/// The page as the system's own viewer draws it, or `None` to use the pinned renderer.
/// For the screen only: edit proofs must keep comparing the pinned renderer with itself.
fn system_pixels(
    system: Option<&dfv_pdf_quartz::Document>,
    page: usize,
    scale: f64,
    size: (f64, f64),
    tile: Option<Tile>,
) -> Option<(u32, u32, Vec<u8>)> {
    let (x, y, w, h) = match tile {
        Some(t) => (t.x, t.y, t.w, t.h),
        None => (
            0,
            0,
            device_pixels(size.0 as f32, scale as f32),
            device_pixels(size.1 as f32, scale as f32),
        ),
    };
    let area = dfv_pdf_quartz::Area { x, y, w, h };
    Some((w, h, system?.draw(page, scale, size, area)?))
}

/// What the user sees: the system's renderer where there is one.
pub fn draw_screen(
    document: &Document,
    renderer: &mut Option<Renderer>,
    page: usize,
    size: (f64, f64),
    params: &Map<String, Value>,
    version: &str,
    control: Option<&ExecutionControl>,
) -> Result<BinaryResult, ErrorBody> {
    draw_with(
        document, renderer, page, size, params, version, control, true,
    )
}

/// The pinned renderer's page, for proofs.
/// The pixels of a whole page at 72 dpi, drawn by a worker of its own, for checks that compare drawings.
pub fn pixels(document: &Document, page: usize, size: (f64, f64)) -> Result<(u32, u32, Vec<u8>), ErrorBody> {
    let request = request(size.0, size.1, page, &Map::from_iter([("dpi".into(), 72.into())]))?;
    let raster = execute_request(document, &mut None, request, None)?;
    if raster.error.is_some() || !raster.warnings.is_empty() {
        return Err(incomplete());
    }
    let expected = u64::from(raster.width) * u64::from(raster.height) * 4;
    if expected == 0 || expected > MAX_PIXELS * 4 || expected != raster.rgba.len() as u64 {
        return Err(limit("The renderer returned invalid or oversized raster dimensions."));
    }
    Ok((raster.width, raster.height, raster.rgba.to_vec()))
}
fn incomplete() -> ErrorBody {
    ErrorBody::new(INTERNAL, "The native renderer could not produce a complete page image.").reason("render_failed")
}

#[cfg(test)]
pub fn draw(
    document: &Document,
    renderer: &mut Option<Renderer>,
    page: usize,
    size: (f64, f64),
    params: &Map<String, Value>,
    version: &str,
    control: Option<&ExecutionControl>,
) -> Result<BinaryResult, ErrorBody> {
    draw_with(
        document, renderer, page, size, params, version, control, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_with(
    document: &Document,
    renderer: &mut Option<Renderer>,
    page: usize,
    size: (f64, f64),
    params: &Map<String, Value>,
    version: &str,
    control: Option<&ExecutionControl>,
    screen: bool,
) -> Result<BinaryResult, ErrorBody> {
    checkpoint(control)?;
    if params
        .get("version")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty() && v != version)
    {
        return Err(ErrorBody::new(
            VERSION_GONE,
            "The page's appearance version is no longer current.",
        ));
    }
    let request = request(size.0, size.1, page, params)?;
    let key = CacheKey {
        page,
        dpi: dpi(params),
        tile: request.tile,
        thumb: params
            .get("thumb")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        version: version.into(),
    };
    if let Some(owned) = renderer.as_mut()
        && let Some(data) = owned.cache.get(&key)?
    {
        checkpoint(control)?;
        return Ok(BinaryResult {
            data,
            mime: "image/png".into(),
            version: Some(version.into()),
        });
    }
    let was_uninitialized = renderer.is_none();
    if was_uninitialized {
        *renderer = Some(Renderer::new(document)?);
    }
    let shown = match renderer.as_mut().filter(|_| screen) {
        Some(owned) => {
            let system = owned
                .system
                .get_or_insert_with(|| dfv_pdf_quartz::Document::open(document.bytes()));
            system_pixels(
                system.as_ref(),
                page,
                f64::from(dpi(params)) / 72.0,
                size,
                request.tile,
            )
        }
        None => None,
    };
    let (width, height, rgba): (u32, u32, Box<dyn AsRef<[u8]>>) = match shown {
        Some((width, height, rgba)) => (width, height, Box::new(rgba)),
        None => {
            let raster = execute_request(document, renderer, request, control)?;
            if raster.error.is_some() || !raster.warnings.is_empty() {
                return Err(incomplete());
            }
            (raster.width, raster.height, Box::new(raster.rgba))
        }
    };
    checkpoint(control)?;
    if was_uninitialized && let Some(owned) = renderer.as_mut() {
        owned.cache.misses = owned.cache.misses.saturating_add(1);
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| limit("The raster dimensions overflow."))?;
    if pixels == 0
        || pixels > MAX_PIXELS
        || width > MAX_SIDE
        || height > MAX_SIDE
        || usize::try_from(pixels).ok().and_then(|n| n.checked_mul(4))
            != Some((*rgba).as_ref().len())
    {
        return Err(limit(
            "The renderer returned invalid or oversized raster dimensions.",
        ));
    }
    let mut encoded = Encoded {
        bytes: Vec::new(),
        control,
    };
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast); // shown once: packing it tighter took ten times the drawing
        let mut writer = encoder.write_header().map_err(|_| {
            encoding_error(
                control,
                "The PNG header could not be encoded within the output budget.",
            )
        })?;
        writer.write_image_data((*rgba).as_ref()).map_err(|_| {
            encoding_error(
                control,
                "The PNG could not be encoded within the output budget.",
            )
        })?;
        writer.finish().map_err(|_| {
            encoding_error(
                control,
                "The PNG could not be finished within the output budget.",
            )
        })?;
    }
    // Encoding has consumed the raster; release its potentially much larger RGBA
    // storage before allocating the optional retained PNG copy.
    drop(rgba);
    checkpoint(control)?;
    if let Some(owned) = renderer.as_mut() {
        owned.cache.put(key, &encoded.bytes);
    }
    // A cancellation racing with cache allocation cannot return a successful read.
    if let Err(error) = checkpoint(control) {
        if let Some(owned) = renderer.as_mut() {
            owned.cache = PngCache::default();
        }
        return Err(error);
    }
    Ok(BinaryResult {
        data: encoded.bytes,
        mime: "image/png".into(),
        version: Some(version.into()),
    })
}

/// Draw only the displayed edit region, as sharp as the page beside it, keeping prepared preview rasters bounded.
pub fn preparation_preview(
    document: &Document,
    page: usize,
    rect: [f64; 4],
    requested_dpi: u64,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    // A photograph can be too many bytes at the higher resolution; it is then drawn within the smaller bounds.
    if requested_dpi > 600 {
        match preview_within(document, page, rect, requested_dpi.min(u64::from(MAX_DPI)), 16_000_000, control) {
            Err(error) if error.code == RESOURCE_LIMIT => {}
            done => return done,
        }
    }
    preview_within(document, page, rect, requested_dpi.min(600), 4_000_000, control)
}

fn preview_within(
    document: &Document,
    page: usize,
    mut rect: [f64; 4],
    requested_dpi: u64,
    max_pixels: u64,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    use base64::Engine as _;
    let pages = pdfcraft_model::pages(document);
    let p = pages
        .get(page)
        .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
    let (pw, ph) = p.display_size(document);
    rect[0] = rect[0].clamp(0., pw);
    rect[2] = rect[2].clamp(0., pw);
    rect[1] = rect[1].clamp(0., ph);
    rect[3] = rect[3].clamp(0., ph);
    if !rect.iter().all(|n| n.is_finite()) || rect[2] <= rect[0] || rect[3] <= rect[1] {
        return Err(limit("The prepared preview has no finite region."));
    }
    let mut dpi = requested_dpi.max(18) as u32;
    let (scale, x, y, w, h) = loop {
        let scale = dpi as f64 / 72.;
        let x = (rect[0] * scale).floor() as u32;
        let y = (rect[1] * scale).floor() as u32;
        let w = ((rect[2] * scale).ceil() as u32).saturating_sub(x);
        let h = ((rect[3] * scale).ceil() as u32).saturating_sub(y);
        if w > 0
            && h > 0
            && w <= MAX_SIDE
            && h <= MAX_SIDE
            && u64::from(w) * u64::from(h) <= max_pixels
        {
            break (scale, x, y, w, h);
        }
        if dpi <= 18 {
            return Err(limit("The prepared preview exceeds its pixel limit."));
        }
        dpi = ((dpi as f64 * 0.95) as u32).max(18);
    };
    let tile = Tile { x, y, w, h };
    let system = dfv_pdf_quartz::Document::open(document.bytes());
    let rgba: Box<dyn AsRef<[u8]>> =
        match system_pixels(system.as_ref(), page, scale, (pw, ph), Some(tile)) {
            Some((_, _, rgba)) => Box::new(rgba),
            None => {
                let raster = execute_request(
                    document,
                    &mut None,
                    RenderRequest {
                        page,
                        scale: scale as f32,
                        tile: Some(tile),
                        preview: false,
                        ..Default::default()
                    },
                    control,
                )?;
                if raster.error.is_some()
                    || !raster.warnings.is_empty()
                    || raster.width != w
                    || raster.height != h
                    || raster.rgba.len() != w as usize * h as usize * 4
                {
                    return Err(ErrorBody::new(
                        INTERNAL,
                        "The prepared preview could not be drawn completely.",
                    )
                    .reason("preview_failed"));
                }
                Box::new(raster.rgba)
            }
        };
    checkpoint(control)?;
    let mut encoded = Encoded {
        bytes: Vec::new(),
        control,
    };
    {
        let mut encoder = png::Encoder::new(&mut encoded, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast); // shown once: packing it tighter took ten times the drawing
        let mut writer = encoder
            .write_header()
            .map_err(|_| encoding_error(control, "The preview PNG header could not be encoded."))?;
        writer
            .write_image_data((*rgba).as_ref())
            .map_err(|_| encoding_error(control, "The preview PNG exceeded its output budget."))?;
        writer
            .finish()
            .map_err(|_| encoding_error(control, "The preview PNG could not be finished."))?;
    }
    checkpoint(control)?;
    if encoded.bytes.len() > crate::preparation::MAX_BYTES / 2 {
        return Err(limit("The prepared PNG exceeds its byte limit."));
    }
    Ok(
        serde_json::json!({"box":[x as f64/scale,y as f64/scale,(x+w) as f64/scale,(y+h) as f64/scale],"dpi":dpi,"width":w,"height":h,"png":base64::engine::general_purpose::STANDARD.encode(encoded.bytes)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Bounding box of the dark pixels, and how many there are.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn dark(png: &[u8]) -> ([i64; 4], usize, (u32, u32)) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        let (mut found, mut count) = ([i64::MAX, i64::MAX, -1, -1], 0);
        for (i, p) in data.chunks_exact(4).enumerate().filter(|(_, p)| p[0] < 128) {
            assert_eq!(p[3], 255);
            let (x, y) = (i as i64 % i64::from(info.width), i as i64 / i64::from(info.width));
            found = [found[0].min(x), found[1].min(y), found[2].max(x), found[3].max(y)];
            count += 1;
        }
        (found, count, (info.width, info.height))
    }

    /// Highlights, selections and edit boxes lie over the page picture, so the system's
    /// picture must put everything where the pinned renderer does.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn the_screen_page_lines_up_with_the_pinned_renderer() {
        for (page, tile) in [
            ("/MediaBox [0 0 300.5 200.3]", json!(null)),
            ("/MediaBox [0 0 300 200] /CropBox [20.4 30.2 260 190.7]", json!(null)),
            ("/MediaBox [0 0 300 200] /CropBox [20 30 260 190] /Rotate 90", json!(null)),
            ("/MediaBox [-40 -30 300 200] /Rotate 180", json!(null)),
            ("/MediaBox [0 0 900 800]", json!([0, 1])),
            ("/MediaBox [0 0 300 200] /UserUnit 2", json!(null)),
        ] {
            let body = "0 g 60 50 90 40 re f";
            let mut pdf = String::from("%PDF-1.7\n");
            let mut at = Vec::new();
            for object in [
                "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
                format!("<< /Type /Page /Parent 2 0 R {page} /Contents 4 0 R /Resources << >> >>"),
                format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()),
            ] {
                at.push(pdf.len());
                pdf += &format!("{} 0 obj\n{object}\nendobj\n", at.len());
            }
            let table = pdf.len();
            pdf += "xref\n0 5\n0000000000 65535 f \n";
            for offset in at {
                pdf += &format!("{offset:010} 00000 n \n");
            }
            pdf += &format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n");
            let document = Document::open(Arc::new(pdf.into_bytes())).unwrap();
            let size = pdfcraft_model::pages(&document)[0].display_size(&document);
            let params = json!({"dpi": 192, "tile": tile});
            let params = params.as_object().unwrap();
            let pinned = draw(&document, &mut None, 0, size, params, "v", None).unwrap();
            let screen = draw_screen(&document, &mut None, 0, size, params, "v", None).unwrap();
            let (a, b) = (dark(&pinned.data), dark(&screen.data));
            assert_eq!(a.2, b.2, "{page}");
            assert!(a.1 > 1000, "{page}: nothing drawn");
            for (p, q) in a.0.iter().zip(b.0) {
                assert!((p - q).abs() <= 1, "{page}: {:?} against {:?}", a.0, b.0);
            }
        }
        assert!(dfv_pdf_quartz::Document::open(b"not a pdf").is_none());
    }

    fn key(page: usize) -> CacheKey {
        CacheKey {
            page,
            dpi: 100,
            tile: None,
            thumb: false,
            version: "look-0".into(),
        }
    }

    #[test]
    fn cache_evicts_least_recently_used_and_separates_roles_and_versions() {
        let mut cache = PngCache::default();
        for page in 0..MAX_CACHE_ENTRIES {
            cache.put(key(page), &[page as u8]);
        }
        assert_eq!(cache.get(&key(0)).unwrap(), Some(vec![0]));
        cache.put(key(MAX_CACHE_ENTRIES), &[99]);
        assert_eq!(cache.get(&key(1)).unwrap(), None);
        assert_eq!(cache.get(&key(0)).unwrap(), Some(vec![0]));
        for changed in [
            CacheKey { dpi: 101, ..key(0) },
            CacheKey {
                thumb: true,
                ..key(0)
            },
            CacheKey {
                tile: Some(Tile {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 10,
                }),
                ..key(0)
            },
            CacheKey {
                version: "look-1".into(),
                ..key(0)
            },
        ] {
            assert_eq!(cache.get(&changed).unwrap(), None);
        }
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
        assert_eq!(cache.bytes, MAX_CACHE_ENTRIES);
    }

    #[test]
    fn cache_byte_limit_evicts_and_oversized_png_is_never_retained() {
        let mut cache = PngCache::default();
        let data = vec![0; MAX_CACHE_BYTES / 2 + 1];
        cache.put(key(0), &data);
        cache.put(key(1), &data);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, data.len());
        assert_eq!(cache.get(&key(0)).unwrap(), None);
        drop(data);
        let oversized = vec![0; MAX_CACHE_BYTES + 1];
        cache.put(key(2), &oversized);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.get(&key(2)).unwrap(), None);
        assert!(cache.bytes <= MAX_CACHE_BYTES);
    }

    #[test]
    fn request_limits_are_checked_before_renderer_allocation() {
        assert!(request(f64::INFINITY, 1.0, 0, &Map::new()).is_err());
        assert!(request(1.0, 0.0, 0, &Map::new()).is_err());
        assert!(request(1.0e38, 1.0e38, 0, &Map::new()).is_err());
        let params = json!({"dpi":600}).as_object().unwrap().clone();
        assert_eq!(
            request(10000.0, 10000.0, 0, &params).unwrap_err().code,
            RESOURCE_LIMIT
        );
    }
    #[test]
    fn tiles_are_display_pixel_regions_and_edge_clipped() {
        let params = json!({"dpi":72,"tile":[1,0]}).as_object().unwrap().clone();
        let tile = request(1100.0, 900.0, 0, &params).unwrap().tile.unwrap();
        assert_eq!((tile.x, tile.y, tile.w, tile.h), (1024, 0, 76, 900));
        let outside = json!({"tile":[u64::MAX,0]}).as_object().unwrap().clone();
        assert_eq!(
            request(1100.0, 900.0, 0, &outside).unwrap_err().code,
            NOT_FOUND
        );
    }
    #[test]
    fn dpi_defaults_and_clamps_follow_view_policy() {
        assert_eq!(dpi(&Map::new()), 100);
        assert_eq!(dpi(json!({"dpi":-1}).as_object().unwrap()), 100);
        assert_eq!(dpi(json!({"dpi":u64::MAX}).as_object().unwrap()), 1600);
    }
}
