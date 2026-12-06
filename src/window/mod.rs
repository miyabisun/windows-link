//! Inspecting a running program's main window (geometry, focus, Z-order occlusion)
//! and capturing its client area on demand for the HTTP API and MCP tools.
//!
//! Coordinates match [`crate::mouse`]: `client_rect` is the physical-pixel rectangle
//! of the window's client area (`GetClientRect` + `ClientToScreen` under Per-Monitor
//! DPI Awareness V2), and screenshots are cropped to that exact client area so
//! normalized coordinates `(0..1, 0..1)` map straight to `mouse_click` / `mouse_drag`
//! / `mouse_wheel`.

#[cfg(windows)]
pub mod windows;

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use image::{
    ExtendedColorType, ImageFormat as ImgFormat, RgbImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeStruct};
use serde_json::Value;

/// Minimum and maximum allowed `max_width` resize values for `window_screenshot`.
pub const MIN_RESIZE_WIDTH: u32 = 64;
pub const MAX_RESIZE_WIDTH: u32 = 7680;
/// JPEG encoding quality used when `format` is `"jpeg"`.
const JPEG_QUALITY: u8 = 85;

/// A physical-pixel rectangle on the virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// The positive-area intersection of two rectangles, or `None` when they are
    /// disjoint, touch only along an edge, or either rectangle has non-positive size.
    pub fn intersect(self, other: Self) -> Option<Self> {
        if self.width <= 0 || self.height <= 0 || other.width <= 0 || other.height <= 0 {
            return None;
        }
        let self_right = i64::from(self.x) + i64::from(self.width);
        let self_bottom = i64::from(self.y) + i64::from(self.height);
        let other_right = i64::from(other.x) + i64::from(other.width);
        let other_bottom = i64::from(other.y) + i64::from(other.height);

        let left = i64::from(self.x).max(i64::from(other.x));
        let top = i64::from(self.y).max(i64::from(other.y));
        let right = self_right.min(other_right);
        let bottom = self_bottom.min(other_bottom);

        let width = right - left;
        let height = bottom - top;
        if width <= 0 || height <= 0 {
            return None;
        }
        Some(Self {
            x: i32::try_from(left).ok()?,
            y: i32::try_from(top).ok()?,
            width: i32::try_from(width).ok()?,
            height: i32::try_from(height).ok()?,
        })
    }
}

/// Visibility state of a top-level window above the target window in Z-order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateVisibility {
    /// Visible, non-minimized, non-cloaked window that blocks pixels and pointer hits.
    Opaque,
    /// Window does not have `WS_VISIBLE`.
    Hidden,
    /// Minimized (`IsIconic`).
    Minimized,
    /// Cloaked by DWM (for example UWP apps or windows on another virtual desktop).
    Cloaked,
    /// Layered click-through or fully transparent overlay window.
    ClickThrough,
}

/// A top-level window observed in Z-order for occlusion testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCandidate {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub process: String,
    pub rect: Rect,
    pub visibility: CandidateVisibility,
}

/// A visible top-level window positioned above the target window in Z-order that
/// overlaps the target's client area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccludingWindow {
    pub title: String,
    pub process: String,
    pub pid: u32,
    pub rect: Rect,
    pub overlap_rect: Rect,
}

/// Details of a found main window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowDetails {
    pub title: String,
    pub pid: u32,
    pub visible: bool,
    pub minimized: bool,
    pub in_front: bool,
    pub client_rect: Option<Rect>,
    pub occluding_windows: Vec<OccludingWindow>,
}

/// Observed state of a target program's main window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub process: String,
    pub details: Option<WindowDetails>,
}

impl WindowState {
    /// Structured response when no main window is currently open for `process`.
    pub fn not_found(process: String) -> Self {
        Self {
            process,
            details: None,
        }
    }

    /// Structured response for a found main window.
    pub fn found(process: String, details: WindowDetails) -> Self {
        Self {
            process,
            details: Some(details),
        }
    }
}

