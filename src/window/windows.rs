//! Windows implementation of window inspection (Z-order occlusion, DPI-aware client
//! geometry) and one-shot client-area capture (Windows Graphics Capture primary,
//! `PrintWindow(PW_RENDERFULLCONTENT)` fallback).

use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::null_mut,
    sync::mpsc::{SyncSender, sync_channel},
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleDC,
                CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC,
                HGDIOBJ, ReleaseDC, SelectObject,
            },
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                EnumWindows, GWL_EXSTYLE, GetClientRect, GetForegroundWindow,
                GetLayeredWindowAttributes, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
                GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
                LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT,
            },
        },
    },
    core::BOOL,
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window as CaptureWindow,
};

use crate::launch::windows::{exe_path, main_window_of, snapshot};

use super::{
    CandidateVisibility, CapturedFrame, Rect, WindowCandidate, WindowDetails, WindowError,
    WindowInspector, WindowState, compute_client_crop, compute_occlusion, crop_bgra_to_rgb,
    crop_rgba_to_rgb,
};

/// Maximum time to wait for the first Windows Graphics Capture frame before stopping
/// the session and falling back to `PrintWindow`.
const WGC_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// `PW_RENDERFULLCONTENT` flag for `PrintWindow` (captures DWM-composed DirectX/UWP content).
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Restores the calling thread's previous DPI awareness context on drop so physical
/// pixel coordinates are guaranteed even outside `main()`.
struct DpiGuard(DPI_AWARENESS_CONTEXT);

impl DpiGuard {
    fn enter() -> Self {
        // SAFETY: `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` is a predefined constant;
        // the returned previous context is restored unchanged on drop.
        let prev =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self(prev)
    }
}

impl Drop for DpiGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was returned by `SetThreadDpiAwarenessContext` on this thread.
            let _ = unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

/// Real Windows window inspector and on-demand client-area capturer.
pub struct WindowsInspector;

impl WindowInspector for WindowsInspector {
    fn state(&self, process: &str) -> Result<WindowState, WindowError> {
        let _dpi = DpiGuard::enter();
        let Some(hwnd) = main_window_of(process) else {
            return Ok(WindowState::not_found(process.to_owned()));
        };
        let pid = window_pid(hwnd);
        let title = window_title(hwnd);
        // SAFETY: `hwnd` is an enumerated window handle passed by value; read-only queries.
        let (visible, minimized, in_front) = unsafe {
            (
                IsWindowVisible(hwnd).as_bool(),
                IsIconic(hwnd).as_bool(),
                GetForegroundWindow() == hwnd,
            )
        };
        if minimized {
            return Ok(WindowState::found(
                process.to_owned(),
                WindowDetails {
                    title,
                    pid,
                    visible,
                    minimized: true,
                    in_front: false,
                    client_rect: None,
                    occluding_windows: Vec::new(),
                },
            ));
        }
        let client_rect = read_client_rect(hwnd)?;
        let candidates = enumerate_above(hwnd, client_rect);
        let occluding_windows = compute_occlusion(hwnd.0 as isize, client_rect, &candidates);
        Ok(WindowState::found(
            process.to_owned(),
            WindowDetails {
                title,
                pid,
                visible,
                minimized: false,
                in_front,
                client_rect: Some(client_rect),
                occluding_windows,
            },
        ))
    }

    fn capture(&self, process: &str) -> Result<CapturedFrame, WindowError> {
        let _dpi = DpiGuard::enter();
        let hwnd = main_window_of(process).ok_or(WindowError::NoWindow)?;
        // SAFETY: `hwnd` is a window handle queried read-only.
        if unsafe { IsIconic(hwnd).as_bool() } {
            return Err(WindowError::Minimized);
        }
        let client_rect = read_client_rect(hwnd)?;
        if client_rect.width <= 0 || client_rect.height <= 0 {
            return Err(WindowError::EmptyWindow);
        }
        match capture_wgc(hwnd, client_rect) {
            Ok(frame) => Ok(frame),
            Err(wgc_err) => {
                tracing::debug!(%process, %wgc_err, "WGC capture failed; trying PrintWindow fallback");
                capture_print_window(hwnd, client_rect).map_err(|pw_err| {
                    WindowError::Failed(format!(
                        "Windows Graphics Capture failed ({wgc_err}); PrintWindow fallback failed ({pw_err})"
                    ))
                })
            }
        }
    }
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `hwnd` is passed by value and `pid` is a live local the call writes into.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
    }
    pid
}

