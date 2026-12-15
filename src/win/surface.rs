//! 一块屏幕上的三层窗口，从上往下：
//!
//! - 图标层：gpui 窗口，透明、横贯整个工作区、尺寸固定，鼠标永远穿透（`WS_EX_TRANSPARENT`）。
//! - 底板：看不见的原生小窗口，只有 dock 本体那么大，接收所有鼠标消息再转给图标层。
//! - 玻璃：也是尺寸固定、鼠标穿透，见 [`super::glass`]。它要在本体外面画投影，所以不能和底板合并。
//!
//! 不能靠临时去掉 `WS_EX_TRANSPARENT` 让图标层自己接鼠标：实测真实鼠标只在图标中间接得住，在透明处
//! 会落回底板，悬停状态反复进出（`WindowFromPoint` 看不出来）。三层都不会被激活。
//!
//! 本模块的 `SetWindowPos`/`SetWindowLongPtrW` 会同步触发窗口过程。图标层的窗口过程属于 gpui，
//! 在 gpui 的 update 里调用会重入 panic；只有 [`Layers::place_plate`] 例外，它只动底板。

use std::{
    cell::Cell,
    rc::{Rc, Weak},
    sync::OnceLock,
};

use flume::Sender;
use gpui::{Pixels, Point, WindowBackgroundAppearance, WindowKind, WindowOptions};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
                DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
            },
            Gdi::MapWindowPoints,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::{
    glass::{self, Glass},
    live, set_composition_attribute,
    shell::Event,
};
use crate::config::Backdrop;

const PLATE_CLASS: PCWSTR = w!("MiniDockPlate");
/// 投影往外伸多远，逻辑像素。dock 滑出屏幕时要多走这么多，投影才不会留在外面
pub const SHADOW: f32 = glass::SPREAD;
/// `WM_MOUSELEAVE`，windows crate 把它放在 Controls 里且类型不同，这里直接写值
const WM_MOUSELEAVE: u32 = 0x02A3;

/// 两个固定尺寸的窗口在屏幕上的位置。
#[derive(Clone, Copy, PartialEq)]
pub struct Frame {
    icons: RECT,
    glass: RECT,
}

impl Frame {
    /// `bar` 是底板平时的上沿。两个窗口都到工作区底边为止：dock 滑出屏幕时在窗口里往下走，出了底边的部分
    /// 自然看不见，不会画到系统任务栏或者下面那块屏幕上。
    ///
    /// 图标层上方留给提示气泡的地方用不着玻璃：窗口越高，要处理的背景越多。
    pub fn new(icons: RECT, bar: i32, scale: f32) -> Self {
        let spread = (glass::SPREAD * scale).ceil() as i32;
        Self {
            icons,
            glass: RECT {
                top: bar - spread,
                ..icons
            },
        }
    }
}

struct Shared {
    surface: HWND,
    plate: Cell<HWND>,
    glass: HWND,
    frame: Cell<Frame>,
    plate_rect: Cell<RECT>,
    /// 鼠标在底板上，或在底板上按下后还没松开
    hovered: Cell<bool>,
    /// 已经应用的材质和明暗；清空后下次渲染会重新应用
    theme: Cell<Option<(Backdrop, bool)>>,
    events: Sender<Event>,
}

/// 一块屏幕上的三层窗口。丢弃时销毁底板和玻璃；图标层由 gpui 销毁。
pub struct Layers {
    glass: Glass,
    shared: Rc<Shared>,
}

