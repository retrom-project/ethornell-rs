use ethornell_app::host_runtime::{HostConfig, HostRuntime};
use ethornell_app::hosted_files::{self, ResourceFiles, UserStore};
use ethornell_archive::ArchiveSource;
use ethornell_core::clock::{self, WallTime};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;
use wasm_bindgen::prelude::*;

// Provided by worker.js on the worker's global scope.
#[wasm_bindgen]
extern "C" {
    /// Reads `out.len()` bytes of file `id` at `offset`; returns the count.
    #[wasm_bindgen(catch, js_name = ethornellReadAt)]
    fn js_read_at(id: u32, offset: f64, out: &mut [u8]) -> Result<u32, JsValue>;
    /// Stores a user-data file (a save) for this game.
    #[wasm_bindgen(js_name = ethornellSaveUserFile)]
    fn js_save_user_file(path: &str, bytes: &[u8]);
    #[wasm_bindgen(js_name = ethornellRemoveUserFile)]
    fn js_remove_user_file(path: &str);
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(message: &str);
}

fn js_error(error: JsValue) -> io::Error {
    io::Error::other(
        error
            .as_string()
            .or_else(|| js_sys::Error::from(error).message().as_string())
            .unwrap_or_else(|| "JavaScript error".into()),
    )
}

/// One picked file, read in place through the worker's `File` table.
#[derive(Debug)]
struct JsFile {
    id: u32,
    len: u64,
    position: u64,
}

// Keep each host read safely below retrom-runtime's 16 MiB Content I/O read cap.
// `std::io::Read::read_exact` loops over partial reads automatically.
const MAX_JS_READ_BYTES: usize = 8 * 1024 * 1024;

impl Read for JsFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = (out.len() as u64)
            .min(self.len.saturating_sub(self.position))
            .min(MAX_JS_READ_BYTES as u64) as usize;
        if count == 0 {
            return Ok(0);
        }
        let read =
            js_read_at(self.id, self.position as f64, &mut out[..count]).map_err(js_error)?;
        self.position += u64::from(read);
        Ok(read as usize)
    }
}

impl Seek for JsFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
        Ok(self.position)
    }
}

impl ArchiveSource for JsFile {
    fn byte_len(&mut self) -> io::Result<u64> {
        Ok(self.len)
    }
}

struct PickedFolder {
    files: Vec<(String, u64, u32)>,
}

impl ResourceFiles for PickedFolder {
    fn list(&self) -> Vec<(String, u64)> {
        self.files
            .iter()
            .map(|(path, len, _)| (path.clone(), *len))
            .collect()
    }

    fn open(&self, path: &str) -> io::Result<Box<dyn ArchiveSource>> {
        let (_, len, id) = self
            .files
            .iter()
            .find(|(candidate, _, _)| candidate == path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        Ok(Box::new(JsFile {
            id: *id,
            len: *len,
            position: 0,
        }))
    }
}

struct PageStorage;

impl UserStore for PageStorage {
    fn persist(&self, path: &str, bytes: Option<&[u8]>) {
        match bytes {
            Some(bytes) => js_save_user_file(path, bytes),
            None => js_remove_user_file(path),
        }
    }
}

fn browser_clock() -> WallTime {
    let date = js_sys::Date::new_0();
    WallTime {
        since_epoch: Duration::from_secs_f64(date.get_time().max(0.0) / 1000.0),
        // getTimezoneOffset is UTC minus local, in minutes.
        utc_offset_minutes: -(date.get_timezone_offset() as i32),
    }
}

fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            console_error(&format!("ethornell panic: {info}"))
        }));
    });
}

/// The game text font (plus optional bundled CJK fallback), handed to `createRenderer`.
#[wasm_bindgen]
pub struct WebFont {
    primary: ab_glyph::FontArc,
    fallback: Option<ab_glyph::FontArc>,
}

/// A renderer on the page's canvas, ready for `WebEngine::attach`.
#[wasm_bindgen]
pub struct WebRenderer {
    renderer: ethornell_render::Renderer<'static>,
    width: u32,
    height: u32,
}

/// Creates the renderer for a transferred canvas (WebGPU, else WebGL2).
#[wasm_bindgen(js_name = createRenderer)]
pub async fn create_renderer(
    canvas: web_sys::OffscreenCanvas,
    width: u32,
    height: u32,
    font: WebFont,
) -> Result<WebRenderer, JsValue> {
    let mut renderer = ethornell_render::Renderer::new_web(canvas, width, height, font.primary)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    if let Some(fallback) = font.fallback {
        renderer.set_fallback_font(Some(fallback));
    }
    Ok(WebRenderer {
        renderer,
        width,
        height,
    })
}

/// The AudioContext's rate; call before creating the engine.
#[wasm_bindgen(js_name = setAudioSampleRate)]
pub fn set_audio_sample_rate(rate: u32) {
    ethornell_audio::pump::set_sample_rate(rate);
}