fn window_title(hwnd: HWND) -> String {
    // SAFETY: `hwnd` is passed by value; read-only title query into a freshly allocated buffer.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; usize::try_from(len).unwrap_or(0) + 1];
        let written = GetWindowTextW(hwnd, &mut buffer);
        let written = usize::try_from(written).unwrap_or(0).min(buffer.len());
        String::from_utf16_lossy(&buffer[..written])
    }
}

fn read_client_rect(hwnd: HWND) -> Result<Rect, WindowError> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: `hwnd` is passed by value; `client` and `origin` are live locals filled by Win32.
    unsafe {
        GetClientRect(hwnd, &raw mut client).map_err(|err| WindowError::Failed(err.to_string()))?;
        if !ClientToScreen(hwnd, &raw mut origin).as_bool() {
            return Err(WindowError::Failed(
                "ClientToScreen failed for target window".into(),
            ));
        }
    }
    Ok(Rect {
        x: origin.x,
        y: origin.y,
        width: client.right - client.left,
        height: client.bottom - client.top,
    })
}

fn extended_frame_bounds(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    let size = u32::try_from(std::mem::size_of::<RECT>()).ok()?;
    // SAFETY: `rect` is a live local whose exact byte size is passed to `DwmGetWindowAttribute`.
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast::<c_void>(),
            size,
        )
        .is_ok()
    };
    ok.then_some(Rect {
        x: rect.left,
        y: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    })
}

fn window_rect(hwnd: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live local filled by `GetWindowRect`.
    unsafe { GetWindowRect(hwnd, &raw mut rect).ok()? };
    Some(Rect {
        x: rect.left,
        y: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    })
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let Ok(size) = u32::try_from(std::mem::size_of::<u32>()) else {
        return false;
    };
    // SAFETY: `cloaked` is a live `u32` whose size is passed to `DwmGetWindowAttribute`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            size,
        )
        .is_ok()
            && cloaked != 0
    }
}

fn is_click_through_or_invisible_layered(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is queried read-only; `alpha` and `flags` are live locals.
    unsafe {
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE).cast_unsigned();
        if (ex_style & WS_EX_LAYERED.0) == 0 {
            return false;
        }
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return true;
        }
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
        GetLayeredWindowAttributes(hwnd, None, Some(&raw mut alpha), Some(&raw mut flags)).is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
            && alpha == 0
    }
}

fn process_name_for_pid(pid: u32, fallback_map: &HashMap<u32, String>) -> String {
    if let Some(path) = exe_path(pid)
        && let Some(name) = path.file_name()
    {
        return name.to_string_lossy().into_owned();
    }
    fallback_map.get(&pid).cloned().unwrap_or_default()
}

