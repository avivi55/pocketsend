/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use libloading::os::unix::Library as UnixLibrary;
use libloading::Library;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

use crate::bridge::{ApprovalDecision, FilePreview, UiEvent};
use crate::platform::{
    format_bytes, is_book_file, is_mounted_dir, progress_percent, FolderBrowser, RefreshThrottler,
};
use crate::receiver::config::AppConfig;
use crate::receiver::discovery::{detect_local_ipv4, DEFAULT_PORT};
use crate::receiver::storage;
use crate::receiver::{self, ReceiverOptions, WorkerHandle};

const SD_STORAGE_ROOT: &str = "/mnt/ext2";
const INTERNAL_STORAGE_ROOT: &str = "/mnt/ext1";
const DEFAULT_SD_SAVE_DIR: &str = "/mnt/ext2";
const FALLBACK_INTERNAL_SAVE_DIR: &str = "/mnt/ext1/LocalSend";
const POLL_INTERVAL_MS: c_int = 200;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1500);

// InkView event constants (inkview.h)
const EVT_INIT: c_int = 21;
const EVT_EXIT: c_int = 22;
const EVT_SHOW: c_int = 23;
const EVT_HIDE: c_int = 24;
const EVT_KEYPRESS: c_int = 25;
const EVT_POINTERUP: c_int = 29;
const EVT_FOREGROUND: c_int = 151;
const EVT_BACKGROUND: c_int = 152;

// InkView key codes (inkview.h)
const IV_KEY_OK: c_int = 0x0a;
const IV_KEY_PREV: c_int = 0x18;
const IV_KEY_NEXT: c_int = 0x19;
const IV_KEY_HOME: c_int = 0x1a;
const IV_KEY_BACK: c_int = 0x1b;

// InkView text alignment flags (inkview.h)
const ALIGN_LEFT: c_int = 1;
const ALIGN_CENTER: c_int = 2;
const VALIGN_TOP: c_int = 16;
const VALIGN_MIDDLE: c_int = 32;

// InkView grayscale color values (inkview.h)
const BLACK: c_int = 0x000000;
const DGRAY: c_int = 0x555555;
const LGRAY: c_int = 0xaaaaaa;
const WHITE: c_int = 0xffffff;

// InkView IPC request constants (verified from PB629 cloud_book_loader.app)
const REQ_OPENBOOK: c_int = 84; // 0x54
const SCAN_REQUEST_TIMEOUT_MS: c_int = 2000;

type IvHandler = extern "C" fn(ev_type: c_int, par1: c_int, par2: c_int) -> c_int;
type IvTimerProc = extern "C" fn();

type FnInkViewMain = unsafe extern "C" fn(IvHandler);
type FnClearScreen = unsafe extern "C" fn();
type FnScreenDim = unsafe extern "C" fn() -> c_int;
type FnOpenFont = unsafe extern "C" fn(*const c_char, c_int, c_int) -> *mut c_void;
type FnCloseFont = unsafe extern "C" fn(*mut c_void);
type FnSetFont = unsafe extern "C" fn(*mut c_void, c_int);
type FnDrawTextRect =
    unsafe extern "C" fn(c_int, c_int, c_int, c_int, *const c_char, c_int);
type FnFillArea = unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_int);
type FnDrawRect = unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_int);
type FnFullUpdate = unsafe extern "C" fn();
type FnPartialUpdate = unsafe extern "C" fn(c_int, c_int, c_int, c_int);
type FnSetWeakTimer = unsafe extern "C" fn(*const c_char, IvTimerProc, c_int);
type FnClearTimer = unsafe extern "C" fn(IvTimerProc);
type FnClearTimerByName = unsafe extern "C" fn(*const c_char);
type FnCloseApp = unsafe extern "C" fn();

type FnWiFiPower = unsafe extern "C" fn(c_int) -> c_int;
type FnNetConnect2 = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type FnNetConnect = unsafe extern "C" fn(*const c_char) -> c_int;
type FnNetDisconnect = unsafe extern "C" fn() -> c_int;
type FnQueryNetwork = unsafe extern "C" fn() -> c_int;
type FnKeepNetwork = unsafe extern "C" fn() -> c_int;
type FnSetAutoPowerOff = unsafe extern "C" fn(c_int);
type FnGetDeviceModel = unsafe extern "C" fn() -> *const c_char;
type FnFindTaskByAppName = unsafe extern "C" fn(*const c_char) -> c_int;
type FnSendRequestTo =
    unsafe extern "C" fn(c_int, c_int, *const c_void, c_int, c_int, c_int) -> c_int;

struct InkViewApi {
    _lib: Library,
    ink_view_main: FnInkViewMain,
    clear_screen: FnClearScreen,
    screen_width: FnScreenDim,
    screen_height: FnScreenDim,
    panel_height: Option<FnScreenDim>,
    open_font: FnOpenFont,
    close_font: FnCloseFont,
    set_font: FnSetFont,
    draw_text_rect: FnDrawTextRect,
    fill_area: FnFillArea,
    full_update: FnFullUpdate,
    partial_update: Option<FnPartialUpdate>,
    draw_rect: Option<FnDrawRect>,
    set_weak_timer: FnSetWeakTimer,
    clear_timer: Option<FnClearTimer>,
    clear_timer_by_name: Option<FnClearTimerByName>,
    close_app: Option<FnCloseApp>,
    wifi_power: Option<FnWiFiPower>,
    net_connect2: Option<FnNetConnect2>,
    net_connect: Option<FnNetConnect>,
    _net_disconnect: Option<FnNetDisconnect>,
    query_network: Option<FnQueryNetwork>,
    keep_network: Option<FnKeepNetwork>,
    set_auto_power_off: Option<FnSetAutoPowerOff>,
    get_device_model: Option<FnGetDeviceModel>,
    find_task_by_app_name: Option<FnFindTaskByAppName>,
    send_request_to: Option<FnSendRequestTo>,
}

unsafe fn load_req<T: Copy>(lib: &Library, sym: &[u8]) -> Result<T, String> {
    lib.get::<T>(sym)
        .map(|s| *s)
        .map_err(|e| format!("missing symbol {}: {e}", String::from_utf8_lossy(sym)))
}

