//! 一块屏幕上的两层窗口：
//!
//! - 图标层：gpui 窗口，透明、横贯整个工作区、尺寸固定，鼠标永远穿透（`WS_EX_TRANSPARENT`）。
//! - 底板：原生小窗口，只有 dock 本体那么大，负责毛玻璃、圆角，并接收所有鼠标消息再转给图标层。
//!
//! 不能靠临时去掉 `WS_EX_TRANSPARENT` 让图标层自己接鼠标：实测真实鼠标只在图标中间接得住，在透明处
//! 会落回底板，悬停状态反复进出（`WindowFromPoint` 看不出来）。两层都不会被激活。
//!
//! 本模块的 `SetWindowPos`/`SetWindowLongPtrW` 会同步触发窗口过程。图标层的窗口过程属于 gpui，
//! 在 gpui 的 update 里调用会重入 panic；只有 [`Layers::place_plate`] 例外，它只动底板。

use std::{
    cell::Cell,
    ffi::c_void,
    rc::{Rc, Weak},
};

use flume::Sender;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
                DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
                DWMWINDOWATTRIBUTE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
            },
            Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC, InvalidateRect, MapWindowPoints},
        },
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::{
            Controls::MARGINS,
            Input::KeyboardAndMouse::{GetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, s, w},
};

use super::shell::Event;
use crate::config::Backdrop;

const PLATE_CLASS: PCWSTR = w!("MiniDockPlate");
/// `WM_MOUSELEAVE`，windows crate 把它放在 Controls 里且类型不同，这里直接写值
const WM_MOUSELEAVE: u32 = 0x02A3;

struct Shared {
    surface: HWND,
    plate: Cell<HWND>,
    /// 图标层窗口在屏幕上的位置
    frame: Cell<RECT>,
    plate_rect: Cell<RECT>,
    /// 鼠标在底板上，或在底板上按下后还没松开
    hovered: Cell<bool>,
    visible: Cell<bool>,
    theme: Cell<Option<(Backdrop, bool)>>,
    /// 纯色底板的颜色；毛玻璃时为黑色（在扩展边框里等于全透明）
    fill: Cell<COLORREF>,
    events: Sender<Event>,
}

/// 一块屏幕上的两层窗口。丢弃时销毁底板；图标层由 gpui 销毁。
pub struct Layers {
    shared: Rc<Shared>,
}

/// 从 gpui 窗口取 HWND。
pub fn hwnd(window: &gpui::Window) -> Option<HWND> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

impl Layers {
    /// 接管一个刚创建、尚未显示的 gpui 窗口。不能在 gpui 的 update 里调用。
    pub fn new(surface: HWND, frame: RECT, events: Sender<Event>) -> windows::core::Result<Self> {
        let shared = Rc::new(Shared {
            surface,
            plate: Cell::default(),
            frame: Cell::new(frame),
            plate_rect: Cell::default(),
            hovered: Cell::new(false),
            visible: Cell::new(false),
            theme: Cell::new(None),
            fill: Cell::new(COLORREF(0)),
            events,
        });
        let layers = Self { shared };
        layers.create_plate()?;
        layers.adopt_surface()?;
        Ok(layers)
    }