/// Enumerates top-level windows in Z-order above `target_hwnd` (stopping at `target_hwnd`)
/// that overlap `target_client`.
fn enumerate_above(target_hwnd: HWND, target_client: Rect) -> Vec<WindowCandidate> {
    struct State {
        target: HWND,
        client: Rect,
        pids: HashMap<u32, String>,
        candidates: Vec<WindowCandidate>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` points to `State` on `enumerate_above`'s stack for this synchronous call.
        let state = unsafe { &mut *(data.0 as *mut State) };
        if hwnd == state.target {
            state.candidates.push(WindowCandidate {
                hwnd: hwnd.0 as isize,
                pid: 0,
                title: String::new(),
                process: String::new(),
                rect: state.client,
                visibility: CandidateVisibility::Opaque,
            });
            return BOOL(0);
        }
        // SAFETY: `hwnd` is an enumerated window handle queried read-only.
        let (visible, minimized) =
            unsafe { (IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool()) };
        if !visible || minimized || is_cloaked(hwnd) || is_click_through_or_invisible_layered(hwnd)
        {
            return BOOL(1);
        }
        let Some(rect) = extended_frame_bounds(hwnd).or_else(|| window_rect(hwnd)) else {
            return BOOL(1);
        };
        if state.client.intersect(rect).is_none() {
            return BOOL(1);
        }
        let pid = window_pid(hwnd);
        let title = window_title(hwnd);
        let process = process_name_for_pid(pid, &state.pids);
        state.candidates.push(WindowCandidate {
            hwnd: hwnd.0 as isize,
            pid,
            title,
            process,
            rect,
            visibility: CandidateVisibility::Opaque,
        });
        BOOL(1)
    }

    if target_client.width <= 0 || target_client.height <= 0 {
        return Vec::new();
    }
    let pids: HashMap<u32, String> = snapshot().into_iter().collect();
    let mut state = State {
        target: target_hwnd,
        client: target_client,
        pids,
        candidates: Vec::new(),
    };
    // SAFETY: `visit` reads `data` as `state`, which outlives the synchronous `EnumWindows` call.
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&raw mut state as isize));
    }
    state.candidates
}

type WgcBoxError = Box<dyn std::error::Error + Send + Sync>;

struct OneShotWgc {
    hwnd: isize,
    fallback_client: Rect,
    tx: SyncSender<Result<CapturedFrame, String>>,
    captured: bool,
}

impl GraphicsCaptureApiHandler for OneShotWgc {
    type Flags = (isize, Rect, SyncSender<Result<CapturedFrame, String>>);
    type Error = WgcBoxError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (hwnd, fallback_client, tx) = ctx.flags;
        Ok(Self {
            hwnd,
            fallback_client,
            tx,
            captured: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.captured {
            capture_control.stop();
            return Ok(());
        }
        self.captured = true;
        let outcome =
            extract_wgc_frame(HWND(self.hwnd as *mut c_void), self.fallback_client, frame);
        let _ = self.tx.try_send(outcome);
        capture_control.stop();
        Ok(())
    }
}

fn extract_wgc_frame(
    hwnd: HWND,
    fallback_client: Rect,
    frame: &mut Frame,
) -> Result<CapturedFrame, String> {
    let _dpi = DpiGuard::enter();
    let frame_width = frame.width();
    let frame_height = frame.height();
    let mut buffer = frame.buffer().map_err(|err| err.to_string())?;
    let pixels = buffer
        .as_nopadding_buffer()
        .map_err(|err| err.to_string())?;

    let client_rect = read_client_rect(hwnd)
        .ok()
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .unwrap_or(fallback_client);
    let bounds = extended_frame_bounds(hwnd)
        .or_else(|| window_rect(hwnd))
        .unwrap_or(Rect {
            x: client_rect.x,
            y: client_rect.y,
            width: i32::try_from(frame_width).unwrap_or(i32::MAX),
            height: i32::try_from(frame_height).unwrap_or(i32::MAX),
        });
    let crop = compute_client_crop((frame_width, frame_height), bounds, client_rect)?;
    let rgb = crop_rgba_to_rgb(pixels, frame_width, crop)?;
    Ok(CapturedFrame {
        width: crop.width,
        height: crop.height,
        rgb,
        client_rect,
    })
}

/// Captures a single client-area frame via Windows Graphics Capture and immediately
/// stops and joins the capture thread so no resources remain resident.
fn capture_wgc(hwnd: HWND, client_rect: Rect) -> Result<CapturedFrame, String> {
    let window = CaptureWindow::from_raw_hwnd(hwnd.0);
    let (tx, rx) = sync_channel::<Result<CapturedFrame, String>>(1);
    let settings = Settings::new(
        window,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        (hwnd.0 as isize, client_rect, tx),
    );
    let control = OneShotWgc::start_free_threaded(settings).map_err(|err| err.to_string())?;
    let received = rx.recv_timeout(WGC_FRAME_TIMEOUT);
    // Always stop and join the capture thread before returning.
    let _ = control.stop();
    match received {
        Ok(result) => result,
        Err(err) => Err(format!("timed out waiting for WGC frame: {err}")),
    }
}

struct ScreenDc(HDC);

impl Drop for ScreenDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was acquired via `GetDC(None)` and is released once here.
            let _ = unsafe { ReleaseDC(None, self.0) };
        }
    }
}

struct MemDc(HDC);

impl Drop for MemDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was created via `CreateCompatibleDC` and is deleted once here.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was created via `CreateDIBSection` and is deleted after deselection.
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

struct SelectedObject {
    dc: HDC,
    previous: HGDIOBJ,
}

impl Drop for SelectedObject {
    fn drop(&mut self) {
        if !self.dc.is_invalid() && !self.previous.is_invalid() {
            // SAFETY: restores the DC's original GDI object before the bitmap and DC are freed.
            let _ = unsafe { SelectObject(self.dc, self.previous) };
        }
    }
}

/// Fallback one-shot capture via `PrintWindow(PW_RENDERFULLCONTENT)`, cropping from
/// `GetWindowRect` to the window's client area.
fn capture_print_window(hwnd: HWND, client_rect: Rect) -> Result<CapturedFrame, String> {
    let win_rect =
        window_rect(hwnd).ok_or_else(|| "GetWindowRect failed for target window".to_owned())?;
    if win_rect.width <= 0 || win_rect.height <= 0 {
        return Err("window rectangle has zero dimensions".into());
    }
    let width = u32::try_from(win_rect.width).map_err(|_| "window width overflow".to_owned())?;
    let height = u32::try_from(win_rect.height).map_err(|_| "window height overflow".to_owned())?;
    let byte_len = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "DIB byte length overflow".to_owned())?;

    let header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: win_rect.width,
            biHeight: -win_rect.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    // SAFETY: All GDI handles are owned by RAII guards dropped in reverse order
    // (deselect -> delete bitmap -> delete memory DC -> release screen DC). `bits` points
    // to `byte_len` bytes allocated by `CreateDIBSection` and valid until `bitmap` drops.
    let bgra = unsafe {
        let screen_dc = ScreenDc(GetDC(None));
        if screen_dc.0.is_invalid() {
            return Err("GetDC(None) failed".into());
        }
        let mem_dc = MemDc(CreateCompatibleDC(Some(screen_dc.0)));
        if mem_dc.0.is_invalid() {
            return Err("CreateCompatibleDC failed".into());
        }
        let mut bits: *mut c_void = null_mut();
        let bitmap = OwnedBitmap(
            CreateDIBSection(
                Some(mem_dc.0),
                &raw const header,
                DIB_RGB_COLORS,
                &raw mut bits,
                None,
                0,
            )
            .map_err(|err| format!("CreateDIBSection failed: {err}"))?,
        );
        if bits.is_null() {
            return Err("CreateDIBSection returned a null pixel buffer".into());
        }
        let _selected = SelectedObject {
            dc: mem_dc.0,
            previous: SelectObject(mem_dc.0, bitmap.0.into()),
        };
        if !PrintWindow(hwnd, mem_dc.0, PW_RENDERFULLCONTENT).as_bool() {
            return Err("PrintWindow returned false".into());
        }
        std::slice::from_raw_parts(bits.cast::<u8>(), byte_len).to_vec()
    };

    let crop = compute_client_crop((width, height), win_rect, client_rect)?;
    let rgb = crop_bgra_to_rgb(&bgra, width, crop)?;
    Ok(CapturedFrame {
        width: crop.width,
        height: crop.height,
        rgb,
        client_rect,
    })
}