unsafe fn load_opt<T: Copy>(lib: &Library, sym: &[u8]) -> Option<T> {
    match lib.get::<T>(sym) {
        Ok(s) => Some(*s),
        Err(e) => {
            warn!(
                symbol = %String::from_utf8_lossy(sym),
                error = %e,
                "optional libinkview symbol not found"
            );
            None
        }
    }
}

impl InkViewApi {
    fn load() -> Result<Self, String> {
        let candidates = [
            "libinkview.so",
            "/usr/lib/libinkview.so",
            "/lib/libinkview.so",
            "libinkview.so.1",
            "/usr/lib/libinkview.so.1",
        ];

        let mut last_err = String::new();
        let mut loaded: Option<Library> = None;
        for path in candidates {
            info!(
                path,
                "attempting to dlopen libinkview (RTLD_LAZY | RTLD_GLOBAL)"
            );
            let flags = libc::RTLD_LAZY | libc::RTLD_GLOBAL;
            match unsafe { UnixLibrary::open(Some(path), flags) } {
                Ok(unix_lib) => {
                    info!(path, "successfully loaded libinkview");
                    loaded = Some(unix_lib.into());
                    break;
                }
                Err(e) => {
                    warn!(path, error = %e, "dlopen failed");
                    last_err = format!("{path}: {e}");
                }
            }
        }

        let lib = loaded.ok_or_else(|| format!("failed to load libinkview.so ({last_err})"))?;

        unsafe {
            Ok(Self {
                ink_view_main: load_req(&lib, b"InkViewMain\0")?,
                clear_screen: load_req(&lib, b"ClearScreen\0")?,
                screen_width: load_req(&lib, b"ScreenWidth\0")?,
                screen_height: load_req(&lib, b"ScreenHeight\0")?,
                panel_height: load_opt(&lib, b"PanelHeight\0"),
                open_font: load_req(&lib, b"OpenFont\0")?,
                close_font: load_req(&lib, b"CloseFont\0")?,
                set_font: load_req(&lib, b"SetFont\0")?,
                draw_text_rect: load_req(&lib, b"DrawTextRect\0")?,
                fill_area: load_req(&lib, b"FillArea\0")?,
                full_update: load_req(&lib, b"FullUpdate\0")?,
                partial_update: load_opt(&lib, b"PartialUpdate\0"),
                draw_rect: load_opt(&lib, b"DrawRect\0"),
                set_weak_timer: load_req(&lib, b"SetWeakTimer\0")?,
                clear_timer: load_opt(&lib, b"ClearTimer\0"),
                clear_timer_by_name: load_opt(&lib, b"ClearTimerByName\0"),
                close_app: load_opt(&lib, b"CloseApp\0"),
                wifi_power: load_opt(&lib, b"WiFiPower\0"),
                net_connect2: load_opt(&lib, b"NetConnect2\0"),
                net_connect: load_opt(&lib, b"NetConnect\0"),
                _net_disconnect: load_opt(&lib, b"NetDisconnect\0"),
                query_network: load_opt(&lib, b"QueryNetwork\0"),
                keep_network: load_opt(&lib, b"KeepNetwork\0"),
                set_auto_power_off: load_opt(&lib, b"SetAutoPowerOff\0"),
                get_device_model: load_opt(&lib, b"GetDeviceModel\0"),
                find_task_by_app_name: load_opt(&lib, b"FindTaskByAppName\0"),
                send_request_to: load_opt(&lib, b"SendRequestTo\0"),
                _lib: lib,
            })
        }
    }

    unsafe fn panel_height_compat(&self) -> c_int {
        match self.panel_height {
            Some(f) => f().clamp(0, 120),
            None => 48,
        }
    }

    unsafe fn draw_rect_compat(&self, x: c_int, y: c_int, w: c_int, h: c_int, color: c_int) {
        if let Some(f) = self.draw_rect {
            f(x, y, w, h, color);
        } else {
            let t = 2;
            (self.fill_area)(x, y, w, t, color);
            (self.fill_area)(x, y + h - t, w, t, color);
            (self.fill_area)(x, y, t, h, color);
            (self.fill_area)(x + w - t, y, t, h, color);
        }
    }

    unsafe fn partial_update_compat(&self, x: c_int, y: c_int, w: c_int, h: c_int) {
        if let Some(f) = self.partial_update {
            f(x, y, w, h);
        } else {
            (self.full_update)();
        }
    }

    unsafe fn clear_poll_timer(&self) {
        if let Some(f) = self.clear_timer {
            f(poll_timer_cb);
        } else if let Some(f) = self.clear_timer_by_name {
            if let Ok(name) = CString::new("pocketsend_poll") {
                f(name.as_ptr());
            }
        }
    }

    unsafe fn close_app_compat(&self) {
        if let Some(f) = self.close_app {
            f();
        }
    }

    unsafe fn trigger_library_scan(&self, dir: &Path) {
        let (Some(find_task), Some(send_request_to)) =
            (self.find_task_by_app_name, self.send_request_to)
        else {
            warn!(
                dir = %dir.display(),
                "FindTaskByAppName or SendRequestTo unavailable; skipping library scan"
            );
            return;
        };

        let candidates = [
            "/ebrmain/bin/scanner.app",
            "/ebrmain/cramfs/bin/scanner.app",
            "scanner.app",
        ];
        let mut found: Option<(&str, c_int)> = None;
        for name in candidates {
            let Ok(c_name) = CString::new(name) else {
                continue;
            };
            let task = find_task(c_name.as_ptr());
            if task >= 0 {
                found = Some((name, task));
                break;
            }
        }

        let Some((matched_name, task)) = found else {
            warn!(
                dir = %dir.display(),
                "scanner.app task not found; skipping library scan"
            );
            return;
        };

        let mut param_bytes = Vec::with_capacity(6 + dir.as_os_str().as_bytes().len());
        param_bytes.extend_from_slice(b"-scan:");
        param_bytes.extend_from_slice(dir.as_os_str().as_bytes());

        let Ok(len) = c_int::try_from(param_bytes.len()) else {
            warn!(
                dir = %dir.display(),
                "skipping library scan; parameter length exceeds c_int"
            );
            return;
        };

        let rc = send_request_to(
            task,
            REQ_OPENBOOK,
            param_bytes.as_ptr().cast::<c_void>(),
            len,
            0,
            SCAN_REQUEST_TIMEOUT_MS,
        );
        info!(
            scanner = matched_name,
            task,
            rc,
            dir = %dir.display(),
            "sent library scan IPC request to scanner.app"
        );
    }
}