    fn create_plate(&self) -> windows::core::Result<()> {
        // SAFETY: 窗口类只注册一次（重复注册会失败，忽略即可）；Shared 的指针在底板销毁前有效
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(plate_proc),
                hInstance: instance,
                lpszClassName: PLATE_CLASS,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            });
            // 带 WS_THICKFRAME 才有 DWM 的阴影、圆角和背景材质；非客户区在 WM_NCCALCSIZE 里去掉
            let plate = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                PLATE_CLASS,
                w!("mini-dock"),
                WS_POPUP | WS_THICKFRAME,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                Some(Rc::as_ptr(&self.shared).cast()),
            )?;
            self.shared.plate.set(plate);
            DwmExtendFrameIntoClientArea(
                plate,
                &MARGINS {
                    cxLeftWidth: -1,
                    cxRightWidth: -1,
                    cyTopHeight: -1,
                    cyBottomHeight: -1,
                },
            )?;
            set_attribute(plate, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
            set_attribute(plate, DWMWA_TRANSITIONS_FORCEDISABLED, 1i32);
        }
        Ok(())
    }

    fn adopt_surface(&self) -> windows::core::Result<()> {
        let (surface, plate) = (self.shared.surface, self.shared.plate.get());
        // SAFETY: surface 是本线程的 gpui 窗口；子类持有一份 Shared 的引用，WM_NCDESTROY 时释放
        unsafe {
            // gpui 的 PopUp 带标题栏样式，换成纯 WS_POPUP，去掉系统的圆角、边框和阴影
            SetWindowLongPtrW(surface, GWL_STYLE, WS_POPUP.0 as isize);
            let ex_style = GetWindowLongPtrW(surface, GWL_EXSTYLE)
                | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT).0
                    as isize;
            SetWindowLongPtrW(surface, GWL_EXSTYLE, ex_style);
            SetLayeredWindowAttributes(surface, COLORREF(0), 255, LWA_ALPHA)?;
            set_attribute(surface, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND);
            set_attribute(surface, DWMWA_TRANSITIONS_FORCEDISABLED, 1i32);
            clear_accent(surface);
            // 归底板所有，系统会一直让它待在底板之上；但改所有者不会重排现有顺序，先摆好一次
            SetWindowLongPtrW(surface, GWLP_HWNDPARENT, plate.0 as isize);
            SetWindowPos(
                plate,
                Some(surface),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )?;

            let reference = Rc::into_raw(self.shared.clone()) as usize;
            if !SetWindowSubclass(surface, Some(surface_proc), 1, reference).as_bool() {
                drop(Rc::from_raw(reference as *const Shared));
                return Err(windows::core::Error::from_thread());
            }
        }
        self.shared.move_surface();
        Ok(())
    }

    /// 设置底板的材质和明暗，没变化时什么都不做。只动底板，可以在 gpui 渲染时调用。
    pub fn set_theme(&self, backdrop: Backdrop, dark: bool) {
        if self.shared.theme.replace(Some((backdrop, dark))) == Some((backdrop, dark)) {
            return;
        }
        let plate = self.shared.plate.get();
        let (material, fill) = match (backdrop, dark) {
            (Backdrop::Acrylic, _) => (DWMSBT_TRANSIENTWINDOW, COLORREF(0)),
            (Backdrop::Solid, true) => (DWMSBT_NONE, COLORREF(0x002B_2B2B)),
            (Backdrop::Solid, false) => (DWMSBT_NONE, COLORREF(0x00F3_F3F3)),
        };
        self.shared.fill.set(fill);
        set_attribute(plate, DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark));
        set_attribute(plate, DWMWA_SYSTEMBACKDROP_TYPE, material);
        // SAFETY: plate 是本线程的窗口。失焦时 DWM 会把毛玻璃退成纯色，底板永远不会被激活，
        // 所以主动告诉它“按激活态画”
        unsafe {
            SendMessageW(plate, WM_NCACTIVATE, Some(WPARAM(1)), None);
            let _ = InvalidateRect(Some(plate), None, true);
        }
    }

    /// 用来在 gpui 的 update 之外控制显隐和位置。
    pub fn handle(&self) -> LayersHandle {
        LayersHandle(Rc::downgrade(&self.shared))
    }

    /// 鼠标是否在 dock 上。这是悬停状态的唯一依据：gpui 的 `on_hover` 靠前后两帧对比，
    /// 鼠标一帧之内扫过时收不到“离开”。
    pub fn hovered(&self) -> bool {
        self.shared.hovered.get()
    }

    /// 让底板贴合图标：参数是图标层窗口内的逻辑坐标。
    ///
    /// 只动底板，可以在 gpui 渲染时调用。
    pub fn place_plate(&self, left: f32, right: f32, height: f32, scale: f32) {
        let frame = self.shared.frame.get();
        let rect = RECT {
            left: frame.left + (left * scale).round() as i32,
            right: frame.left + (right * scale).round() as i32,
            top: frame.bottom - (height * scale).round() as i32,
            bottom: frame.bottom,
        };
        if self.shared.plate_rect.replace(rect) == rect {
            return;
        }
        // SAFETY: plate 是本线程的窗口，它的窗口过程不会进入 gpui
        let moved = unsafe {
            SetWindowPos(
                self.shared.plate.get(),
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
            )
        };
        if let Err(error) = moved {
            log::error!("摆放底板失败：{error}");
        }
    }
}

