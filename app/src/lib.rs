//! ThinkpadFnCtrl tray companion.
//!
//! A tiny, dependency-free Windows tray application that talks to the
//! `ThinkpadFnCtrl` kernel driver (`\\.\ThinkpadFnCtrl`) to toggle the
//! Fn/Ctrl swap state of a ThinkPad X12 Detachable Gen 1 (20UV) keyboard.
//!
//! Design goals:
//!   * zero UI beyond a notification-area icon and its right-click menu;
//!   * no polling, no background threads, no async runtime, no external crates;
//!   * small binary and small working set (release build uses LTO + static CRT).

#![allow(clippy::missing_safety_doc)]
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};

// ===========================================================================
// Driver protocol (mirrors shared/thinkpad_fnctrl_ioctl.h)
// ===========================================================================

pub const FNC_DEVICE_PATH: &str = "\\\\.\\ThinkpadFnCtrl";
pub const FNC_STATUS_VERSION: u32 = 1;
pub const FNC_STATE_UNKNOWN: u32 = 0xFFFF_FFFF;

pub const IOCTL_FNC_GET_STATUS: u32 = ctl_code(0x22, 0x800, 0, 0);
pub const IOCTL_FNC_SET_SWAP: u32 = ctl_code(0x22, 0x801, 0, 0);
pub const IOCTL_FNC_REAPPLY: u32 = ctl_code(0x22, 0x802, 0, 0);

pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FncStatus {
    pub size: u32,
    pub version: u32,
    pub swap_enabled: u32,
    pub keyboard_present: u32,
    pub applied_ok: u32,
    pub applied_state: u32,
    pub last_status: u32,
    pub flags: u32,
}

impl FncStatus {
    pub const SIZE: usize = 32;

    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() < Self::SIZE {
            return Err("status block too short");
        }
        let word = |i: usize| -> u32 {
            u32::from_le_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]])
        };
        let status = FncStatus {
            size: word(0),
            version: word(1),
            swap_enabled: word(2),
            keyboard_present: word(3),
            applied_ok: word(4),
            applied_state: word(5),
            last_status: word(6),
            flags: word(7),
        };
        if status.size as usize != Self::SIZE {
            return Err("unexpected status block size");
        }
        if status.version != FNC_STATUS_VERSION {
            return Err("unsupported status block version");
        }
        Ok(status)
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        let words = [
            self.size,
            self.version,
            self.swap_enabled,
            self.keyboard_present,
            self.applied_ok,
            self.applied_state,
            self.last_status,
            self.flags,
        ];
        for (i, w) in words.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn enabled(&self) -> bool {
        self.swap_enabled != 0
    }

    pub fn present(&self) -> bool {
        self.keyboard_present != 0
    }

    pub fn applied(&self) -> bool {
        self.applied_ok != 0
    }
}

pub fn build_tooltip(
    driver_ok: bool,
    enabled: bool,
    present: bool,
    applied_ok: bool,
    last_status: u32,
) -> String {
    if !driver_ok {
        return "ThinkPad Fn/Ctrl 互换：驱动未运行\n请安装并启动 ThinkpadFnCtrl 驱动".to_string();
    }
    let state = if enabled { "已开启" } else { "已关闭" };
    let mut text = format!("ThinkPad Fn/Ctrl 互换：{}", state);
    if present {
        if enabled && !applied_ok {
            text.push_str(&format!("\n键盘已连接，但设置未生效（0x{:08X}）", last_status));
        } else {
            text.push_str("\n键盘：已连接");
        }
    } else if enabled {
        text.push_str("\n键盘未连接，连接后自动生效");
    } else {
        text.push_str("\n键盘未连接");
    }
    text
}

pub fn build_status_line(
    driver_ok: bool,
    enabled: bool,
    present: bool,
    applied_ok: bool,
    last_status: u32,
) -> String {
    if !driver_ok {
        return "驱动未运行（请先安装驱动）".to_string();
    }
    let state = if enabled { "互换已开启" } else { "互换已关闭" };
    if present {
        if enabled && !applied_ok {
            format!("{} · 键盘已连接，等待生效 (0x{:08X})", state, last_status)
        } else {
            format!("{} · 键盘已连接", state)
        }
    } else {
        format!("{} · 键盘未连接", state)
    }
}

pub fn driver_open_error_text(err: u32) -> String {
    format!(
        "无法打开驱动设备 \\\\.\\ThinkpadFnCtrl（Win32 错误 {}）。\n\n\
         请确认：\n\
         1. 已用管理员身份运行 install.ps1 安装驱动；\n\
         2. 服务 ThinkpadFnCtrl 正在运行（sc query ThinkpadFnCtrl）；\n\
         3. ThinkpadFnCtrl.sys 已完成签名（见 docs/SIGNING.md）。",
        err
    )
}