#[derive(Clone, Copy)]
struct LayoutMetrics {
    w: c_int,
    h: c_int,
    pad: c_int,
    inner_w: c_int,
    top_y: c_int,
    bottom_y: c_int,
    header_h: c_int,
    content_top: c_int,
    title_font_px: c_int,
    body_font_px: c_int,
    btn_h: c_int,
    btn_gap: c_int,
    row_h: c_int,
    row_gap: c_int,
    page_bar_h: c_int,
}

impl LayoutMetrics {
    fn compute(w: c_int, h: c_int, panel_h: c_int) -> Self {
        let w = w.max(240);
        let h = h.max(320);
        let min_dim = w.min(h);
        let title_font_px = (min_dim / 32).clamp(18, 24);
        let body_font_px = (min_dim / 44).clamp(14, 18);
        let pad = (w / 30).clamp(16, 26);
        let inner_w = (w - pad * 2).max(120);
        let top_y = panel_h.max(44) + 10;
        let bottom_y = (h - panel_h.max(32) - 14).max(top_y + 200);
        let header_h = title_font_px + 10;
        let content_top = top_y + header_h + 14;
        let btn_h = (h / 20).clamp(40, 52);
        let btn_gap = 10;
        let row_h = (h / 23).clamp(36, 46);
        let row_gap = 8;
        let page_bar_h = 44;

        Self {
            w,
            h,
            pad,
            inner_w,
            top_y,
            bottom_y,
            header_h,
            content_top,
            title_font_px,
            body_font_px,
            btn_h,
            btn_gap,
            row_h,
            row_gap,
            page_bar_h,
        }
    }

    fn browser_page_size(self) -> usize {
        let list_top = self.content_top + self.title_font_px + self.body_font_px + 28;
        let list_bottom = self.bottom_y - self.btn_h - self.btn_gap - self.page_bar_h - 8;
        let avail = (list_bottom - list_top).max(self.row_h);
        let total_rows = (avail / (self.row_h + self.row_gap)).max(2);
        // Reserve one slot for the `..` parent/switch-storage row.
        (total_rows - 1).max(1) as usize
    }
}

fn default_pocketbook_save_dir() -> PathBuf {
    if is_mounted_dir(Path::new(DEFAULT_SD_SAVE_DIR)) {
        PathBuf::from(DEFAULT_SD_SAVE_DIR)
    } else {
        PathBuf::from(FALLBACK_INTERNAL_SAVE_DIR)
    }
}

fn pocketbook_storage_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let sd = PathBuf::from(SD_STORAGE_ROOT);
    if is_mounted_dir(&sd) {
        roots.push(sd);
    }
    let internal = PathBuf::from(INTERNAL_STORAGE_ROOT);
    if internal.is_dir() {
        roots.push(internal);
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(SD_STORAGE_ROOT));
        roots.push(PathBuf::from(INTERNAL_STORAGE_ROOT));
    }
    roots
}