impl Serialize for WindowState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("WindowState", 10)?;
        state.serialize_field("process", &self.process)?;
        if let Some(details) = &self.details {
            state.serialize_field("found", &true)?;
            state.serialize_field("title", &details.title)?;
            state.serialize_field("pid", &details.pid)?;
            state.serialize_field("visible", &details.visible)?;
            state.serialize_field("minimized", &details.minimized)?;
            state.serialize_field("in_front", &details.in_front)?;
            state.serialize_field("client_rect", &details.client_rect)?;
            state.serialize_field("occluded", &!details.occluding_windows.is_empty())?;
            state.serialize_field("occluding_windows", &details.occluding_windows)?;
        } else {
            state.serialize_field("found", &false)?;
            state.serialize_field("title", &None::<&str>)?;
            state.serialize_field("pid", &None::<u32>)?;
            state.serialize_field("visible", &false)?;
            state.serialize_field("minimized", &false)?;
            state.serialize_field("in_front", &false)?;
            state.serialize_field("client_rect", &None::<Rect>)?;
            state.serialize_field("occluded", &false)?;
            state.serialize_field("occluding_windows", &Vec::<OccludingWindow>::new())?;
        }
        state.end()
    }
}

/// `POST /window/state` request payload.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct WindowStateRequest {
    pub process: String,
}

/// Delivery mode for `window_screenshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotOutput {
    Inline,
    File,
}

impl ScreenshotOutput {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inline" => Some(Self::Inline),
            "file" => Some(Self::File),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::File => "file",
        }
    }
}

/// Encoded image format for `window_screenshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "png" => Some(Self::Png),
            "jpeg" => Some(Self::Jpeg),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

/// `POST /window/screenshot` request payload.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ScreenshotRequest {
    pub process: String,
    #[serde(default)]
    pub output: Option<Value>,
    #[serde(default)]
    pub format: Option<Value>,
    #[serde(default)]
    pub max_width: Option<Value>,
}

/// Validated `window_screenshot` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotPlan {
    pub process: String,
    pub output: ScreenshotOutput,
    pub format: ImageFormat,
    pub max_width: Option<u32>,
}

/// Raw client-area RGB8 frame captured from a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub client_rect: Rect,
}

/// Encoded screenshot bytes with both output and original client-area dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedScreenshot {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub format: ImageFormat,
}

/// Pixel crop rectangle inside a captured window frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

/// Failure modes for window inspection and capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowError {
    /// No running process of that executable name has a main window.
    NoWindow,
    /// The window is minimized (`IsIconic`) and has no visible client area to capture.
    Minimized,
    /// The window's client area has zero width or height.
    EmptyWindow,
    /// Underlying capture or OS call failed.
    Failed(String),
}

/// Validates a process executable file name using the same rule as [`crate::mouse::plan`].
pub fn validate_process(process: &str) -> Result<String, String> {
    let trimmed = process.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\', ':']) {
        return Err(
            "process must be the file name of a running program, such as BlueArchive.exe".into(),
        );
    }
    Ok(trimmed.to_owned())
}

/// Validates a `window_state` request and returns the normalized executable file name.
pub fn plan_state(request: &WindowStateRequest) -> Result<String, String> {
    validate_process(&request.process)
}

/// Validates a `window_screenshot` request.
pub fn plan_screenshot(request: &ScreenshotRequest) -> Result<ScreenshotPlan, String> {
    let process = validate_process(&request.process)?;
    let output = match &request.output {
        None | Some(Value::Null) => ScreenshotOutput::Inline,
        Some(Value::String(raw)) => ScreenshotOutput::parse(raw)
            .ok_or_else(|| "output must be \"inline\" or \"file\"".to_owned())?,
        Some(_) => return Err("output must be a string (\"inline\" or \"file\")".into()),
    };
    let format = match &request.format {
        None | Some(Value::Null) => ImageFormat::Png,
        Some(Value::String(raw)) => ImageFormat::parse(raw)
            .ok_or_else(|| "format must be \"png\" or \"jpeg\"".to_owned())?,
        Some(_) => return Err("format must be a string (\"png\" or \"jpeg\")".into()),
    };
    let max_width = match &request.max_width {
        None | Some(Value::Null) => None,
        Some(value) => {
            let width = value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&w| (MIN_RESIZE_WIDTH..=MAX_RESIZE_WIDTH).contains(&w))
                .ok_or_else(|| {
                    format!(
                        "max_width must be an integer between {MIN_RESIZE_WIDTH} and {MAX_RESIZE_WIDTH}"
                    )
                })?;
            Some(width)
        }
    };
    Ok(ScreenshotPlan {
        process,
        output,
        format,
        max_width,
    })
}