// ===========================================================================
// Win32 FFI (hand-written, no external crates)
// ===========================================================================

type Handle = isize;
type Bool = i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Msg {
    hwnd: Handle,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: Option<unsafe extern "system" fn(Handle, u32, usize, isize) -> isize>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Handle,
    h_icon: Handle,
    h_cursor: Handle,
    hbr_background: Handle,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: Handle,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: Handle,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: Handle,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: Guid,
    h_balloon_icon: Handle,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IconInfo {
    f_icon: Bool,
    x_hotspot: u32,
    y_hotspot: u32,
    hbm_mask: Handle,
    hbm_color: Handle,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: Handle) -> Bool;
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: Handle,
    ) -> Handle;
    fn DeviceIoControl(
        device: Handle,
        io_control_code: u32,
        in_buffer: *const c_void,
        in_buffer_size: u32,
        out_buffer: *mut c_void,
        out_buffer_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut c_void,
    ) -> Bool;
    fn CreateMutexW(attributes: *const c_void, initial_owner: Bool, name: *const u16) -> Handle;
    fn AttachConsole(process_id: u32) -> Bool;
    fn GetTickCount64() -> u64;
    fn GetStdHandle(std_handle: u32) -> Handle;
    fn GetConsoleMode(console: Handle, mode: *mut u32) -> Bool;
    fn WriteConsoleW(
        console: Handle,
        buffer: *const c_void,
        chars_to_write: u32,
        chars_written: *mut u32,
        reserved: *mut c_void,
    ) -> Bool;
    fn WriteFile(
        file: Handle,
        buffer: *const c_void,
        bytes_to_write: u32,
        bytes_written: *mut u32,
        overlapped: *mut c_void,
    ) -> Bool;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(wnd_class: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        param: *const c_void,
    ) -> Handle;
    fn DefWindowProcW(hwnd: Handle, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Handle, min: u32, max: u32) -> Bool;
    fn TranslateMessage(msg: *const Msg) -> Bool;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(exit_code: i32);
    fn DestroyWindow(hwnd: Handle) -> Bool;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn SetForegroundWindow(hwnd: Handle) -> Bool;
    fn PostMessageW(hwnd: Handle, msg: u32, w_param: usize, l_param: isize) -> Bool;
    fn GetCursorPos(point: *mut Point) -> Bool;
    fn CreatePopupMenu() -> Handle;
    fn AppendMenuW(menu: Handle, flags: u32, item_id: usize, text: *const u16) -> Bool;
    fn DestroyMenu(menu: Handle) -> Bool;
    fn TrackPopupMenuEx(
        menu: Handle,
        flags: u32,
        x: i32,
        y: i32,
        hwnd: Handle,
        params: *const c_void,
    ) -> i32;
    fn MessageBoxW(hwnd: Handle, text: *const u16, caption: *const u16, box_type: u32) -> i32;
    fn DestroyIcon(icon: Handle) -> Bool;
    fn GetSystemMetrics(index: i32) -> i32;
    fn CreateIconIndirect(icon_info: *const IconInfo) -> Handle;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> Bool;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateDIBSection(
        hdc: Handle,
        bitmap_info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: Handle,
        offset: u32,
    ) -> Handle;
    fn CreateBitmap(
        width: i32,
        height: i32,
        planes: u32,
        bit_count: u32,
        bits: *const c_void,
    ) -> Handle;
    fn DeleteObject(object: Handle) -> Bool;
    fn GetDC(hwnd: Handle) -> Handle;
    fn ReleaseDC(hwnd: Handle, hdc: Handle) -> i32;
}

// Win32 constants.
const WM_NULL: u32 = 0x0000;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_APP_TRAY: u32 = 0x8001;

const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIF_MESSAGE: u32 = 0x0001;
const NIF_ICON: u32 = 0x0002;
const NIF_TIP: u32 = 0x0004;

const MF_STRING: u32 = 0x0000;
const MF_GRAYED: u32 = 0x0001;
const MF_DISABLED: u32 = 0x0002;
const MF_CHECKED: u32 = 0x0008;
const MF_SEPARATOR: u32 = 0x0800;

const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_NONOTIFY: u32 = 0x0080;
const TPM_RETURNCMD: u32 = 0x0100;

const MB_OK: u32 = 0x0000;
const MB_ICONWARNING: u32 = 0x0030;

const SM_CXSMICON: i32 = 49;

const ERROR_ALREADY_EXISTS: u32 = 183;

const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const INVALID_HANDLE_VALUE: Handle = -1;

const MENU_ID_TOGGLE: usize = 1;
const MENU_ID_EXIT: usize = 2;

const TRAY_ICON_ID: u32 = 1;
const TRAY_WINDOW_CLASS: &str = "ThinkpadFnCtrlTrayWnd";

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ===========================================================================
// Driver client
// ===========================================================================