/// Renders interleaved stereo frames for the page's AudioWorklet.
#[wasm_bindgen(js_name = renderAudio)]
pub fn render_audio(out: &mut [f32]) {
    ethornell_audio::pump::render(out);
}

/// One host event, as `HostRuntime::poll_event` reports it.
#[wasm_bindgen(getter_with_clone)]
pub struct WebEvent {
    pub kind: u32,
    /// Request ids stay below 2^53, so a JS number holds them exactly.
    #[wasm_bindgen(js_name = requestId)]
    pub request_id: f64,
    pub code: i32,
    pub text: String,
}

/// A running game. Every call must come from the worker that created it.
#[wasm_bindgen]
pub struct WebEngine {
    host: HostRuntime,
    generation: u64,
}

fn message(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}

fn is_js_array_buffer(value: &JsValue) -> bool {
    if value.is_instance_of::<js_sys::ArrayBuffer>() {
        return true;
    }
    if !value.is_object() {
        return false;
    }
    let obj = js_sys::Object::new();
    let Ok(to_string_val) = js_sys::Reflect::get(&obj, &JsValue::from_str("toString")) else {
        return false;
    };
    let Ok(to_string_fn) = to_string_val.dyn_into::<js_sys::Function>() else {
        return false;
    };
    to_string_fn
        .call0(value)
        .ok()
        .and_then(|tag| tag.as_string())
        .is_some_and(|tag| tag == "[object ArrayBuffer]")
}

fn parse_js_text_hook(text_hook: &JsValue) -> Result<Option<Vec<u8>>, JsValue> {
    if text_hook.is_undefined() || text_hook.is_null() {
        return Ok(None);
    }
    if js_sys::ArrayBuffer::is_view(text_hook) {
        let buffer = js_sys::Reflect::get(text_hook, &JsValue::from_str("buffer"))
            .map_err(|_| JsValue::from_str("RTXTTHK1 failed to read ArrayBufferView.buffer"))?;
        let byte_offset_f64 = js_sys::Reflect::get(text_hook, &JsValue::from_str("byteOffset"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f64)
            .ok_or_else(|| JsValue::from_str("RTXTTHK1 invalid ArrayBufferView byteOffset"))?;
        let byte_length_f64 = js_sys::Reflect::get(text_hook, &JsValue::from_str("byteLength"))
            .ok()
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f64)
            .ok_or_else(|| JsValue::from_str("RTXTTHK1 invalid ArrayBufferView byteLength"))?;
        let view = js_sys::Uint8Array::new_with_byte_offset_and_length(
            &buffer,
            byte_offset_f64 as u32,
            byte_length_f64 as u32,
        );
        // Preserve empty buffers as Some(vec![]) so TextHook::parse fails fast
        // with "RTXTTHK1 payload size 0 is out of bounds" instead of silently ignoring.
        return Ok(Some(view.to_vec()));
    }
    if is_js_array_buffer(text_hook) {
        let bytes = js_sys::Uint8Array::new(text_hook).to_vec();
        return Ok(Some(bytes));
    }
    Err(JsValue::from_str(
        "RTXTTHK1 textHook must be a Uint8Array, ArrayBufferView, or ArrayBuffer",
    ))
}