/// Computes the top-level windows above `target_hwnd` in Z-order that visibly overlap
/// `target_client`. `z_ordered` must be ordered from topmost to bottommost.
pub fn compute_occlusion(
    target_hwnd: isize,
    target_client: Rect,
    z_ordered: &[WindowCandidate],
) -> Vec<OccludingWindow> {
    if target_client.width <= 0 || target_client.height <= 0 {
        return Vec::new();
    }
    let mut occluding = Vec::new();
    for candidate in z_ordered {
        if candidate.hwnd == target_hwnd {
            break;
        }
        if candidate.visibility != CandidateVisibility::Opaque {
            continue;
        }
        if let Some(overlap_rect) = target_client.intersect(candidate.rect) {
            occluding.push(OccludingWindow {
                title: candidate.title.clone(),
                process: candidate.process.clone(),
                pid: candidate.pid,
                rect: candidate.rect,
                overlap_rect,
            });
        }
    }
    occluding
}

/// Computes the client-area crop rectangle inside a captured window frame.
///
/// `frame_size` is the captured buffer's pixel `(width, height)`. `frame_bounds` is the
/// desktop rectangle corresponding to that captured frame (`DWMWA_EXTENDED_FRAME_BOUNDS`
/// for Windows Graphics Capture, or `GetWindowRect` for `PrintWindow`). `client_rect` is
/// the desktop rectangle of the window's client area (`ClientToScreen(0, 0)` +
/// `GetClientRect`).
pub fn compute_client_crop(
    frame_size: (u32, u32),
    frame_bounds: Rect,
    client_rect: Rect,
) -> Result<CropRect, String> {
    if frame_size.0 == 0 || frame_size.1 == 0 {
        return Err("captured frame has zero dimensions".into());
    }
    if client_rect.width <= 0 || client_rect.height <= 0 {
        return Err("client area has zero dimensions".into());
    }
    let frame_left = i64::from(frame_bounds.x);
    let frame_top = i64::from(frame_bounds.y);
    let frame_right = frame_left + i64::from(frame_size.0);
    let frame_bottom = frame_top + i64::from(frame_size.1);

    let client_left = i64::from(client_rect.x);
    let client_top = i64::from(client_rect.y);
    let client_right = client_left + i64::from(client_rect.width);
    let client_bottom = client_top + i64::from(client_rect.height);

    let crop_left = client_left.max(frame_left);
    let crop_top = client_top.max(frame_top);
    let crop_right = client_right.min(frame_right);
    let crop_bottom = client_bottom.min(frame_bottom);

    let width = crop_right - crop_left;
    let height = crop_bottom - crop_top;
    if width <= 0 || height <= 0 {
        return Err("client area does not overlap the captured frame".into());
    }

    let left = u32::try_from(crop_left - frame_left)
        .map_err(|_| "client crop left offset overflow".to_owned())?;
    let top = u32::try_from(crop_top - frame_top)
        .map_err(|_| "client crop top offset overflow".to_owned())?;
    let width = u32::try_from(width).map_err(|_| "client crop width overflow".to_owned())?;
    let height = u32::try_from(height).map_err(|_| "client crop height overflow".to_owned())?;

    Ok(CropRect {
        left,
        top,
        width,
        height,
    })
}