struct DriverClient {
    handle: Handle,
}

impl DriverClient {
    fn open() -> Result<Self, u32> {
        let path = to_wide(FNC_DEVICE_PATH);
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle == 0 {
            Err(unsafe { GetLastError() })
        } else {
            Ok(DriverClient { handle })
        }
    }

    fn ioctl(&self, code: u32, input: Option<&[u8]>, output: &mut [u8]) -> Result<u32, u32> {
        let mut returned = 0u32;
        let (in_ptr, in_len) = match input {
            Some(bytes) => (bytes.as_ptr() as *const c_void, bytes.len() as u32),
            None => (null(), 0),
        };
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                code,
                in_ptr,
                in_len,
                output.as_mut_ptr() as *mut c_void,
                output.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            Err(unsafe { GetLastError() })
        } else {
            Ok(returned)
        }
    }

    fn get_status(&self) -> Result<FncStatus, u32> {
        let mut buffer = [0u8; FncStatus::SIZE];
        let returned = self.ioctl(IOCTL_FNC_GET_STATUS, None, &mut buffer)?;
        if returned as usize != FncStatus::SIZE {
            return Err(1359); // ERROR_NO_MORE_ITEMS-ish: malformed response
        }
        FncStatus::parse(&buffer).map_err(|_| 13u32) // ERROR_INVALID_DATA
    }

    fn set_swap(&self, enabled: bool) -> Result<FncStatus, u32> {
        let value: u32 = if enabled { 1 } else { 0 };
        let mut output = [0u8; FncStatus::SIZE];
        let returned = self.ioctl(IOCTL_FNC_SET_SWAP, Some(&value.to_le_bytes()), &mut output)?;
        if returned as usize != FncStatus::SIZE {
            return Err(13);
        }
        FncStatus::parse(&output).map_err(|_| 13u32)
    }

    fn reapply(&self) -> Result<FncStatus, u32> {
        let mut output = [0u8; FncStatus::SIZE];
        let returned = self.ioctl(IOCTL_FNC_REAPPLY, None, &mut output)?;
        if returned as usize != FncStatus::SIZE {
            return Err(13);
        }
        FncStatus::parse(&output).map_err(|_| 13u32)
    }
}