#[wasm_bindgen]
impl WebEngine {
    /// `files`: `[path, size]` pairs of the picked folder, in the order of
    /// worker.js's `File` table (an entry's index is its id). `user_files`:
    /// `[path, Uint8Array]` pairs restored from the page's storage.
    #[wasm_bindgen(constructor)]
    pub fn new(
        files: js_sys::Array,
        user_files: js_sys::Array,
        font: Vec<u8>,
        text_encoding: JsValue,
        silent: bool,
        overlay_roots: JsValue,
        overlay_font: JsValue,
        text_hook: JsValue,
    ) -> Result<WebEngine, JsValue> {
        install_panic_hook();
        clock::install(browser_clock);
        let parsed_encoding = if let Some(label) = text_encoding.as_string() {
            label
                .parse::<ethornell_app::TextEncoding>()
                .unwrap_or(ethornell_app::TextEncoding::Auto)
        } else if let Some(gbk) = text_encoding.as_bool() {
            if gbk {
                ethornell_app::TextEncoding::Gbk
            } else {
                ethornell_app::TextEncoding::Auto
            }
        } else {
            ethornell_app::TextEncoding::Auto
        };
        let parsed_overlay_roots: Vec<String> = if overlay_roots.is_undefined() || overlay_roots.is_null() {
            Vec::new()
        } else if js_sys::Array::is_array(&overlay_roots) {
            js_sys::Array::from(&overlay_roots)
                .iter()
                .map(|entry| {
                    entry
                        .as_string()
                        .ok_or_else(|| JsValue::from_str("overlayRoots entries must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            return Err(JsValue::from_str("overlayRoots must be an array of strings"));
        };
        let parsed_overlay_font: Option<Vec<u8>> = if overlay_font.is_undefined() || overlay_font.is_null() {
            None
        } else {
            let bytes = js_sys::Uint8Array::new(&overlay_font).to_vec();
            (!bytes.is_empty()).then_some(bytes)
        };
        let parsed_text_hook = parse_js_text_hook(&text_hook)?;
        let files = files
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let entry = js_sys::Array::from(&entry);
                Some((
                    entry.get(0).as_string()?,
                    entry.get(1).as_f64()? as u64,
                    index as u32,
                ))
            })
            .collect();
        let user_files = user_files
            .iter()
            .filter_map(|entry| {
                let entry = js_sys::Array::from(&entry);
                let bytes = js_sys::Uint8Array::new(&entry.get(1)).to_vec();
                Some((entry.get(0).as_string()?, bytes))
            })
            .collect();
        hosted_files::install(
            Arc::new(PickedFolder { files }),
            Arc::new(PageStorage),
            user_files,
        );
        let host = HostRuntime::create(HostConfig {
            resource_root: "/game".into(),
            user_root: "/user".into(),
            font_path: None,
            font_data: Some(font),
            overlay_font_data: parsed_overlay_font,
            overlay_roots: parsed_overlay_roots,
            text_hook: parsed_text_hook,
            font_face_index: 0,
            gbk: parsed_encoding == ethornell_app::TextEncoding::Gbk,
            text_encoding: Some(parsed_encoding),
            backend: 0,
            strict: false,
            trace: false,
            silent,
        })
        .map_err(message)?;
        Ok(Self {
            host,
            generation: 0,
        })
    }

    pub fn width(&self) -> u32 {
        self.host.screen_dimensions().0
    }

    pub fn height(&self) -> u32 {
        self.host.screen_dimensions().1
    }

    pub fn frames(&self) -> f64 {
        self.host.engine_frames() as f64
    }

    pub fn font(&self) -> WebFont {
        WebFont {
            primary: self.host.font(),
            fallback: self.host.fallback_font(),
        }
    }

    /// Draws on `renderer` from now on (replacing any previous canvas).
    pub fn attach(&mut self, renderer: WebRenderer) -> Result<(), JsValue> {
        self.generation += 1;
        let generation = self.generation;
        self.host
            .scope(|host| {
                host.attach_renderer(
                    renderer.renderer,
                    renderer.width,
                    renderer.height,
                    generation,
                )
            })
            .map_err(message)
    }

    /// The canvas backing store is now `width` x `height` pixels.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), JsValue> {
        self.host
            .scope(|host| host.resize_surface(width, height))
            .map_err(message)
    }

    pub fn detach(&mut self) -> Result<(), JsValue> {
        let generation = self.generation;
        self.host
            .scope(|host| host.detach_surface(generation))
            .map_err(message)
    }

    /// `now_ms`: a monotonic clock (`performance.now()`).
    pub fn step(&mut self, now_ms: f64) -> Result<(), JsValue> {
        let now = (now_ms.max(0.0) * 1_000_000.0) as u64;
        self.host.scope(|host| host.step(now)).map_err(message)
    }

    /// The mobile ABI's input kinds; `x`/`y` in canvas pixels.
    pub fn input(
        &mut self,
        kind: u32,
        x: f32,
        y: f32,
        code: i32,
        value: f32,
    ) -> Result<(), JsValue> {
        self.host
            .scope(|host| host.input(kind, x, y, code, value))
            .map_err(message)
    }

    /// Bit 0: page hidden; bit 1: a dialog is open.
    pub fn pause(&mut self, mask: u32) -> Result<(), JsValue> {
        self.host.scope(|host| host.pause(mask)).map_err(message)
    }

    #[wasm_bindgen(js_name = requestClose)]
    pub fn request_close(&mut self) -> Result<(), JsValue> {
        self.host
            .scope(|host| host.request_close())
            .map_err(message)
    }

    #[wasm_bindgen(js_name = pollEvent)]
    pub fn poll_event(&mut self) -> Option<WebEvent> {
        self.host.poll_event().map(|event| WebEvent {
            kind: event.kind,
            request_id: event.request_id as f64,
            code: event.code,
            text: event.text,
        })
    }

    /// One line of engine state, for the console.
    pub fn diagnostics(&self) -> String {
        self.host.diagnostics()
    }

    /// The JSON payload of a kind-5 dialog event.
    #[wasm_bindgen(js_name = requestPayload)]
    pub fn request_payload(&self, id: f64) -> Option<String> {
        self.host.request_payload(id as u64)
    }

    #[wasm_bindgen(js_name = completeRequest)]
    pub fn complete_request(&mut self, id: f64, result: i32) -> Result<(), JsValue> {
        self.host
            .scope(|host| host.complete_request(id as u64, result))
            .map_err(message)
    }

    #[wasm_bindgen(js_name = completeDialog)]
    pub fn complete_dialog(&mut self, id: f64, response: &str) -> Result<(), JsValue> {
        self.host
            .scope(|host| host.complete_dialog(id as u64, response))
            .map_err(message)
    }
}