/// [`Layers`] 的弱引用，可以带出 gpui 的 update。
pub struct LayersHandle(Weak<Shared>);

impl LayersHandle {
    /// 改图标层的位置和高度，底板会在下一次渲染时跟上。不能在 gpui 的 update 里调用。
    pub fn set_frame(&self, frame: RECT) {
        if let Some(shared) = self.0.upgrade()
            && shared.frame.replace(frame) != frame
        {
            shared.move_surface();
        }
    }

    /// 显示或隐藏整个 dock（例如给全屏程序让位）。不能在 gpui 的 update 里调用。
    pub fn set_visible(&self, visible: bool) {
        let Some(shared) = self.0.upgrade() else {
            return;
        };
        if shared.visible.replace(visible) == visible {
            return;
        }
        if !visible {
            shared.left();
        }
        let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        // SAFETY: 两个窗口都属于本线程
        unsafe {
            let _ = ShowWindow(shared.plate.get(), command);
            let _ = ShowWindow(shared.surface, command);
        }
    }
}

impl Drop for Layers {
    fn drop(&mut self) {
        // SAFETY: 先解除所有关系，免得销毁底板时系统连带销毁 gpui 的窗口
        unsafe {
            if IsWindow(Some(self.shared.surface)).as_bool() {
                SetWindowLongPtrW(self.shared.surface, GWLP_HWNDPARENT, 0);
            }
            if let Err(error) = DestroyWindow(self.shared.plate.get()) {
                log::warn!("销毁底板失败：{error}");
            }
        }
    }
}

impl Shared {
    fn move_surface(&self) {
        let frame = self.frame.get();
        // 跨屏时第一次移动会引发 WM_DPICHANGED，gpui 随即按建议矩形改尺寸，所以要再摆一次
        for _ in 0..2 {
            // SAFETY: surface 是本线程的窗口
            let moved = unsafe {
                SetWindowPos(
                    self.surface,
                    None,
                    frame.left,
                    frame.top,
                    frame.right - frame.left,
                    frame.bottom - frame.top,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )
            };
            if let Err(error) = moved {
                log::error!("摆放图标层失败：{error}");
            }
        }
    }

    /// 把底板收到的鼠标消息转给图标层。
    fn forward(&self, message: u32, wparam: WPARAM, lparam: LPARAM) {
        if !self.hovered.replace(true) {
            track_leave(self.plate.get());
        }
        let mut point = [point(lparam)];
        // SAFETY: 两个窗口都有效，point 是一个点
        unsafe {
            MapWindowPoints(Some(self.plate.get()), Some(self.surface), &mut point);
            let position = pack(point[0]);
            // 触屏点击没有先移动，补一个，放大的中心才对得上
            if message != WM_MOUSEMOVE {
                let _ = PostMessageW(Some(self.surface), WM_MOUSEMOVE, WPARAM(0), position);
            }
            let _ = PostMessageW(Some(self.surface), message, wparam, position);
        }
    }