impl Drop for DriverClient {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

// ===========================================================================
// Process-wide tray state (single UI thread, atomics avoid lock/borrow issues)
// ===========================================================================

static DRIVER_OK: AtomicBool = AtomicBool::new(false);
static SWAP_ENABLED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_PRESENT: AtomicBool = AtomicBool::new(false);
static APPLIED_OK: AtomicBool = AtomicBool::new(false);
static LAST_STATUS: AtomicU32 = AtomicU32::new(0);

static ICON_OFF: AtomicIsize = AtomicIsize::new(0);
static ICON_ON: AtomicIsize = AtomicIsize::new(0);
static HWND_MAIN: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_HOVER_REFRESH_MS: AtomicU64 = AtomicU64::new(0);

struct RefreshResult {
    changed: bool,
}

fn apply_status_atomics(status: &FncStatus) {
    DRIVER_OK.store(true, Ordering::Relaxed);
    SWAP_ENABLED.store(status.enabled(), Ordering::Relaxed);
    KEYBOARD_PRESENT.store(status.present(), Ordering::Relaxed);
    APPLIED_OK.store(status.applied(), Ordering::Relaxed);
    LAST_STATUS.store(status.last_status, Ordering::Relaxed);
}

fn refresh_status() -> RefreshResult {
    let old_driver = DRIVER_OK.load(Ordering::Relaxed);
    let old_enabled = SWAP_ENABLED.load(Ordering::Relaxed);
    let old_present = KEYBOARD_PRESENT.load(Ordering::Relaxed);
    let old_applied = APPLIED_OK.load(Ordering::Relaxed);
    let old_last = LAST_STATUS.load(Ordering::Relaxed);

    match DriverClient::open() {
        Ok(client) => match client.get_status() {
            Ok(status) => {
                apply_status_atomics(&status);
                let changed = !old_driver
                    || old_enabled != status.enabled()
                    || old_present != status.present()
                    || old_applied != status.applied()
                    || old_last != status.last_status;
                RefreshResult { changed }
            }
            Err(_) => {
                DRIVER_OK.store(false, Ordering::Relaxed);
                RefreshResult { changed: old_driver }
            }
        },
        Err(_) => {
            DRIVER_OK.store(false, Ordering::Relaxed);
            RefreshResult { changed: old_driver }
        }
    }
}

// ===========================================================================
// Tray icon rendering (16x16 logical pixel-art keycap scaled to the tray size)
// ===========================================================================

const GRID: usize = 16;

// Grid codes.
const PIX_TRANSPARENT: u8 = 0;
const PIX_BORDER: u8 = 1;
const PIX_FILL: u8 = 2;
const PIX_HIGHLIGHT: u8 = 3;
const PIX_GLYPH: u8 = 4;

// ARGB colours.
const COLOR_OFF_BORDER: u32 = 0xFF9AA3B2;
const COLOR_OFF_FILL: u32 = 0xFF444C5A;
const COLOR_OFF_HIGHLIGHT: u32 = 0xFF5B6575;
const COLOR_OFF_GLYPH: u32 = 0xFFF2F4F8;
const COLOR_ON_BORDER: u32 = 0xFF9CC9FF;
const COLOR_ON_FILL: u32 = 0xFF1B6FE8;
const COLOR_ON_HIGHLIGHT: u32 = 0xFF3F8CF5;
const COLOR_ON_GLYPH: u32 = 0xFFFFFFFF;

const GLYPH_F: [u8; 7] = [
    0b11111,
    0b10000,
    0b10000,
    0b11110,
    0b10000,
    0b10000,
    0b10000,
];

const GLYPH_C: [u8; 7] = [
    0b01111,
    0b10000,
    0b10000,
    0b10000,
    0b10000,
    0b10000,
    0b01111,
];

fn build_icon_grid(on: bool) -> [[u8; GRID]; GRID] {
    let mut grid = [[PIX_TRANSPARENT; GRID]; GRID];

    // Keycap body: 16 wide, 14 tall, with the four extreme corners cut.
    for y in 0..14usize {
        for x in 0..GRID {
            let cut_corner = (x == 0 || x == GRID - 1) && (y == 0 || y == 13);
            if cut_corner {
                continue;
            }
            let border = x == 0 || x == GRID - 1 || y == 0 || y == 13;
            grid[y][x] = if border {
                PIX_BORDER
            } else if y == 1 {
                PIX_HIGHLIGHT
            } else {
                PIX_FILL
            };
        }
    }

    // 5x7 glyph, horizontally centred (columns 5..=9), vertically at rows 3..=9.
    let glyph = if on { &GLYPH_C } else { &GLYPH_F };
    for (row, bits) in glyph.iter().enumerate() {
        for col in 0..5usize {
            if (bits >> (4 - col)) & 1 == 1 {
                grid[3 + row][5 + col] = PIX_GLYPH;
            }
        }
    }
    grid
}

/// Returns ARGB pixels (row-major, `size * size`) and the 1bpp transparency mask bytes.
fn render_icon_buffers(size: usize, on: bool) -> (Vec<u32>, Vec<u8>) {
    let grid = build_icon_grid(on);
    let mut pixels = vec![0u32; size * size];
    let mask_stride = ((size + 15) / 16) * 2;
    let mut mask = vec![0u8; mask_stride * size];

    for py in 0..size {
        for px in 0..size {
            let gx = px * GRID / size;
            let gy = py * GRID / size;
            let code = grid[gy][gx];
            if code == PIX_TRANSPARENT {
                mask[py * mask_stride + px / 8] |= 0x80 >> (px % 8);
                continue;
            }
            let (border, fill, highlight, glyph) = if on {
                (COLOR_ON_BORDER, COLOR_ON_FILL, COLOR_ON_HIGHLIGHT, COLOR_ON_GLYPH)
            } else {
                (COLOR_OFF_BORDER, COLOR_OFF_FILL, COLOR_OFF_HIGHLIGHT, COLOR_OFF_GLYPH)
            };
            pixels[py * size + px] = match code {
                PIX_BORDER => border,
                PIX_FILL => fill,
                PIX_HIGHLIGHT => highlight,
                PIX_GLYPH => glyph,
                _ => 0,
            };
        }
    }
    (pixels, mask)
}

fn create_tray_icon(size: usize, on: bool) -> Handle {
    if size < 16 || size > 256 {
        return 0;
    }
    let (pixels, mask) = render_icon_buffers(size, on);

    let bmi = BitmapInfo {
        header: BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: size as i32,
            bi_height: -(size as i32), // top-down
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: 0, // BI_RGB
            bi_size_image: 0,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        },
        colors: [0],
    };

    let hdc = unsafe { GetDC(0) };
    if hdc == 0 {
        return 0;
    }
    let mut bits: *mut c_void = null_mut();
    let hbm_color = unsafe { CreateDIBSection(hdc, &bmi, 0, &mut bits, 0, 0) };
    unsafe { ReleaseDC(0, hdc) };
    if hbm_color == 0 || bits.is_null() {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
    }

    let hbm_mask = unsafe { CreateBitmap(size as i32, size as i32, 1, 1, mask.as_ptr() as *const c_void) };
    if hbm_mask == 0 {
        unsafe { DeleteObject(hbm_color) };
        return 0;
    }