/// Crops `crop` out of a tightly packed 4-byte-per-pixel frame and writes tightly packed
/// RGB8 bytes, swapping red and blue when `bgr` is `true`.
fn crop_4bpp_to_rgb(
    frame: &[u8],
    frame_width: u32,
    crop: CropRect,
    bgr: bool,
) -> Result<Vec<u8>, String> {
    let fw = usize::try_from(frame_width).map_err(|_| "frame width overflow".to_owned())?;
    let left = usize::try_from(crop.left).map_err(|_| "crop left overflow".to_owned())?;
    let top = usize::try_from(crop.top).map_err(|_| "crop top overflow".to_owned())?;
    let width = usize::try_from(crop.width).map_err(|_| "crop width overflow".to_owned())?;
    let height = usize::try_from(crop.height).map_err(|_| "crop height overflow".to_owned())?;

    if width == 0 || height == 0 {
        return Err("crop rectangle has zero dimensions".into());
    }
    let row_end = left
        .checked_add(width)
        .ok_or_else(|| "crop x range overflow".to_owned())?;
    if row_end > fw {
        return Err("crop rectangle exceeds frame width".into());
    }
    let y_end = top
        .checked_add(height)
        .ok_or_else(|| "crop y range overflow".to_owned())?;
    let needed_bytes = y_end
        .checked_mul(fw)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "frame byte length overflow".to_owned())?;
    if frame.len() < needed_bytes {
        return Err("captured frame buffer is shorter than expected".into());
    }
    let out_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| "output RGB buffer length overflow".to_owned())?;
    let mut rgb = Vec::with_capacity(out_len);
    for y in top..y_end {
        let start = (y * fw + left) * 4;
        let row = &frame[start..start + width * 4];
        for pixel in row.chunks_exact(4) {
            if bgr {
                rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            } else {
                rgb.extend_from_slice(&pixel[..3]);
            }
        }
    }
    Ok(rgb)
}

/// Crops `crop` out of a tightly packed RGBA8 frame as RGB8 bytes.
pub fn crop_rgba_to_rgb(frame: &[u8], frame_width: u32, crop: CropRect) -> Result<Vec<u8>, String> {
    crop_4bpp_to_rgb(frame, frame_width, crop, false)
}

/// Crops `crop` out of a tightly packed BGRA8 frame (Windows DIB section) as RGB8 bytes.
pub fn crop_bgra_to_rgb(frame: &[u8], frame_width: u32, crop: CropRect) -> Result<Vec<u8>, String> {
    crop_4bpp_to_rgb(frame, frame_width, crop, true)
}

/// Optionally downscales `frame` to `max_width` preserving aspect ratio, and encodes it
/// as PNG or JPEG.
pub fn encode_screenshot(
    frame: &CapturedFrame,
    format: ImageFormat,
    max_width: Option<u32>,
) -> Result<EncodedScreenshot, String> {
    if frame.width == 0 || frame.height == 0 {
        return Err("cannot encode an empty screenshot".into());
    }
    let image = RgbImage::from_raw(frame.width, frame.height, frame.rgb.clone())
        .ok_or_else(|| "captured frame byte length does not match its dimensions".to_owned())?;
    let (original_width, original_height) = image.dimensions();
    let image = match max_width {
        Some(limit) if original_width > limit && limit > 0 => {
            let scaled_height =
                (u64::from(original_height) * u64::from(limit)) / u64::from(original_width);
            let new_height = u32::try_from(scaled_height.max(1))
                .map_err(|_| "resized height overflow".to_owned())?;
            imageops::resize(&image, limit, new_height, FilterType::Triangle)
        }
        _ => image,
    };
    let (width, height) = image.dimensions();
    let mut bytes = Vec::new();
    match format {
        ImageFormat::Png => {
            image
                .write_to(&mut Cursor::new(&mut bytes), ImgFormat::Png)
                .map_err(|err| format!("PNG encoding failed: {err}"))?;
        }
        ImageFormat::Jpeg => {
            let mut encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
            encoder
                .encode(image.as_raw(), width, height, ExtendedColorType::Rgb8)
                .map_err(|err| format!("JPEG encoding failed: {err}"))?;
        }
    }
    Ok(EncodedScreenshot {
        bytes,
        width,
        height,
        original_width,
        original_height,
        format,
    })
}