    /// 鼠标离开了 dock。
    fn left(&self) {
        if self.hovered.replace(false) {
            // SAFETY: 只是投递消息
            unsafe {
                let _ = PostMessageW(Some(self.surface), WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
            }
            let _ = self.events.send(Event::PointerLeft);
        }
    }
}

/// 登记一次性的离开通知。鼠标此刻不在窗口上的话，系统会马上发一条。
fn track_leave(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: track.cbSize 已设好
    if let Err(error) = unsafe { TrackMouseEvent(&mut track) } {
        log::warn!("登记鼠标离开通知失败：{error}");
    }
}

extern "system" fn plate_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: WM_NCCREATE 的 lparam 是 CREATESTRUCTW，其中带着 Shared 的指针；
    // Layers 销毁底板之后才释放 Shared
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
        let Some(shared) = shared.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
            WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
            // 始终按激活态画，见 set_theme
            WM_NCACTIVATE => return DefWindowProcW(hwnd, message, WPARAM(1), LPARAM(-1)),
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: 1, y: 1 };
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let brush = CreateSolidBrush(shared.fill.get());
                FillRect(HDC(wparam.0 as *mut _), &rect, brush);
                let _ = DeleteObject(brush.into());
                return LRESULT(1);
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                shared.forward(message, wparam, lparam);
                return LRESULT(0);
            }
            // 按下后由图标层捕获鼠标，底板会因此收到离开；这时不算离开，等松开再重新判断
            WM_MOUSELEAVE if GetCapture() != shared.surface => shared.left(),
            WM_DISPLAYCHANGE => _ = shared.events.send(Event::Relayout),
            WM_SETTINGCHANGE => {
                let event = match SYSTEM_PARAMETERS_INFO_ACTION(wparam.0 as u32) {
                    SPI_SETCLIENTAREAANIMATION => Some(Event::SystemAnimation),
                    SPI_SETWORKAREA => Some(Event::Relayout),
                    _ => None,
                };
                if let Some(event) = event {
                    let _ = shared.events.send(event);
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

extern "system" fn surface_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    reference: usize,
) -> LRESULT {
    let shared = reference as *const Shared;
    // SAFETY: reference 来自 adopt_surface 的 Rc::into_raw，直到 WM_NCDESTROY 才释放
    unsafe {
        match message {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_NCDESTROY => drop(Rc::from_raw(shared)),
            // gpui 收到转发的移动后会给图标层登记离开通知，而鼠标从来不在图标层上，系统会立刻
            // 回一条离开。真正的离开以底板为准，见 Shared::left
            WM_MOUSELEAVE if (*shared).hovered.get() => return LRESULT(0),
            // 收到按下就说明鼠标在 dock 上。底板的离开消息可能抢先一步，这里以按下为准，
            // 否则下一帧会当成鼠标已离开而丢掉这次点击
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => (*shared).hovered.set(true),
            // 松开或捕获被抢走：底板的离开通知可能已经在按住期间用掉，重新登记
            WM_CAPTURECHANGED => track_leave((*shared).plate.get()),
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

fn set_attribute<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: T) {
    // SAFETY: 传入的是 value 的地址和它自己的大小
    let result = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            (&raw const value).cast(),
            size_of::<T>() as u32,
        )
    };
    if let Err(error) = result {
        log::warn!("DWM 属性 {} 设置失败：{error}", attribute.0);
    }
}

/// gpui 的 `Transparent` 背景会附带一层旧式 accent 渐变，在 Win11 上显示成一片染色的玻璃
/// （zed-industries/gpui#172）。图标层的透明靠交换链自己的 alpha，不需要它。
///
/// `SetWindowCompositionAttribute` 没有公开的头文件，只能按名字取；取不到就维持原样。
fn clear_accent(hwnd: HWND) {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        color: u32,
        animation: u32,
    }
    #[repr(C)]
    struct AttributeData {
        attribute: u32,
        data: *mut c_void,
        size: usize,
    }
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_DISABLED: u32 = 0;
    type SetAttribute = unsafe extern "system" fn(HWND, *mut AttributeData) -> BOOL;

    let mut policy = AccentPolicy {
        state: ACCENT_DISABLED,
        flags: 0,
        color: 0,
        animation: 0,
    };
    let mut data = AttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: (&raw mut policy).cast(),
        size: size_of::<AccentPolicy>(),
    };
    // SAFETY: user32 早已加载；函数签名与 gpui_windows 里的用法一致
    unsafe {
        let Some(set) = GetModuleHandleW(w!("user32.dll"))
            .ok()
            .and_then(|user32| GetProcAddress(user32, s!("SetWindowCompositionAttribute")))
        else {
            log::warn!("系统没有 SetWindowCompositionAttribute，图标层可能带底色");
            return;
        };
        let set: SetAttribute = std::mem::transmute(set);
        if !set(hwnd, &mut data).as_bool() {
            log::warn!("清除图标层底色失败");
        }
    }
}

fn point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}

fn pack(point: POINT) -> LPARAM {
    LPARAM((point.x as u16 as u32 | ((point.y as u16 as u32) << 16)) as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 负坐标往返不变() {
        for (x, y) in [(0, 0), (-12, 7), (2559, -240), (-32768, 32767)] {
            let back = point(pack(POINT { x, y }));
            assert_eq!((back.x, back.y), (x, y));
        }
    }
}