    let info = IconInfo {
        f_icon: 1,
        x_hotspot: 0,
        y_hotspot: 0,
        hbm_mask,
        hbm_color,
    };
    let icon = unsafe { CreateIconIndirect(&info) };
    unsafe {
        DeleteObject(hbm_mask);
        DeleteObject(hbm_color);
    }
    icon
}

fn current_icon() -> Handle {
    if DRIVER_OK.load(Ordering::Relaxed) && SWAP_ENABLED.load(Ordering::Relaxed) {
        ICON_ON.load(Ordering::Relaxed)
    } else {
        ICON_OFF.load(Ordering::Relaxed)
    }
}

fn fill_notify_icon_data(nid: &mut NotifyIconDataW, with_callback: bool) {
    *nid = unsafe { std::mem::zeroed() };
    nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
    nid.hwnd = HWND_MAIN.load(Ordering::Relaxed);
    nid.u_id = TRAY_ICON_ID;
    nid.u_flags = NIF_ICON | NIF_TIP | if with_callback { NIF_MESSAGE } else { 0 };
    nid.u_callback_message = WM_APP_TRAY;
    nid.h_icon = current_icon();
    let tooltip = build_tooltip(
        DRIVER_OK.load(Ordering::Relaxed),
        SWAP_ENABLED.load(Ordering::Relaxed),
        KEYBOARD_PRESENT.load(Ordering::Relaxed),
        APPLIED_OK.load(Ordering::Relaxed),
        LAST_STATUS.load(Ordering::Relaxed),
    );
    let wide: Vec<u16> = tooltip.encode_utf16().take(127).collect();
    nid.sz_tip[..wide.len()].copy_from_slice(&wide);
}

fn add_tray_icon() {
    if HWND_MAIN.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut nid = unsafe { std::mem::zeroed::<NotifyIconDataW>() };
    fill_notify_icon_data(&mut nid, true);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
}

