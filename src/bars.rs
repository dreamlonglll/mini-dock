//! 系统任务栏的窗口：找到它们、裁剪、恢复原样。

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Graphics::Gdi::{
            CombineRgn, CreateRectRgn, CreateRoundRectRgn, DISPLAY_DEVICEW, DeleteObject,
            EnumDisplayDevicesW, GetMonitorInfoW, GetWindowRgnBox, HRGN, MONITOR_DEFAULTTONEAREST,
            MONITORINFO, MONITORINFOEXW, MonitorFromWindow, OffsetRgn, RGN_ERROR, RGN_OR,
            SetWindowRgn,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                EDD_GET_DEVICE_INTERFACE_NAME, EnumWindows, FindWindowExW, GWL_EXSTYLE,
                GetClassNameW, GetShellWindow, GetWindowLongPtrW, GetWindowRect,
                GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible, WINDOW_EX_STYLE,
                WS_EX_TOPMOST,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

/// 资源管理器的进程，没在运行时为 0。
pub fn explorer() -> u32 {
    // SAFETY: 只读查询
    unsafe { process(GetShellWindow()) }
}

fn process(window: HWND) -> u32 {
    let mut id = 0;
    // SAFETY: 只写入一个 u32，窗口无效时不写
    unsafe { GetWindowThreadProcessId(window, Some(&mut id)) };
    id
}

/// 所有屏幕上的任务栏。同名但不是资源管理器建的不算。
pub fn find() -> Vec<HWND> {
    let explorer = explorer();
    let mut found = Vec::new();
    if explorer == 0 {
        return found;
    }
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut last = None;
        // SAFETY: 类名是常量；找不到时返回错误
        while let Ok(window) = unsafe { FindWindowExW(None, last, class, None) } {
            if process(window) == explorer {
                found.push(window);
            }
            last = Some(window);
        }
    }
    found
}

/// 看窗口类名认出是不是任务栏。
pub fn is_bar(window: HWND) -> bool {
    let mut name = [0; 32];
    // SAFETY: 只读查询，最多写满 name
    let length = unsafe { GetClassNameW(window, &mut name) } as usize;
    let name = String::from_utf16_lossy(&name[..length]);
    ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"].contains(&name.as_str())
}

/// 任务栏在屏幕上占的那一条。
///
/// 系统偶尔会把窗口临时往上拉高几百像素，任务栏还在最下面，多出来的不算。
pub fn rect(bar: HWND) -> RECT {
    let (rect, info) = (window(bar), monitor(bar));
    // 屏幕底部留给任务栏的高度。自动隐藏时不留，为 0
    let reserved = info.rcMonitor.bottom - info.rcWork.bottom;
    let grown = rect.bottom == info.rcMonitor.bottom && reserved < rect.bottom - rect.top;
    if grown && reserved > 0 {
        let top = rect.bottom - reserved;
        return RECT { top, ..rect };
    }
    rect
}

/// 整个窗口。
fn window(bar: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: 只写入一个 RECT，窗口没了就留空
    let _ = unsafe { GetWindowRect(bar, &mut rect) };
    rect
}

fn monitor(bar: HWND) -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info.cbSize 已设好，失败时保持为空
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    info
}

pub fn scale(bar: HWND) -> f32 {
    // SAFETY: 只读查询
    unsafe { GetDpiForWindow(bar) }.max(96) as f32 / 96.0
}