/// Encodes `input` using standard RFC 4648 base64 (`+`, `/`, `=` padding).
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        out.push(char::from(TABLE[(n & 0x3f) as usize]));
    }
    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Default directory outside the repository for `"file"` screenshot outputs.
pub fn default_screenshot_dir() -> PathBuf {
    std::env::temp_dir().join("windows-link-mcp")
}

/// Writes encoded screenshot bytes under `dir` using a fixed, safe generated filename.
/// Caller-controlled path segments are never accepted, preventing path traversal.
pub fn save_screenshot_file(
    dir: &Path,
    format: ImageFormat,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    std::fs::create_dir_all(dir).map_err(|err| {
        format!(
            "cannot create screenshot directory {}: {err}",
            dir.display()
        )
    })?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let filename = format!(
        "window-{}-{}-{seq}.{}",
        now_epoch_ms(),
        std::process::id(),
        format.extension()
    );
    let path = dir.join(filename);
    std::fs::write(&path, bytes)
        .map_err(|err| format!("cannot write screenshot to {}: {err}", path.display()))?;
    Ok(path)
}

/// Current wall-clock timestamp in milliseconds since the Unix epoch.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Inspects a running program's main window and captures its client area.
pub trait WindowInspector: Send + Sync + 'static {
    fn state(&self, process: &str) -> Result<WindowState, WindowError>;
    fn capture(&self, process: &str) -> Result<CapturedFrame, WindowError>;
}

/// Fallback inspector when no platform backend is attached (such as unit tests).
pub struct NoWindowInspector;

impl WindowInspector for NoWindowInspector {
    fn state(&self, process: &str) -> Result<WindowState, WindowError> {
        Ok(WindowState::not_found(process.to_owned()))
    }

    fn capture(&self, _process: &str) -> Result<CapturedFrame, WindowError> {
        Err(WindowError::NoWindow)
    }
}

#[cfg(test)]
pub mod fake {
    use std::{collections::HashMap, sync::Mutex};

    use super::{CapturedFrame, WindowError, WindowInspector, WindowState};

    /// Controllable window inspector for HTTP API and MCP tests.
    #[derive(Default)]
    pub struct FakeWindowInspector {
        pub states: Mutex<HashMap<String, Result<WindowState, WindowError>>>,
        pub captures: Mutex<HashMap<String, Result<CapturedFrame, WindowError>>>,
        pub state_calls: Mutex<Vec<String>>,
        pub capture_calls: Mutex<Vec<String>>,
    }

    impl FakeWindowInspector {
        pub fn set_state(&self, process: &str, result: Result<WindowState, WindowError>) {
            self.states
                .lock()
                .unwrap()
                .insert(process.to_lowercase(), result);
        }

        pub fn set_capture(&self, process: &str, result: Result<CapturedFrame, WindowError>) {
            self.captures
                .lock()
                .unwrap()
                .insert(process.to_lowercase(), result);
        }
    }

    impl WindowInspector for FakeWindowInspector {
        fn state(&self, process: &str) -> Result<WindowState, WindowError> {
            self.state_calls.lock().unwrap().push(process.to_owned());
            self.states
                .lock()
                .unwrap()
                .get(&process.to_lowercase())
                .cloned()
                .unwrap_or_else(|| Ok(WindowState::not_found(process.to_owned())))
        }