/// dock 和右键菜单用的 gpui 窗口：透明、没有边框，建好先不显示，由 [`Layers`] 和
/// [`Popup`](super::popup::Popup) 改好样式和位置再显示。
pub fn window_options() -> WindowOptions {
    WindowOptions {
        titlebar: None,
        focus: false,
        show: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        // dock 从不激活，默认的失焦限帧会把动画压到 30fps
        inactive_frame_interval: None,
        ..Default::default()
    }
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
    pub fn new(
        surface: HWND,
        frame: Frame,
        scale: f32,
        events: Sender<Event>,
    ) -> windows::core::Result<Self> {
        let glass = Glass::new(scale)?;
        let shared = Rc::new(Shared {
            surface,
            plate: Cell::default(),
            glass: glass.window(),
            frame: Cell::new(frame),
            plate_rect: Cell::default(),
            hovered: Cell::new(false),
            theme: Cell::new(None),
            events,
        });
        let plate = create_plate(&shared)?;
        shared.plate.set(plate);
        let layers = Self { glass, shared };
        layers.adopt_surface()?;
        Ok(layers)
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
            live::exclude(surface);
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
        self.shared.move_windows();
        Ok(())
    }

    /// 设置玻璃的材质和明暗，没变化时什么都不做。不动图标层，可以在 gpui 渲染时调用。
    pub fn set_theme(&self, backdrop: Backdrop, dark: bool) {
        if self.shared.theme.replace(Some((backdrop, dark))) == Some((backdrop, dark)) {
            return;
        }
        if let Err(error) = self.glass.set_theme(backdrop, dark) {
            log::error!("设置玻璃材质失败：{error}");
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

    /// 图标层窗口内的 `position` 在屏幕上的物理像素。
    pub fn to_screen(&self, position: Point<Pixels>, scale: f32) -> POINT {
        let frame = self.shared.frame.get().icons;
        POINT {
            x: frame.left + (f32::from(position.x) * scale).round() as i32,
            y: frame.top + (f32::from(position.y) * scale).round() as i32,
        }
    }

    /// 底板上从 `left` 到 `right`（图标层窗口内的逻辑坐标）的一段，在屏幕上的物理像素。底板高 `height`，
    /// 下沿离窗口底边 `lift`，滑出屏幕的途中是负数。
    pub fn on_screen(&self, left: f32, right: f32, height: f32, lift: f32, scale: f32) -> RECT {
        let frame = self.shared.frame.get().icons;
        let bottom = frame.bottom - (lift * scale).round() as i32;
        RECT {
            left: frame.left + (left * scale).round() as i32,
            right: frame.left + (right * scale).round() as i32,
            top: bottom - (height * scale).round() as i32,
            bottom,
        }
    }

    /// 让底板和玻璃贴合图标。`bar` 是 [`Self::on_screen`] 给出的整条，`radius` 是它的圆角（物理像素）。
    ///
    /// 不动图标层，可以在 gpui 渲染时调用。
    pub fn place_plate(&self, bar: RECT, radius: i32) {
        let Frame { icons, glass } = self.shared.frame.get();
        if let Err(error) = self.glass.place(glass, bar, radius) {
            log::error!("摆放玻璃失败：{error}");
        }
        // 底板看不见，但伸到下面那块屏幕上会挡住那里的鼠标
        let rect = RECT {
            top: bar.top.min(icons.bottom),
            bottom: bar.bottom.min(icons.bottom),
            ..bar
        };
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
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
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
            )
        };
        if let Err(error) = moved {
            log::error!("摆放底板失败：{error}");
        }
    }
}

fn create_plate(shared: &Rc<Shared>) -> windows::core::Result<HWND> {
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
        // 没有位图也没有内容，所以看不见，但鼠标照样落在它上面。归玻璃所有，系统会让它待在玻璃之上
        let plate = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            PLATE_CLASS,
            w!("mini-dock"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(shared.glass),
            None,
            Some(instance),
            Some(Rc::as_ptr(shared).cast()),
        )?;
        set_attribute(plate, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND);
        set_attribute(plate, DWMWA_TRANSITIONS_FORCEDISABLED, 1i32);
        Ok(plate)
    }
}

/// [`Layers`] 的弱引用，可以带出 gpui 的 update。
pub struct LayersHandle(Weak<Shared>);

impl LayersHandle {
    /// 改图标层和玻璃窗口的位置，底板会在下一次渲染时跟上。不能在 gpui 的 update 里调用。
    pub fn set_frame(&self, frame: Frame) {
        if let Some(shared) = self.0.upgrade()
            && shared.frame.replace(frame) != frame
        {
            shared.move_windows();
        }
    }