fn remove_tray_icon() {
    if HWND_MAIN.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut nid = unsafe { std::mem::zeroed::<NotifyIconDataW>() };
    nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
    nid.hwnd = HWND_MAIN.load(Ordering::Relaxed);
    nid.u_id = TRAY_ICON_ID;
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn update_tray_icon() {
    if HWND_MAIN.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut nid = unsafe { std::mem::zeroed::<NotifyIconDataW>() };
    fill_notify_icon_data(&mut nid, false);
    let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    if ok == 0 {
        // Explorer may have restarted or the icon was not added yet.
        add_tray_icon();
    }
}

fn show_error(hwnd: Handle, text: &str) {
    let caption = to_wide("ThinkPad Fn/Ctrl");
    let body = to_wide(text);
    unsafe {
        MessageBoxW(hwnd, body.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONWARNING);
    }
}

// ===========================================================================
// Tray behaviour
// ===========================================================================

fn toggle_swap(hwnd: Handle) {
    let new_state = !SWAP_ENABLED.load(Ordering::Relaxed);
    match DriverClient::open() {
        Ok(client) => match client.set_swap(new_state) {
            Ok(status) => {
                apply_status_atomics(&status);
                update_tray_icon();
            }
            Err(err) => {
                show_error(hwnd, &format!("发送切换请求失败（Win32 错误 {}）。", err));
                refresh_status();
                update_tray_icon();
            }
        },
        Err(err) => {
            show_error(hwnd, &driver_open_error_text(err));
            refresh_status();
            update_tray_icon();
        }
    }
}

fn reapply_after_resume() {
    if let Ok(client) = DriverClient::open() {
        if let Ok(status) = client.reapply() {
            apply_status_atomics(&status);
            update_tray_icon();
            return;
        }
    }
    refresh_status();
    update_tray_icon();
}

fn show_menu(hwnd: Handle) {
    // Refresh before building the menu so state and presence are current.
    if refresh_status().changed {
        update_tray_icon();
    }

    let driver_ok = DRIVER_OK.load(Ordering::Relaxed);
    let enabled = SWAP_ENABLED.load(Ordering::Relaxed);
    let present = KEYBOARD_PRESENT.load(Ordering::Relaxed);
    let applied_ok = APPLIED_OK.load(Ordering::Relaxed);
    let last_status = LAST_STATUS.load(Ordering::Relaxed);

    let toggle_label = to_wide("互换 Fn 与 Ctrl");
    let status_label = to_wide(&build_status_line(driver_ok, enabled, present, applied_ok, last_status));
    let exit_label = to_wide("退出");

    unsafe {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let toggle_flags = if driver_ok {
            MF_STRING | if enabled { MF_CHECKED } else { 0 }
        } else {
            MF_STRING | MF_GRAYED
        };
        AppendMenuW(menu, toggle_flags, MENU_ID_TOGGLE, toggle_label.as_ptr());
        AppendMenuW(
            menu,
            MF_STRING | MF_DISABLED | MF_GRAYED,
            0,
            status_label.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, MENU_ID_EXIT, exit_label.as_ptr());

        let mut point = Point { x: 0, y: 0 };
        GetCursorPos(&mut point);
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenuEx(
            menu,
            TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            point.x,
            point.y,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);

        if command as usize == MENU_ID_TOGGLE {
            toggle_swap(hwnd);
        } else if command as usize == MENU_ID_EXIT {
            DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: Handle, msg: u32, w_param: usize, l_param: isize) -> isize {
    match msg {
        WM_APP_TRAY => {
            let event = (l_param as u32) & 0xFFFF;
            match event {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                WM_MOUSEMOVE => {
                    let now = GetTickCount64();
                    let last = LAST_HOVER_REFRESH_MS.load(Ordering::Relaxed);
                    if now.saturating_sub(last) >= 1500 {
                        LAST_HOVER_REFRESH_MS.store(now, Ordering::Relaxed);
                        if refresh_status().changed {
                            update_tray_icon();
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_POWERBROADCAST => {
            if w_param == PBT_APMRESUMEAUTOMATIC || w_param == PBT_APMRESUMESUSPEND {
                reapply_after_resume();
            }
            1
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            remove_tray_icon();
            PostQuitMessage(0);
            0
        }
        _ => {
            let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
            if taskbar_msg != 0 && msg == taskbar_msg {
                add_tray_icon();
                0
            } else {
                DefWindowProcW(hwnd, msg, w_param, l_param)
            }
        }
    }
}

fn run_tray() -> i32 {
    // Single instance.
    let mutex_name = to_wide("Local\\ThinkpadFnCtrlTrayMutex");
    let mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if mutex == 0 {
        return 1;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(mutex) };
        return 0;
    }

    let _ = refresh_status();

    let icon_size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as usize;
    let icon_off = create_tray_icon(icon_size, false);
    let icon_on = create_tray_icon(icon_size, true);
    if icon_off == 0 || icon_on == 0 {
        unsafe {
            if icon_off != 0 {
                DestroyIcon(icon_off);
            }
            if icon_on != 0 {
                DestroyIcon(icon_on);
            }
            CloseHandle(mutex);
        }
        return 1;
    }
    ICON_OFF.store(icon_off, Ordering::Relaxed);
    ICON_ON.store(icon_on, Ordering::Relaxed);

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = to_wide(TRAY_WINDOW_CLASS);
    let window_title = to_wide("ThinkpadFnCtrl");

    let wc = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as u32,
        style: 0,
        lpfn_wnd_proc: Some(wnd_proc),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: hinstance,
        h_icon: 0,
        h_cursor: 0,
        hbr_background: 0,
        lpsz_menu_name: null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: 0,
    };
    unsafe { RegisterClassExW(&wc) };

    let taskbar_created = {
        let name = to_wide("TaskbarCreated");
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    };
    TASKBAR_CREATED_MSG.store(taskbar_created, Ordering::Relaxed);

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            0, // hidden top-level window (receives broadcast messages)
            0,
            0,
            0,
            0,
            0,
            0,
            hinstance,
            null(),
        )
    };
    if hwnd == 0 {
        unsafe {
            DestroyIcon(ICON_OFF.load(Ordering::Relaxed));
            DestroyIcon(ICON_ON.load(Ordering::Relaxed));
            CloseHandle(mutex);
        }
        return 1;
    }
    HWND_MAIN.store(hwnd, Ordering::Relaxed);
    add_tray_icon();

    let mut msg = unsafe { std::mem::zeroed::<Msg>() };
    loop {
        let result = unsafe { GetMessageW(&mut msg, 0, 0, 0) };
        if result <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe {
        DestroyIcon(ICON_OFF.load(Ordering::Relaxed));
        DestroyIcon(ICON_ON.load(Ordering::Relaxed));
        CloseHandle(mutex);
    }
    0
}

// ===========================================================================
// Console output for CLI mode
// ===========================================================================

fn write_console_wide(console: Handle, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut written = 0u32;
    unsafe {
        WriteConsoleW(console, wide.as_ptr() as *const c_void, wide.len() as u32, &mut written, null_mut());
    }
}

fn console_write(text: &str) {
    unsafe {
        let mut handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle != 0 && handle != INVALID_HANDLE_VALUE {
            let mut mode = 0u32;
            if GetConsoleMode(handle, &mut mode) != 0 {
                write_console_wide(handle, text);
            } else {
                let mut written = 0u32;
                WriteFile(
                    handle,
                    text.as_ptr() as *const c_void,
                    text.len() as u32,
                    &mut written,
                    null_mut(),
                );
            }
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            let path = to_wide("CONOUT$");
            handle = CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                0,
            );
            if handle != INVALID_HANDLE_VALUE && handle != 0 {
                write_console_wide(handle, text);
                CloseHandle(handle);
            }
        }
    }
}

fn format_status(status: &FncStatus) -> String {
    let mut text = String::new();
    text.push_str("驱动: 已连接 (\\\\.\\ThinkpadFnCtrl)\n");
    text.push_str(&format!("键盘: {}\n", if status.present() { "已连接" } else { "未连接" }));
    text.push_str(&format!(
        "Fn/Ctrl 互换: {}\n",
        if status.enabled() { "已开启" } else { "已关闭" }
    ));
    text.push_str(&format!(
        "最近一次下发: {} (applied_state={}, last_status=0x{:08X})\n",
        if status.applied() { "成功" } else { "未成功/未连接" },
        if status.applied_state == FNC_STATE_UNKNOWN {
            "unknown".to_string()
        } else {
            status.applied_state.to_string()
        },
        status.last_status
    ));
    text
}

fn cli_usage(program: &str) -> String {
    format!(
        "{name} {version}\n\
         用法:\n\
         \x20 {program}                 启动托盘图标（默认）\n\
         \x20 {program} --status        查询驱动与键盘状态\n\
         \x20 {program} --on            开启 Fn/Ctrl 互换\n\
         \x20 {program} --off           关闭 Fn/Ctrl 互换\n\
         \x20 {program} --toggle        切换 Fn/Ctrl 互换\n\
         \x20 {program} --reapply       重新下发当前状态\n\
         \x20 {program} --version       显示版本\n",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        program = program
    )
}

fn run_cli(args: &[String]) -> Option<i32> {
    let program = args.first().map(String::as_str).unwrap_or("ThinkpadFnCtrlTray");
    let command = args.get(1).map(String::as_str)?;

    match command {
        "--help" | "-h" | "/?" => {
            console_write(&cli_usage(program));
            Some(0)
        }
        "--version" | "-V" => {
            console_write(&format!("{} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")));
            Some(0)
        }
        "--status" => Some(match DriverClient::open() {
            Ok(client) => match client.get_status() {
                Ok(status) => {
                    console_write(&format_status(&status));
                    0
                }
                Err(err) => {
                    console_write(&format!("读取状态失败（Win32 错误 {}）。\n", err));
                    3
                }
            },
            Err(err) => {
                console_write(&driver_open_error_text(err));
                console_write("\n");
                2
            }
        }),
        "--on" | "--off" | "--toggle" => Some(match DriverClient::open() {
            Ok(client) => {
                let target = match command {
                    "--on" => true,
                    "--off" => false,
                    _ => match client.get_status() {
                        Ok(status) => !status.enabled(),
                        Err(err) => {
                            console_write(&format!("读取状态失败（Win32 错误 {}）。\n", err));
                            return Some(3);
                        }
                    },
                };
                match client.set_swap(target) {
                    Ok(status) => {
                        console_write(&format_status(&status));
                        if status.enabled() != target {
                            console_write("警告: 驱动返回的状态与请求不一致。\n");
                        }
                        0
                    }
                    Err(err) => {
                        console_write(&format!("切换失败（Win32 错误 {}）。\n", err));
                        3
                    }
                }
            }
            Err(err) => {
                console_write(&driver_open_error_text(err));
                console_write("\n");
                2
            }
        }),
        "--reapply" => Some(match DriverClient::open() {
            Ok(client) => match client.reapply() {
                Ok(status) => {
                    console_write(&format_status(&status));
                    0
                }
                Err(err) => {
                    console_write(&format!("重新下发失败（Win32 错误 {}）。\n", err));
                    3
                }
            },
            Err(err) => {
                console_write(&driver_open_error_text(err));
                console_write("\n");
                2
            }
        }),
        _ => {
            console_write(&format!("未知参数: {}\n\n{}", command, cli_usage(program)));
            Some(64)
        }
    }
}

/// Entry point shared by the Windows binary and unit tests.
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = run_cli(&args) {
        return code;
    }
    run_tray()
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_driver_header() {
        // CTL_CODE(0x22, 0x800..0x802, METHOD_BUFFERED(0), FILE_ANY_ACCESS(0))
        assert_eq!(IOCTL_FNC_GET_STATUS, 0x0022_2000);
        assert_eq!(IOCTL_FNC_SET_SWAP, 0x0022_2004);
        assert_eq!(IOCTL_FNC_REAPPLY, 0x0022_2008);
    }

    #[test]
    fn struct_sizes_match_win32() {
        assert_eq!(std::mem::size_of::<FncStatus>(), 32);
        assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
        assert_eq!(std::mem::size_of::<WndClassExW>(), 80);
        assert_eq!(std::mem::size_of::<Msg>(), 48);
        assert_eq!(std::mem::size_of::<IconInfo>(), 32);
        assert_eq!(std::mem::size_of::<BitmapInfoHeader>(), 40);
        assert_eq!(std::mem::size_of::<Point>(), 8);
    }

    #[test]
    fn status_roundtrip_and_validation() {
        let status = FncStatus {
            size: 32,
            version: 1,
            swap_enabled: 1,
            keyboard_present: 1,
            applied_ok: 1,
            applied_state: 1,
            last_status: 0,
            flags: 0,
        };
        let bytes = status.to_bytes();
        assert_eq!(FncStatus::parse(&bytes).unwrap(), status);
        assert!(status.enabled() && status.present() && status.applied());

        let off = FncStatus {
            size: 32,
            version: 1,
            swap_enabled: 0,
            keyboard_present: 0,
            applied_ok: 0,
            applied_state: FNC_STATE_UNKNOWN,
            last_status: 0xC000_000E,
            flags: 0,
        };
        assert_eq!(FncStatus::parse(&off.to_bytes()).unwrap(), off);

        let mut bad = bytes;
        bad[0] = 31;
        assert!(FncStatus::parse(&bad).is_err());
        let mut bad_version = bytes;
        bad_version[4] = 2;
        assert!(FncStatus::parse(&bad_version).is_err());
        assert!(FncStatus::parse(&bytes[..31]).is_err());
    }

    #[test]
    fn tooltips_reflect_state() {
        assert!(build_tooltip(false, true, false, false, 2).contains("驱动未运行"));
        let on_present = build_tooltip(true, true, true, true, 0);
        assert!(on_present.contains("已开启"));
        assert!(on_present.contains("已连接"));
        let on_absent = build_tooltip(true, true, false, false, 0xC000_000E);
        assert!(on_absent.contains("连接后自动生效"));
        assert!(!on_absent.contains("未生效"));
        let on_failed = build_tooltip(true, true, true, false, 0xC000_0001);
        assert!(on_failed.contains("未生效"));
        assert!(on_failed.contains("C0000001"));
        let off = build_tooltip(true, false, true, false, 0);
        assert!(off.contains("已关闭"));
        assert!(!off.contains("未生效"));
        assert!(on_present.encode_utf16().count() < 128);
    }

    #[test]
    fn status_lines_reflect_state() {
        assert!(build_status_line(false, true, false, false, 2).contains("驱动未运行"));
        assert!(build_status_line(true, true, true, true, 0).contains("键盘已连接"));
        assert!(build_status_line(true, true, false, false, 0).contains("键盘未连接"));
        assert!(build_status_line(true, true, true, false, 0x1234).contains("等待生效"));
        assert!(build_status_line(true, false, true, true, 0).contains("互换已关闭"));
    }

    #[test]
    fn icon_buffers_are_valid() {
        for size in [16usize, 20, 24, 32] {
            for on in [false, true] {
                let (pixels, mask) = render_icon_buffers(size, on);
                assert_eq!(pixels.len(), size * size);
                let stride = ((size + 15) / 16) * 2;
                assert_eq!(mask.len(), stride * size);
                // Corners are transparent, centre is opaque.
                assert_eq!(pixels[0], 0);
                assert_eq!(pixels[size * size - 1], 0);
                assert_ne!(pixels[(size / 2) * size + size / 2], 0);
                // Mask bits correspond to transparent pixels (top-left is transparent).
                assert_ne!(mask[0] & 0x80, 0);
            }
        }
        // The two states differ visually (blue vs slate fills).
        let (off, _) = render_icon_buffers(16, false);
        let (on, _) = render_icon_buffers(16, true);
        assert_ne!(off, on);
        let grid_off = build_icon_grid(false);
        let grid_on = build_icon_grid(true);
        // Same keycap silhouette, different glyph.
        let count_glyph = |g: &[[u8; GRID]; GRID]| {
            g.iter().flatten().filter(|&&c| c == PIX_GLYPH).count()
        };
        assert!(count_glyph(&grid_off) > 10);
        assert!(count_glyph(&grid_on) > 10);
        assert_eq!(
            grid_off.iter().flatten().filter(|&&c| c == PIX_BORDER).count(),
            grid_on.iter().flatten().filter(|&&c| c == PIX_BORDER).count()
        );
        assert_eq!(
            grid_off.iter().flatten().filter(|&&c| c == PIX_TRANSPARENT).count(),
            grid_on.iter().flatten().filter(|&&c| c == PIX_TRANSPARENT).count()
        );
    }

    #[test]
    fn wide_conversion_is_nul_terminated() {
        let w = to_wide("Fn/Ctrl");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(w.len(), 8);
        assert_eq!(w[0], b'F' as u16);
    }
}