        fn capture(&self, process: &str) -> Result<CapturedFrame, WindowError> {
            self.capture_calls.lock().unwrap().push(process.to_owned());
            self.captures
                .lock()
                .unwrap()
                .get(&process.to_lowercase())
                .cloned()
                .unwrap_or(Err(WindowError::NoWindow))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use image::ImageReader;
    use serde_json::json;

    use crate::mouse::in_client;

    use super::{
        CandidateVisibility, CapturedFrame, CropRect, ImageFormat, MAX_RESIZE_WIDTH,
        MIN_RESIZE_WIDTH, Rect, ScreenshotOutput, ScreenshotRequest, WindowCandidate,
        WindowStateRequest, base64_encode, compute_client_crop, compute_occlusion,
        crop_bgra_to_rgb, crop_rgba_to_rgb, encode_screenshot, plan_screenshot, plan_state,
        save_screenshot_file,
    };

    fn candidate(hwnd: isize, title: &str, process: &str, rect: Rect) -> WindowCandidate {
        WindowCandidate {
            hwnd,
            pid: u32::try_from(hwnd).unwrap_or(1),
            title: title.to_owned(),
            process: process.to_owned(),
            rect,
            visibility: CandidateVisibility::Opaque,
        }
    }

    #[test]
    fn process_validation_matches_mouse_rules() {
        assert_eq!(
            plan_state(&WindowStateRequest {
                process: "  BlueArchive.exe ".into()
            }),
            Ok("BlueArchive.exe".into()),
            "surrounding whitespace is trimmed"
        );
        for bad in [
            "",
            "   ",
            "C:\\Games\\BlueArchive.exe",
            "dir/BlueArchive.exe",
            "C:BlueArchive.exe",
        ] {
            assert!(
                plan_state(&WindowStateRequest {
                    process: bad.into()
                })
                .is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn screenshot_plan_defaults_and_validates_all_arguments() {
        let plan = plan_screenshot(&ScreenshotRequest {
            process: "BlueArchive.exe".into(),
            output: None,
            format: None,
            max_width: None,
        })
        .unwrap();
        assert_eq!(plan.process, "BlueArchive.exe");
        assert_eq!(plan.output, ScreenshotOutput::Inline);
        assert_eq!(plan.format, ImageFormat::Png);
        assert_eq!(plan.max_width, None);

        let file_jpeg = plan_screenshot(&ScreenshotRequest {
            process: "notepad.exe".into(),
            output: Some(json!("file")),
            format: Some(json!("jpeg")),
            max_width: Some(json!(1280)),
        })
        .unwrap();
        assert_eq!(file_jpeg.output, ScreenshotOutput::File);
        assert_eq!(file_jpeg.format, ImageFormat::Jpeg);
        assert_eq!(file_jpeg.max_width, Some(1280));

        // Explicit boundary values and nulls succeed.
        for width in [MIN_RESIZE_WIDTH, MAX_RESIZE_WIDTH] {
            let bound = plan_screenshot(&ScreenshotRequest {
                process: "app.exe".into(),
                output: Some(json!(null)),
                format: Some(json!(null)),
                max_width: Some(json!(width)),
            })
            .unwrap();
            assert_eq!(bound.max_width, Some(width));
        }

        // Invalid values are rejected cleanly.
        assert!(
            plan_screenshot(&ScreenshotRequest {
                process: "app.exe".into(),
                output: Some(json!("disk")),
                format: None,
                max_width: None,
            })
            .is_err(),
            "unknown output mode"
        );
        assert!(
            plan_screenshot(&ScreenshotRequest {
                process: "app.exe".into(),
                output: Some(json!(123)),
                format: None,
                max_width: None,
            })
            .is_err(),
            "non-string output mode"
        );
        assert!(
            plan_screenshot(&ScreenshotRequest {
                process: "app.exe".into(),
                output: None,
                format: Some(json!("bmp")),
                max_width: None,
            })
            .is_err(),
            "unknown format"
        );
        for bad_width in [
            json!(0),
            json!(63),
            json!(7681),
            json!(-100),
            json!(128.5),
            json!("1280"),
            json!(true),
        ] {
            assert!(
                plan_screenshot(&ScreenshotRequest {
                    process: "app.exe".into(),
                    output: None,
                    format: None,
                    max_width: Some(bad_width.clone()),
                })
                .is_err(),
                "invalid max_width {bad_width} must be rejected"
            );
        }
    }

    #[test]
    fn occlusion_respects_z_order_visibility_and_rect_intersection() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let with_vis = |hwnd, title, process, r, visibility| WindowCandidate {
            visibility,
            ..candidate(hwnd, title, process, r)
        };
        let target = rect(100, 100, 800, 600);
        let full = rect(0, 0, 1920, 1080);

        let occluding = compute_occlusion(
            8,
            target,
            &[
                with_vis(
                    1,
                    "Hidden",
                    "hidden.exe",
                    target,
                    CandidateVisibility::Hidden,
                ),
                with_vis(2, "Min", "min.exe", target, CandidateVisibility::Minimized),
                with_vis(3, "UWP", "uwp.exe", target, CandidateVisibility::Cloaked),
                with_vis(
                    4,
                    "Rio Overlay",
                    "bluearchive-rio.exe",
                    target,
                    CandidateVisibility::ClickThrough,
                ),
                candidate(5, "Side Panel", "panel.exe", rect(900, 100, 300, 600)),
                candidate(
                    6,
                    "Confirm Dialog",
                    "launcher.exe",
                    rect(400, 300, 600, 200),
                ),
                candidate(7, "Full Window", "browser.exe", full),
                candidate(8, "Blue Archive", "BlueArchive.exe", target),
                candidate(9, "Behind", "explorer.exe", full),
            ],
        );
        assert_eq!(occluding.len(), 2, "only the two visible windows above");
        assert_eq!(occluding[0].title, "Confirm Dialog");
        assert_eq!(occluding[0].overlap_rect, rect(400, 300, 500, 200));
        assert_eq!(occluding[1].title, "Full Window");
        assert_eq!(occluding[1].overlap_rect, target);
    }

    #[test]
    fn occlusion_handles_negative_multi_monitor_coordinates() {
        let target = Rect {
            x: -1920,
            y: -200,
            width: 1280,
            height: 720,
        };
        let cover = candidate(
            1,
            "Left Monitor Popup",
            "popup.exe",
            Rect {
                x: -1000,
                y: -100,
                width: 500,
                height: 300,
            },
        );
        let self_win = candidate(2, "Target", "app.exe", target);
        let occluding = compute_occlusion(2, target, &[cover, self_win]);
        assert_eq!(occluding.len(), 1);
        assert_eq!(
            occluding[0].overlap_rect,
            Rect {
                x: -1000,
                y: -100,
                width: 360,
                height: 300,
            }
        );
    }

    #[test]
    fn client_crop_matches_mouse_coordinate_space() {
        // Window with 8px border and 31px title bar at desktop (-1200, 50).
        let frame_bounds = Rect {
            x: -1208,
            y: 19,
            width: 1296,
            height: 759,
        };
        let client_rect = Rect {
            x: -1200,
            y: 50,
            width: 1280,
            height: 720,
        };
        let crop = compute_client_crop((1296, 759), frame_bounds, client_rect).unwrap();
        assert_eq!(
            crop,
            CropRect {
                left: 8,
                top: 31,
                width: 1280,
                height: 720,
            }
        );
        // Normalized (0.25, 0.5) on the cropped image equals mouse::in_client on the client area.
        let (mx, my) = in_client((client_rect.width, client_rect.height), 0.25, 0.5);
        assert_eq!(mx, 320);
        assert_eq!(my, 360);
        assert_eq!(crop.width, u32::try_from(client_rect.width).unwrap());
        assert_eq!(crop.height, u32::try_from(client_rect.height).unwrap());

        // Clamps safely when a maximized window's client rect extends 1px past frame bounds.
        let clamped = compute_client_crop(
            (1920, 1080),
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: -1,
                y: 0,
                width: 1922,
                height: 1080,
            },
        )
        .unwrap();
        assert_eq!(
            clamped,
            CropRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            }
        );

        // Zero or disjoint rectangles fail cleanly without panicking.
        assert!(
            compute_client_crop(
                (0, 100),
                frame_bounds,
                Rect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                }
            )
            .is_err(),
            "zero frame width"
        );
        assert!(
            compute_client_crop(
                (100, 100),
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                Rect {
                    x: 500,
                    y: 500,
                    width: 100,
                    height: 100,
                }
            )
            .is_err(),
            "disjoint client area"
        );
    }