fn format_storage_root_label(path: &Path) -> String {
    let s = path.display().to_string();
    if s == SD_STORAGE_ROOT {
        format!("> SD Card ({s})")
    } else if s == INTERNAL_STORAGE_ROOT {
        format!("> Internal ({s})")
    } else {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(s);
        format!("> {name}")
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
}

impl Rect {
    fn contains(self, px: c_int, py: c_int) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

enum ListRowAction {
    GoUp,
    Enter(PathBuf),
}

enum PickerMode {
    SetDefault,
    ForTransfer {
        sender_alias: String,
        files: Vec<FilePreview>,
        total_bytes: u64,
        responder: oneshot::Sender<ApprovalDecision>,
        original_save_dir: PathBuf,
    },
}

enum ViewState {
    Idle,
    IncomingRequest {
        sender_alias: String,
        files: Vec<FilePreview>,
        total_bytes: u64,
        responder: oneshot::Sender<ApprovalDecision>,
        save_dir: PathBuf,
    },
    FolderPicker {
        mode: PickerMode,
        browser: FolderBrowser,
    },
    Receiving {
        file_name: String,
        received: u64,
        total: u64,
        percent: u8,
    },
    Notice {
        title: String,
        message: String,
    },
}

#[derive(Default)]
struct Buttons {
    primary: Option<Rect>,
    secondary: Option<Rect>,
    tertiary: Option<Rect>,
    exit: Option<Rect>,
    prev_page: Option<Rect>,
    next_page: Option<Rect>,
    list_rows: Vec<(Rect, ListRowAction)>,
}

struct InkViewApp {
    api: InkViewApi,
    config_dir: PathBuf,
    save_dir: PathBuf,
    worker: Option<WorkerHandle>,
    font_title: *mut c_void,
    font_body: *mut c_void,
    alias: String,
    local_ip: Ipv4Addr,
    port: u16,
    status: String,
    quick_save: bool,
    view: ViewState,
    buttons: Buttons,
    progress_text_rect: Option<Rect>,
    progress_bar_rect: Option<Rect>,
    throttler: RefreshThrottler,
    pending_scan_dirs: Vec<PathBuf>,
    exiting: bool,
}

thread_local! {
    static APP: RefCell<Option<InkViewApp>> = const { RefCell::new(None) };
}

impl InkViewApp {
    fn new(api: InkViewApi, config_dir: PathBuf) -> Self {
        Self {
            api,
            config_dir,
            save_dir: default_pocketbook_save_dir(),
            worker: None,
            font_title: ptr::null_mut(),
            font_body: ptr::null_mut(),
            alias: "PocketBook".to_string(),
            local_ip: Ipv4Addr::UNSPECIFIED,
            port: DEFAULT_PORT,
            status: "Starting...".to_string(),
            quick_save: false,
            view: ViewState::Idle,
            buttons: Buttons::default(),
            progress_text_rect: None,
            progress_bar_rect: None,
            throttler: RefreshThrottler::new(),
            pending_scan_dirs: Vec::new(),
            exiting: false,
        }
    }

    fn metrics(&self) -> LayoutMetrics {
        unsafe {
            let w = (self.api.screen_width)();
            let h = (self.api.screen_height)();
            let panel_h = self.api.panel_height_compat();
            LayoutMetrics::compute(w, h, panel_h)
        }
    }

    fn persist_config(&self) {
        let cfg = AppConfig {
            default_save_dir: self.save_dir.clone(),
            quick_save: self.quick_save,
        };
        if let Err(e) = cfg.save(&self.config_dir) {
            warn!(error = %e, "failed to persist config.json");
        }
    }

    fn on_init(&mut self) {
        info!("EVT_INIT received");
        let m = self.metrics();
        let panel_h = unsafe { self.api.panel_height_compat() };
        info!(
            width = m.w,
            height = m.h,
            panel_height = panel_h,
            title_font_px = m.title_font_px,
            body_font_px = m.body_font_px,
            btn_h = m.btn_h,
            "screen metrics"
        );
        self.open_fonts(m.title_font_px, m.body_font_px);
        self.bring_up_wifi();

        let fallback = default_pocketbook_save_dir();
        let cfg = AppConfig::load_or_default(&self.config_dir, fallback);
        self.save_dir = cfg.default_save_dir;
        self.quick_save = cfg.quick_save;
        info!(
            save_dir = %self.save_dir.display(),
            quick_save = self.quick_save,
            "loaded configuration"
        );

        let model = self.query_device_model();
        self.alias = format!("PB-{model}");
        self.local_ip = detect_local_ipv4();
        info!(alias = %self.alias, local_ip = %self.local_ip, "detected device info");

        if let Err(e) = storage::ensure_save_dir(&self.save_dir) {
            warn!(error = %e, dir = %self.save_dir.display(), "could not create save directory");
        }

        let mut opts = ReceiverOptions::new(
            self.alias.clone(),
            model,
            self.save_dir.clone(),
            self.config_dir.clone(),
        );
        opts.port = DEFAULT_PORT;
        opts.advertise_ip = Some(self.local_ip);
        opts.quick_save_default = self.quick_save;

        match receiver::start_worker(opts) {
            Ok(handle) => {
                self.port = handle.listen_port;
                self.status = "Ready".to_string();
                self.worker = Some(handle);
            }
            Err(e) => {
                error!(error = %e, "failed to start receiver worker");
                self.view = ViewState::Notice {
                    title: "Startup Error".to_string(),
                    message: e.to_string(),
                };
            }
        }

        self.schedule_poll_timer();
        self.draw_full();
    }

    fn open_fonts(&mut self, title_px: c_int, body_px: c_int) {
        let primary = CString::new("LiberationSans").ok();
        let fallback = CString::new("default").ok();
        unsafe {
            if let Some(ref name) = primary {
                self.font_title = (self.api.open_font)(name.as_ptr(), title_px, 1);
                self.font_body = (self.api.open_font)(name.as_ptr(), body_px, 1);
            }
            if self.font_title.is_null() {
                if let Some(ref fb) = fallback {
                    self.font_title = (self.api.open_font)(fb.as_ptr(), title_px, 1);
                }
            }
            if self.font_body.is_null() {
                if let Some(ref fb) = fallback {
                    self.font_body = (self.api.open_font)(fb.as_ptr(), body_px, 1);
                }
            }
        }
        info!(
            title_loaded = !self.font_title.is_null(),
            body_loaded = !self.font_body.is_null(),
            "fonts initialized"
        );
    }

    fn close_fonts(&mut self) {
        unsafe {
            if !self.font_title.is_null() {
                (self.api.close_font)(self.font_title);
                self.font_title = ptr::null_mut();
            }
            if !self.font_body.is_null() {
                (self.api.close_font)(self.font_body);
                self.font_body = ptr::null_mut();
            }
        }
    }

    fn bring_up_wifi(&mut self) {
        unsafe {
            if let Some(wifi_power) = self.api.wifi_power {
                let _ = wifi_power(1);
            }
            if let Some(net_connect2) = self.api.net_connect2 {
                let _ = net_connect2(ptr::null(), 0);
            } else if let Some(net_connect) = self.api.net_connect {
                let _ = net_connect(ptr::null());
            }
            if let Some(keep_network) = self.api.keep_network {
                let _ = keep_network();
            }
            if let Some(set_auto_off) = self.api.set_auto_power_off {
                set_auto_off(0);
            }
            if let Some(query) = self.api.query_network {
                let state = query();
                info!(network_state = state, "queried PocketBook network state");
            }
        }
    }

    fn query_device_model(&self) -> String {
        if let Some(get_model) = self.api.get_device_model {
            let ptr = unsafe { get_model() };
            if !ptr.is_null() {
                if let Ok(s) = unsafe { CStr::from_ptr(ptr) }.to_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
        "PocketBook".to_string()
    }

    fn record_saved_file(&mut self, path: &Path) {
        if is_book_file(path) {
            let dir = path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.save_dir.clone());
            if !self.pending_scan_dirs.contains(&dir) {
                self.pending_scan_dirs.push(dir);
            }
        } else {
            debug!(path = %path.display(), "ignoring non-book file for library scan");
        }
    }

    fn flush_pending_scans(&mut self) {
        let dirs: Vec<PathBuf> = self.pending_scan_dirs.drain(..).collect();
        for dir in dirs {
            unsafe { self.api.trigger_library_scan(&dir) };
        }
    }

    fn schedule_poll_timer(&self) {
        if self.exiting {
            return;
        }
        if let Ok(name) = CString::new("pocketsend_poll") {
            unsafe {
                (self.api.set_weak_timer)(name.as_ptr(), poll_timer_cb, POLL_INTERVAL_MS);
            }
        }
    }

    fn poll_events(&mut self) {
        if self.exiting {
            return;
        }
        let mut need_full_draw = false;
        let mut progress_dirty = false;

        let events: Vec<UiEvent> = match self.worker.as_mut() {
            Some(worker) => {
                let mut buf = Vec::new();
                while let Ok(ev) = worker.ui_rx.try_recv() {
                    buf.push(ev);
                }
                buf
            }
            None => Vec::new(),
        };

        for ev in events {
            match ev {
                UiEvent::Listening {
                    alias, ip, port, ..
                } => {
                    self.alias = alias;
                    self.local_ip = ip;
                    self.port = port;
                    self.status = "Listening".to_string();
                    need_full_draw = true;
                }
                UiEvent::NetworkStatus(msg) => {
                    self.status = msg;
                    need_full_draw = true;
                }
                UiEvent::IncomingRequest {
                    sender_alias,
                    files,
                    total_bytes,
                    responder,
                } => {
                    self.view = ViewState::IncomingRequest {
                        sender_alias,
                        files,
                        total_bytes,
                        responder,
                        save_dir: self.save_dir.clone(),
                    };
                    need_full_draw = true;
                }
                UiEvent::TransferStarted { total_bytes, .. } => {
                    self.throttler.reset_progress();
                    self.view = ViewState::Receiving {
                        file_name: "Preparing...".to_string(),
                        received: 0,
                        total: total_bytes,
                        percent: 0,
                    };
                    need_full_draw = true;
                }
                UiEvent::TransferProgress {
                    file_name,
                    session_bytes_received,
                    session_total_bytes,
                    ..
                } => {
                    let pct = progress_percent(session_bytes_received, session_total_bytes);
                    self.view = ViewState::Receiving {
                        file_name,
                        received: session_bytes_received,
                        total: session_total_bytes,
                        percent: pct,
                    };
                    if self.throttler.should_draw_progress(Instant::now(), pct) {
                        progress_dirty = true;
                    }
                }
                UiEvent::FileSaved { path } => {
                    self.record_saved_file(&path);
                }
                UiEvent::TransferComplete {
                    files_saved,
                    save_dir,
                } => {
                    self.throttler.reset_progress();
                    self.flush_pending_scans();
                    self.view = ViewState::Notice {
                        title: "Transfer Complete".to_string(),
                        message: format!("Saved {files_saved} file(s) to {}", save_dir.display()),
                    };
                    need_full_draw = true;
                }
                UiEvent::TransferCancelled => {
                    self.throttler.reset_progress();
                    self.flush_pending_scans();
                    self.status = "Transfer cancelled".to_string();
                    self.view = ViewState::Idle;
                    need_full_draw = true;
                }
                UiEvent::Error(msg) => {
                    self.throttler.reset_progress();
                    self.view = ViewState::Notice {
                        title: "Error".to_string(),
                        message: msg,
                    };
                    need_full_draw = true;
                }
            }
        }

        if need_full_draw {
            self.draw_full();
        } else if progress_dirty {
            self.draw_progress_partial();
        }

        self.schedule_poll_timer();
    }

    fn handle_pointer_up(&mut self, x: c_int, y: c_int) {
        if self.buttons.exit.is_some_and(|r| r.contains(x, y)) {
            unsafe { self.api.close_app_compat() };
            return;
        }
        if self.buttons.prev_page.is_some_and(|r| r.contains(x, y)) {
            self.handle_picker_page(false);
            return;
        }
        if self.buttons.next_page.is_some_and(|r| r.contains(x, y)) {
            self.handle_picker_page(true);
            return;
        }
        let clicked_row = self
            .buttons
            .list_rows
            .iter()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, act)| match act {
                ListRowAction::GoUp => None,
                ListRowAction::Enter(p) => Some(p.clone()),
            });
        if let Some(action) = clicked_row {
            self.handle_picker_row(action);
            return;
        }
        if self.buttons.tertiary.is_some_and(|r| r.contains(x, y)) {
            self.trigger_tertiary_action();
            return;
        }
        if self.buttons.primary.is_some_and(|r| r.contains(x, y)) {
            self.trigger_primary_action();
            return;
        }
        if self.buttons.secondary.is_some_and(|r| r.contains(x, y)) {
            self.trigger_secondary_action();
        }
    }

    fn handle_picker_page(&mut self, forward: bool) {
        let changed = match &mut self.view {
            ViewState::FolderPicker { browser, .. } => {
                if forward {
                    browser.next_page()
                } else {
                    browser.prev_page()
                }
            }
            _ => false,
        };
        if changed {
            self.draw_full();
        }
    }

    fn handle_picker_row(&mut self, target: Option<PathBuf>) {
        let changed = match &mut self.view {
            ViewState::FolderPicker { browser, .. } => match target {
                None => browser.go_up(),
                Some(path) => browser.enter(&path),
            },
            _ => false,
        };
        if changed {
            self.draw_full();
        }
    }

    fn handle_key(&mut self, key: c_int) {
        match key {
            IV_KEY_OK => self.trigger_primary_action(),
            IV_KEY_PREV => self.handle_picker_page(false),
            IV_KEY_NEXT => self.handle_picker_page(true),
            IV_KEY_BACK => {
                if matches!(self.view, ViewState::Idle) {
                    unsafe { self.api.close_app_compat() };
                } else {
                    self.trigger_secondary_action();
                }
            }
            IV_KEY_HOME => unsafe { self.api.close_app_compat() },
            _ => {}
        }
    }

    fn trigger_tertiary_action(&mut self) {
        let page_size = self.metrics().browser_page_size();
        match std::mem::replace(&mut self.view, ViewState::Idle) {
            ViewState::Idle => {
                let browser = FolderBrowser::open_roots(
                    pocketbook_storage_roots(),
                    &self.save_dir,
                    page_size,
                );
                self.view = ViewState::FolderPicker {
                    mode: PickerMode::SetDefault,
                    browser,
                };
                self.draw_full();
            }
            ViewState::IncomingRequest {
                sender_alias,
                files,
                total_bytes,
                responder,
                save_dir,
            } => {
                let browser = FolderBrowser::open_roots(
                    pocketbook_storage_roots(),
                    &save_dir,
                    page_size,
                );
                self.view = ViewState::FolderPicker {
                    mode: PickerMode::ForTransfer {
                        sender_alias,
                        files,
                        total_bytes,
                        responder,
                        original_save_dir: save_dir,
                    },
                    browser,
                };
                self.draw_full();
            }
            other => {
                self.view = other;
            }
        }
    }

    fn trigger_primary_action(&mut self) {
        match std::mem::replace(&mut self.view, ViewState::Idle) {
            ViewState::Idle => {
                if let Some(ref w) = self.worker {
                    self.quick_save = w.control.toggle_quick_save();
                } else {
                    self.quick_save = !self.quick_save;
                }
                self.persist_config();
                self.view = ViewState::Idle;
                self.draw_full();
            }
            ViewState::IncomingRequest {
                responder,
                save_dir,
                ..
            } => {
                if responder.is_closed() {
                    self.status = "Request timed out".to_string();
                } else {
                    let _ = responder.send(ApprovalDecision::accept_to(save_dir));
                    self.status = "Accepted transfer".to_string();
                }
                self.draw_full();
            }
            ViewState::FolderPicker { mode, browser } => {
                let Some(chosen) = browser.current_dir().map(Path::to_path_buf) else {
                    // Stay on storage selector until user picks SD Card or Internal.
                    self.view = ViewState::FolderPicker { mode, browser };
                    return;
                };
                match mode {
                    PickerMode::SetDefault => {
                        match storage::ensure_save_dir(&chosen) {
                            Ok(canon) => {
                                self.save_dir = canon.clone();
                                if let Some(ref w) = self.worker {
                                    w.control.set_default_save_dir(canon);
                                }
                                self.persist_config();
                                self.status = "Default folder updated".to_string();
                            }
                            Err(e) => {
                                self.status = format!("Folder error: {e}");
                            }
                        }
                        self.view = ViewState::Idle;
                    }
                    PickerMode::ForTransfer {
                        sender_alias,
                        files,
                        total_bytes,
                        responder,
                        ..
                    } => {
                        if responder.is_closed() {
                            self.status = "Request timed out".to_string();
                            self.view = ViewState::Idle;
                        } else {
                            self.view = ViewState::IncomingRequest {
                                sender_alias,
                                files,
                                total_bytes,
                                responder,
                                save_dir: chosen,
                            };
                        }
                    }
                }
                self.draw_full();
            }
            ViewState::Receiving { .. } => {
                if let Some(ref w) = self.worker {
                    w.control.request_cancel_active();
                }
                self.status = "Cancelling...".to_string();
                self.draw_full();
            }
            ViewState::Notice { .. } => {
                self.status = "Listening".to_string();
                self.draw_full();
            }
        }
    }

    fn trigger_secondary_action(&mut self) {
        match std::mem::replace(&mut self.view, ViewState::Idle) {
            ViewState::IncomingRequest { responder, .. } => {
                let _ = responder.send(ApprovalDecision::Reject);
                self.status = "Rejected transfer".to_string();
                self.draw_full();
            }
            ViewState::FolderPicker { mode, .. } => {
                match mode {
                    PickerMode::SetDefault => {
                        self.view = ViewState::Idle;
                    }
                    PickerMode::ForTransfer {
                        sender_alias,
                        files,
                        total_bytes,
                        responder,
                        original_save_dir,
                    } => {
                        if responder.is_closed() {
                            self.status = "Request timed out".to_string();
                            self.view = ViewState::Idle;
                        } else {
                            self.view = ViewState::IncomingRequest {
                                sender_alias,
                                files,
                                total_bytes,
                                responder,
                                save_dir: original_save_dir,
                            };
                        }
                    }
                }
                self.draw_full();
            }
            ViewState::Receiving { .. } => {
                if let Some(ref w) = self.worker {
                    w.control.request_cancel_active();
                }
                self.status = "Cancelling...".to_string();
                self.draw_full();
            }
            ViewState::Notice { .. } => {
                self.status = "Listening".to_string();
                self.draw_full();
            }
            ViewState::Idle => {
                self.view = ViewState::Idle;
            }
        }
    }

    fn on_exit(&mut self) {
        if self.exiting {
            return;
        }
        info!("EVT_EXIT received; shutting down worker");
        self.exiting = true;
        unsafe {
            self.api.clear_poll_timer();
        }
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown_and_join(SHUTDOWN_TIMEOUT);
            let mut saved_paths = Vec::new();
            while let Ok(ev) = worker.ui_rx.try_recv() {
                if let UiEvent::FileSaved { path } = ev {
                    saved_paths.push(path);
                }
            }
            for path in saved_paths {
                self.record_saved_file(&path);
            }
        }
        self.flush_pending_scans();
        let _ = storage::cleanup_part_files(&self.save_dir);
        unsafe {
            if let Some(set_auto_off) = self.api.set_auto_power_off {
                set_auto_off(1);
            }
        }
        self.close_fonts();
    }

    fn draw_text(&self, rect: Rect, text: &str, font: *mut c_void, color: c_int, flags: c_int) {
        let Ok(cstr) = CString::new(text.replace('\0', "")) else {
            return;
        };
        unsafe {
            if !font.is_null() {
                (self.api.set_font)(font, color);
            }
            (self.api.draw_text_rect)(rect.x, rect.y, rect.w, rect.h, cstr.as_ptr(), flags);
        }
    }

    fn draw_button(&self, rect: Rect, label: &str) {
        unsafe {
            (self.api.fill_area)(rect.x, rect.y, rect.w, rect.h, WHITE);
            self.api.draw_rect_compat(rect.x, rect.y, rect.w, rect.h, BLACK);
        }
        self.draw_text(
            rect,
            label,
            self.font_body,
            BLACK,
            ALIGN_CENTER | VALIGN_MIDDLE,
        );
    }

    fn draw_full(&mut self) {
        if !self.throttler.can_draw_state_change(Instant::now()) {
            return;
        }

        let m = self.metrics();

        unsafe {
            (self.api.clear_screen)();
        }

        self.buttons = Buttons::default();
        self.progress_text_rect = None;
        self.progress_bar_rect = None;

        // Compact header anchored below PocketBook's top system panel.
        self.draw_text(
            Rect {
                x: m.pad,
                y: m.top_y,
                w: m.inner_w,
                h: m.header_h,
            },
            "pocketsend",
            self.font_title,
            BLACK,
            ALIGN_LEFT | VALIGN_MIDDLE,
        );
        unsafe {
            (self.api.fill_area)(m.pad, m.top_y + m.header_h + 4, m.inner_w, 2, BLACK);
        }

        match &self.view {
            ViewState::Idle => {
                let exit = Rect {
                    x: m.pad,
                    y: m.bottom_y - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };
                let primary = Rect {
                    x: m.pad,
                    y: exit.y - m.btn_gap - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };
                let folder_btn = Rect {
                    x: m.pad,
                    y: primary.y - m.btn_gap - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };

                let info = format!(
                    "Alias: {}\nAddress: {}:{}\nSave dir: {}\nStatus: {}\nQuick Save: {}",
                    self.alias,
                    self.local_ip,
                    self.port,
                    self.save_dir.display(),
                    self.status,
                    if self.quick_save { "ON" } else { "OFF" },
                );
                let info_h = (folder_btn.y - m.content_top - 12).max(80);
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: m.content_top,
                        w: m.inner_w,
                        h: info_h,
                    },
                    &info,
                    self.font_body,
                    BLACK,
                    ALIGN_LEFT | VALIGN_TOP,
                );

                let qs_label = if self.quick_save {
                    "Quick Save: ON"
                } else {
                    "Quick Save: OFF"
                };
                self.draw_button(folder_btn, "Change Default Folder");
                self.draw_button(primary, qs_label);
                self.draw_button(exit, "Exit");
                self.buttons.tertiary = Some(folder_btn);
                self.buttons.primary = Some(primary);
                self.buttons.exit = Some(exit);
            }
            ViewState::IncomingRequest {
                sender_alias,
                files,
                total_bytes,
                save_dir,
                ..
            } => {
                let half_w = (m.inner_w - m.btn_gap) / 2;
                let accept = Rect {
                    x: m.pad,
                    y: m.bottom_y - m.btn_h,
                    w: half_w,
                    h: m.btn_h,
                };
                let reject = Rect {
                    x: m.pad + half_w + m.btn_gap,
                    y: m.bottom_y - m.btn_h,
                    w: half_w,
                    h: m.btn_h,
                };
                let change_folder = Rect {
                    x: m.pad,
                    y: accept.y - m.btn_gap - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };

                let mut text = format!(
                    "Incoming from {sender_alias}\n{} file(s) - {}\nSave to: {}\n\n",
                    files.len(),
                    format_bytes(*total_bytes),
                    save_dir.display()
                );
                for f in files.iter().take(5) {
                    text.push_str(&format!("- {} ({})\n", f.file_name, format_bytes(f.size)));
                }
                if files.len() > 5 {
                    text.push_str(&format!("...and {} more\n", files.len() - 5));
                }
                let info_h = (change_folder.y - m.content_top - 12).max(80);
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: m.content_top,
                        w: m.inner_w,
                        h: info_h,
                    },
                    &text,
                    self.font_body,
                    BLACK,
                    ALIGN_LEFT | VALIGN_TOP,
                );

                self.draw_button(change_folder, "Change Folder");
                self.draw_button(accept, "Accept");
                self.draw_button(reject, "Reject");
                self.buttons.tertiary = Some(change_folder);
                self.buttons.primary = Some(accept);
                self.buttons.secondary = Some(reject);
            }
            ViewState::FolderPicker { mode, browser } => {
                let subtitle = if browser.current_dir().is_none() {
                    "Select Storage"
                } else {
                    match mode {
                        PickerMode::SetDefault => "Default Save Folder",
                        PickerMode::ForTransfer { .. } => "Save Transfer To",
                    }
                };
                let sub_h = m.title_font_px + 6;
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: m.content_top,
                        w: m.inner_w,
                        h: sub_h,
                    },
                    subtitle,
                    self.font_title,
                    BLACK,
                    ALIGN_LEFT | VALIGN_MIDDLE,
                );

                let cur_label = match browser.current_dir() {
                    Some(dir) => dir.display().to_string(),
                    None => "Choose SD Card or Internal storage".to_string(),
                };
                let path_y = m.content_top + sub_h + 4;
                let path_h = m.body_font_px + 10;
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: path_y,
                        w: m.inner_w,
                        h: path_h,
                    },
                    &cur_label,
                    self.font_body,
                    DGRAY,
                    ALIGN_LEFT | VALIGN_MIDDLE,
                );

                let confirm_y = m.bottom_y - m.btn_h;
                let page_y = confirm_y - m.btn_gap - m.page_bar_h;
                let list_bottom = if browser.total_pages() > 1 {
                    page_y - 8
                } else {
                    confirm_y - m.btn_gap
                };

                let mut y = path_y + path_h + 10;

                if browser.can_go_up() && y + m.row_h <= list_bottom {
                    let row = Rect {
                        x: m.pad,
                        y,
                        w: m.inner_w,
                        h: m.row_h,
                    };
                    let up_label = if browser.is_at_root_boundary() {
                        ".. (Switch Storage)"
                    } else {
                        ".. (Parent Folder)"
                    };
                    self.draw_list_row(row, up_label);
                    self.buttons.list_rows.push((row, ListRowAction::GoUp));
                    y += m.row_h + m.row_gap;
                }

                let is_storage_list = browser.current_dir().is_none();
                for dir in browser.page_entries() {
                    if y + m.row_h > list_bottom {
                        break;
                    }
                    let label = if is_storage_list {
                        format_storage_root_label(dir)
                    } else {
                        let name = dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        format!("> {name}")
                    };
                    let row = Rect {
                        x: m.pad,
                        y,
                        w: m.inner_w,
                        h: m.row_h,
                    };
                    self.draw_list_row(row, &label);
                    self.buttons
                        .list_rows
                        .push((row, ListRowAction::Enter(dir.clone())));
                    y += m.row_h + m.row_gap;
                }

                if browser.page_entries().is_empty() && !is_storage_list {
                    self.draw_text(
                        Rect {
                            x: m.pad,
                            y,
                            w: m.inner_w,
                            h: m.row_h,
                        },
                        "(No subfolders)",
                        self.font_body,
                        DGRAY,
                        ALIGN_LEFT | VALIGN_MIDDLE,
                    );
                }

                if browser.total_pages() > 1 {
                    let nav_w = (m.inner_w / 4).clamp(90, 120);
                    let prev_rect = Rect {
                        x: m.pad,
                        y: page_y,
                        w: nav_w,
                        h: m.page_bar_h,
                    };
                    let next_rect = Rect {
                        x: m.pad + m.inner_w - nav_w,
                        y: page_y,
                        w: nav_w,
                        h: m.page_bar_h,
                    };
                    let page_text = format!("Page {}/{}", browser.page() + 1, browser.total_pages());
                    self.draw_button(prev_rect, "Prev");
                    self.draw_text(
                        Rect {
                            x: m.pad + nav_w,
                            y: page_y,
                            w: m.inner_w - nav_w * 2,
                            h: m.page_bar_h,
                        },
                        &page_text,
                        self.font_body,
                        BLACK,
                        ALIGN_CENTER | VALIGN_MIDDLE,
                    );
                    self.draw_button(next_rect, "Next");
                    self.buttons.prev_page = Some(prev_rect);
                    self.buttons.next_page = Some(next_rect);
                }

                let confirm_label = if is_storage_list {
                    "Pick a Storage"
                } else {
                    match mode {
                        PickerMode::SetDefault => "Set as Default",
                        PickerMode::ForTransfer { .. } => "Use Folder",
                    }
                };
                let half_w = (m.inner_w - m.btn_gap) / 2;
                let confirm = Rect {
                    x: m.pad,
                    y: confirm_y,
                    w: half_w,
                    h: m.btn_h,
                };
                let cancel = Rect {
                    x: m.pad + half_w + m.btn_gap,
                    y: confirm_y,
                    w: half_w,
                    h: m.btn_h,
                };
                self.draw_button(confirm, confirm_label);
                self.draw_button(cancel, "Cancel");
                self.buttons.primary = Some(confirm);
                self.buttons.secondary = Some(cancel);
            }
            ViewState::Receiving {
                file_name,
                received,
                total,
                percent,
            } => {
                let text_rect = Rect {
                    x: m.pad,
                    y: m.content_top,
                    w: m.inner_w,
                    h: m.body_font_px * 5,
                };
                let info = format!(
                    "Receiving...\n{}\n{}%  ({} / {})",
                    file_name,
                    percent,
                    format_bytes(*received),
                    format_bytes(*total)
                );
                self.draw_text(
                    text_rect,
                    &info,
                    self.font_body,
                    BLACK,
                    ALIGN_LEFT | VALIGN_TOP,
                );

                let bar = Rect {
                    x: m.pad,
                    y: text_rect.y + text_rect.h + 12,
                    w: m.inner_w,
                    h: 30,
                };
                self.render_progress_bar(bar, *percent);
                self.progress_text_rect = Some(text_rect);
                self.progress_bar_rect = Some(bar);

                let cancel = Rect {
                    x: m.pad,
                    y: m.bottom_y - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };
                self.draw_button(cancel, "Cancel");
                self.buttons.primary = Some(cancel);
            }
            ViewState::Notice { title, message } => {
                let title_h = m.title_font_px + 10;
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: m.content_top,
                        w: m.inner_w,
                        h: title_h,
                    },
                    title,
                    self.font_title,
                    BLACK,
                    ALIGN_LEFT | VALIGN_MIDDLE,
                );
                let ok_btn = Rect {
                    x: m.pad,
                    y: m.bottom_y - m.btn_h,
                    w: m.inner_w,
                    h: m.btn_h,
                };
                let msg_y = m.content_top + title_h + 12;
                let msg_h = (ok_btn.y - msg_y - 16).max(60);
                self.draw_text(
                    Rect {
                        x: m.pad,
                        y: msg_y,
                        w: m.inner_w,
                        h: msg_h,
                    },
                    message,
                    self.font_body,
                    DGRAY,
                    ALIGN_LEFT | VALIGN_TOP,
                );
                self.draw_button(ok_btn, "OK");
                self.buttons.primary = Some(ok_btn);
            }
        }

        unsafe {
            (self.api.full_update)();
        }
    }

    fn draw_list_row(&self, rect: Rect, label: &str) {
        unsafe {
            (self.api.fill_area)(rect.x, rect.y, rect.w, rect.h, WHITE);
            self.api.draw_rect_compat(rect.x, rect.y, rect.w, rect.h, DGRAY);
        }
        self.draw_text(
            Rect {
                x: rect.x + 14,
                y: rect.y,
                w: rect.w - 28,
                h: rect.h,
            },
            label,
            self.font_body,
            BLACK,
            ALIGN_LEFT | VALIGN_MIDDLE,
        );
    }

    fn render_progress_bar(&self, bar: Rect, percent: u8) {
        let fill_w = ((bar.w - 4) * percent.min(100) as c_int) / 100;
        unsafe {
            (self.api.fill_area)(bar.x, bar.y, bar.w, bar.h, LGRAY);
            self.api.draw_rect_compat(bar.x, bar.y, bar.w, bar.h, BLACK);
            if fill_w > 0 {
                (self.api.fill_area)(bar.x + 2, bar.y + 2, fill_w, bar.h - 4, BLACK);
            }
        }
    }

    fn draw_progress_partial(&self) {
        if self.throttler.is_background() {
            return;
        }
        let ViewState::Receiving {
            file_name,
            received,
            total,
            percent,
        } = &self.view
        else {
            return;
        };
        let (Some(text_area), Some(bar)) = (self.progress_text_rect, self.progress_bar_rect) else {
            return;
        };

        unsafe {
            (self.api.fill_area)(text_area.x, text_area.y, text_area.w, text_area.h, WHITE);
        }
        let info = format!(
            "Receiving...\n{}\n{}%  ({} / {})",
            file_name,
            percent,
            format_bytes(*received),
            format_bytes(*total)
        );
        self.draw_text(
            text_area,
            &info,
            self.font_body,
            BLACK,
            ALIGN_LEFT | VALIGN_TOP,
        );
        self.render_progress_bar(bar, *percent);

        unsafe {
            self.api.partial_update_compat(
                text_area.x,
                text_area.y,
                text_area.w,
                (bar.y + bar.h) - text_area.y + 4,
            );
        }
    }
}