    /// 显示三层窗口。图标层在真正出现之前会先画好一帧。不能在 gpui 的 update 里调用。
    pub fn show(&self) {
        if let Some(shared) = self.0.upgrade() {
            shared.set_visible(&[shared.glass, shared.plate.get(), shared.surface], true);
        }
    }

    /// 隐藏三层窗口，之后 gpui 不再出帧。不能在 gpui 的 update 里调用。
    pub fn hide(&self) {
        self.release_mouse();
        if let Some(shared) = self.0.upgrade() {
            shared.set_visible(&[shared.glass, shared.surface], false);
        }
    }

    /// 还看得见，但不再接鼠标：正在滑出屏幕。不能在 gpui 的 update 里调用。
    pub fn release_mouse(&self) {
        if let Some(shared) = self.0.upgrade() {
            shared.left();
            shared.set_visible(&[shared.plate.get()], false);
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
    fn set_visible(&self, windows: &[HWND], visible: bool) {
        let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        for window in windows {
            // SAFETY: 都是本线程的窗口
            unsafe {
                if IsWindowVisible(*window).as_bool() != visible {
                    let _ = ShowWindow(*window, command);
                }
            }
        }
    }

    fn move_windows(&self) {
        let Frame { icons, glass } = self.frame.get();
        // 跨屏时第一次移动会引发 WM_DPICHANGED，gpui 随即按建议矩形改尺寸，所以图标层要再摆一次
        for (window, frame) in [
            (self.glass, glass),
            (self.surface, icons),
            (self.surface, icons),
        ] {
            // SAFETY: 两个窗口都属于本线程
            let moved = unsafe {
                SetWindowPos(
                    window,
                    None,
                    frame.left,
                    frame.top,
                    frame.right - frame.left,
                    frame.bottom - frame.top,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )
            };
            if let Err(error) = moved {
                log::error!("摆放窗口失败：{error}");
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
            if matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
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
            let _ = self.events.send(Event::Redraw);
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

/// Explorer 重启后广播给所有窗口的消息。
fn explorer_restarted() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: 参数是常量字符串
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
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
            // 松开通常由捕获了鼠标的图标层直接收到。同时按着两个键时，先松开的那个会连捕获一起
            // 放掉，后松开的就落到底板上
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONUP
            | WM_RBUTTONUP | WM_MBUTTONUP => {
                shared.forward(message, wparam, lparam);
                return LRESULT(0);
            }
            // 按下后由图标层捕获鼠标，底板会因此收到离开；这时不算离开，等松开再重新判断
            WM_MOUSELEAVE if GetCapture() != shared.surface => shared.left(),
            WM_DISPLAYCHANGE => _ = shared.events.send(Event::Relayout),
            _ if message == explorer_restarted() => {
                // 壁纸是 Explorer 画的，要重新取
                shared.theme.set(None);
                let _ = shared.events.send(Event::Redraw);
            }
            WM_SETTINGCHANGE => {
                let event = match SYSTEM_PARAMETERS_INFO_ACTION(wparam.0 as u32) {
                    SPI_SETCLIENTAREAANIMATION => Event::SystemAnimation,
                    SPI_SETWORKAREA => Event::Relayout,
                    // 可能是“透明效果”开关变了，重新应用一次材质
                    _ => {
                        shared.theme.set(None);
                        Event::Redraw
                    }
                };
                let _ = shared.events.send(event);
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
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => (*shared).hovered.set(true),
            // 松开或捕获被抢走：底板的离开通知可能已经在按住期间用掉，重新登记
            WM_CAPTURECHANGED => track_leave((*shared).plate.get()),
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

pub(super) fn set_attribute<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: T) {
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
pub(super) fn clear_accent(hwnd: HWND) {
    const WCA_ACCENT_POLICY: u32 = 19;
    // 依次是状态、标志、颜色、动画；状态 0 是关闭
    set_composition_attribute(hwnd, WCA_ACCENT_POLICY, [0u32; 4]);
}

pub(super) fn point(lparam: LPARAM) -> POINT {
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