    #[test]
    fn crop_extracts_rgb_from_rgba_and_bgra_frames() {
        // 3x2 frame where pixel i has channels [i*10, i*10+1, i*10+2, 255].
        let frame: Vec<u8> = (0u8..6)
            .flat_map(|i| [i * 10, i * 10 + 1, i * 10 + 2, 255])
            .collect();
        let crop = CropRect {
            left: 1,
            top: 0,
            width: 2,
            height: 2,
        };
        assert_eq!(
            crop_rgba_to_rgb(&frame, 3, crop).unwrap(),
            vec![10, 11, 12, 20, 21, 22, 40, 41, 42, 50, 51, 52]
        );
        assert_eq!(
            crop_bgra_to_rgb(&frame, 3, crop).unwrap(),
            vec![12, 11, 10, 22, 21, 20, 42, 41, 40, 52, 51, 50]
        );
        assert!(
            crop_rgba_to_rgb(
                &frame,
                3,
                CropRect {
                    left: 2,
                    top: 0,
                    width: 2,
                    height: 1,
                }
            )
            .is_err(),
            "crop wider than frame"
        );
    }

    #[test]
    fn encode_screenshot_supports_png_jpeg_and_aspect_preserving_resize() {
        let mut rgb = Vec::with_capacity(200 * 100 * 3);
        for y in 0..100u8 {
            for x in 0..200u8 {
                rgb.extend_from_slice(&[x, y, 128]);
            }
        }
        let frame = CapturedFrame {
            width: 200,
            height: 100,
            rgb,
            client_rect: Rect {
                x: 10,
                y: 20,
                width: 200,
                height: 100,
            },
        };

        let png = encode_screenshot(&frame, ImageFormat::Png, None).unwrap();
        assert!(
            png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "PNG magic header"
        );
        assert_eq!((png.width, png.height), (200, 100));
        assert_eq!((png.original_width, png.original_height), (200, 100));
        let decoded = ImageReader::new(std::io::Cursor::new(&png.bytes))
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap()
            .to_rgb8();
        assert_eq!(decoded.dimensions(), (200, 100));
        assert_eq!(decoded.get_pixel(42, 17).0, [42, 17, 128]);

        let jpeg = encode_screenshot(&frame, ImageFormat::Jpeg, Some(100)).unwrap();
        assert!(jpeg.bytes.starts_with(&[0xFF, 0xD8, 0xFF]), "JPEG SOI");
        assert_eq!((jpeg.width, jpeg.height), (100, 50));
        assert_eq!((jpeg.original_width, jpeg.original_height), (200, 100));

        // max_width larger than the frame does not upscale.
        let no_upscale = encode_screenshot(&frame, ImageFormat::Png, Some(400)).unwrap();
        assert_eq!((no_upscale.width, no_upscale.height), (200, 100));
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0x00, 0xFF, 0x10], "AP8Q"),
        ] {
            assert_eq!(base64_encode(input), expected, "{input:?}");
        }
    }

    #[test]
    fn save_screenshot_file_uses_safe_unique_filenames_inside_dir() {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "windows-link-test-screenshots-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let first = save_screenshot_file(&dir, ImageFormat::Png, b"png-bytes").unwrap();
        let second = save_screenshot_file(&dir, ImageFormat::Jpeg, b"jpg-bytes").unwrap();
        assert_eq!(first.parent(), Some(dir.as_path()));
        assert_eq!(second.parent(), Some(dir.as_path()));
        assert_ne!(first, second, "each screenshot gets a distinct path");
        assert_eq!(first.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(second.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert_eq!(std::fs::read(&first).unwrap(), b"png-bytes");
        assert_eq!(std::fs::read(&second).unwrap(), b"jpg-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