extern "C" fn poll_timer_cb() {
    APP.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(app) = guard.as_mut() {
                app.poll_events();
            }
        }
    });
}

extern "C" fn main_handler(ev_type: c_int, par1: c_int, par2: c_int) -> c_int {
    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return 0;
        };
        let Some(app) = guard.as_mut() else {
            return 0;
        };

        match ev_type {
            EVT_INIT => app.on_init(),
            EVT_SHOW | EVT_FOREGROUND => {
                if app.throttler.on_foreground() {
                    app.draw_full();
                }
            }
            EVT_BACKGROUND | EVT_HIDE => {
                app.throttler.set_background(true);
            }
            EVT_POINTERUP => app.handle_pointer_up(par1, par2),
            EVT_KEYPRESS => app.handle_key(par1),
            EVT_EXIT => app.on_exit(),
            _ => {}
        }
        0
    })
}

pub fn run(config_dir: PathBuf) {
    info!("loading InkView API");
    let api = match InkViewApi::load() {
        Ok(a) => a,
        Err(e) => {
            error!(error = %e, "InkView API load failed");
            return;
        }
    };

    let ink_view_main = api.ink_view_main;
    APP.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            *guard = Some(InkViewApp::new(api, config_dir));
        }
    });

    info!("entering InkViewMain event loop");
    unsafe {
        ink_view_main(main_handler);
    }
    info!("InkViewMain returned");
}