/// 在哪块屏幕上。用显示器的型号和接口来认，`DISPLAY1` 这种编号插拔之后会变。
pub fn screen(bar: HWND) -> String {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: 两个结构的大小都已设好，cbSize 说明了是带名字的那种；失败时保持为空
    unsafe {
        let monitor = MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(monitor, (&raw mut info).cast());
        let name = PCWSTR(info.szDevice.as_ptr());
        let _ = EnumDisplayDevicesW(name, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME);
    }
    // 形如 \\?\DISPLAY#型号#接口#{一串固定的编号}
    let id = String::from_utf16_lossy(&device.DeviceID);
    let known: Vec<&str> = id.split('#').skip(1).take(2).collect();
    let name = if known.is_empty() {
        String::from_utf16_lossy(&info.szDevice)
    } else {
        known.concat()
    };
    name.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// 任务栏完整地露在屏幕上。自动隐藏收起来的、被别的程序藏掉的都不算。
pub fn is_shown(bar: HWND) -> bool {
    let (rect, screen) = (rect(bar), monitor(bar).rcMonitor);
    // SAFETY: 只读查询
    let visible = unsafe { IsWindowVisible(bar) }.as_bool();
    visible && rect.top >= screen.top && rect.bottom <= screen.bottom
}

/// 别的程序压在任务栏上的小窗口（网速、CPU 监视之类），各占着屏幕上从左到右的哪一段。
///
/// 它们不在任务栏的按钮里，不给留底的话，字会直接落在壁纸上看不清。
pub fn widgets(bar: RECT) -> Vec<(i32, i32)> {
    struct Search {
        bar: RECT,
        skip: [u32; 2],
        found: Vec<(i32, i32)>,
    }
    extern "system" fn visit(window: HWND, search: LPARAM) -> BOOL {
        // SAFETY: search 是下面传入的，EnumWindows 返回前一直有效；其余是只读查询
        unsafe {
            let search = &mut *(search.0 as *mut Search);
            let style = WINDOW_EX_STYLE(GetWindowLongPtrW(window, GWL_EXSTYLE) as u32);
            // 不置顶的在任务栏下面，看不见
            if !style.contains(WS_EX_TOPMOST) || !IsWindowVisible(window).as_bool() {
                return true.into();
            }
            let (bar, own) = (search.bar, self::window(window));
            let (width, whole) = (own.right - own.left, bar.right - bar.left);
            let inside = own.left >= bar.left
                && own.right <= bar.right
                && own.top >= bar.top
                && own.bottom <= bar.bottom;
            if inside
                && own.bottom > own.top
                && (8..whole / 2).contains(&width)
                && !search.skip.contains(&process(window))
                && !is_cloaked(window)
            {
                search.found.push((own.left, own.right));
            }
        }
        true.into()
    }
    let mut search = Search {
        bar,
        skip: [explorer(), std::process::id()],
        found: Vec::new(),
    };
    // SAFETY: 回调同步执行
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut search as isize)) };
    search.found
}

/// 在别的虚拟桌面上的窗口“可见”但不显示。
fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: 写入的是一个 u32
    let _ = unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) };
    cloaked != 0
}

/// 只留下 `shapes` 这几块，坐标以 `rect` 的左上角为原点。返回裁完之后的外框，用来以后核对有没有被人改掉。
pub fn clip(bar: HWND, rect: RECT, shapes: &[RECT], radius: i32) -> Option<RECT> {
    // SAFETY: 都是自己建的区域；交给系统之后归系统所有，没交成的自己删
    unsafe {
        // 对方卡死时，裁剪会跟着一起等
        if shapes.is_empty() || IsHungAppWindow(bar).as_bool() {
            return None;
        }
        let whole = CreateRectRgn(0, 0, 0, 0);
        for shape in shapes {
            let radius = radius.min((shape.right - shape.left) / 2).max(0) * 2;
            // 右边和下边不含在内，要多给一个像素
            let (right, bottom) = (shape.right + 1, shape.bottom + 1);
            let part = CreateRoundRectRgn(shape.left, shape.top, right, bottom, radius, radius);
            CombineRgn(Some(whole), Some(whole), Some(part), RGN_OR);
            let _ = DeleteObject(part.into());
        }
        // 窗口可能比任务栏高
        let window = window(bar);
        OffsetRgn(whole, rect.left - window.left, rect.top - window.top);
        apply(bar, whole).then(|| region(bar)).flatten()
    }
}

/// 恢复原样。系统给任务栏设的就是一整条矩形，不是没有。
pub fn restore(bar: HWND) {
    let rect = window(bar);
    // SAFETY: 同上
    unsafe {
        let whole = CreateRectRgn(0, 0, rect.right - rect.left, rect.bottom - rect.top);
        apply(bar, whole);
    }
}

unsafe fn apply(bar: HWND, region: HRGN) -> bool {
    // SAFETY: region 由调用方刚建好
    unsafe {
        let done = SetWindowRgn(bar, Some(region), true) != 0;
        if !done {
            let _ = DeleteObject(region.into());
        }
        done
    }
}

/// 现在裁成了多大的外框（屏幕坐标），没有裁剪时为空。
///
/// 用屏幕坐标，窗口拉高时系统自己把裁剪跟着挪了就不用管，没挪才看得出来。
pub fn region(bar: HWND) -> Option<RECT> {
    let (mut region, window) = (RECT::default(), window(bar));
    // SAFETY: 只写入一个 RECT
    let kind = unsafe { GetWindowRgnBox(bar, &mut region) };
    (kind != RGN_ERROR).then_some(RECT {
        left: region.left + window.left,
        top: region.top + window.top,
        right: region.right + window.left,
        bottom: region.bottom + window.top,
    })
}
