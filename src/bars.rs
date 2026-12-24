//! 系统任务栏的窗口：找到它们、裁剪、恢复原样。

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Graphics::Gdi::{
            CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, GetMonitorInfoW,
            GetWindowRgnBox, HRGN, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
            RGN_ERROR, RGN_OR, SetWindowRgn,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                EnumWindows, FindWindowExW, GWL_EXSTYLE, GetShellWindow, GetWindowLongPtrW,
                GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible,
                WINDOW_EX_STYLE, WS_EX_TOPMOST,
            },
        },
    },
    core::{BOOL, w},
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

pub fn rect(bar: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: 只写入一个 RECT，窗口没了就留空
    let _ = unsafe { GetWindowRect(bar, &mut rect) };
    rect
}

pub fn scale(bar: HWND) -> f32 {
    // SAFETY: 只读查询
    unsafe { GetDpiForWindow(bar) }.max(96) as f32 / 96.0
}

/// 任务栏完整地露在屏幕上。自动隐藏收起来的、被别的程序藏掉的都不算。
pub fn is_shown(bar: HWND) -> bool {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info.cbSize 已设好
    let known = unsafe {
        IsWindowVisible(bar).as_bool()
            && GetMonitorInfoW(MonitorFromWindow(bar, MONITOR_DEFAULTTONEAREST), &mut info)
                .as_bool()
    };
    let (rect, screen) = (rect(bar), info.rcMonitor);
    known && rect.top >= screen.top && rect.bottom <= screen.bottom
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
            let (bar, own) = (search.bar, rect(window));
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

/// 只留下 `shapes` 这几块（窗口内的物理像素）。返回裁完之后的外框，用来以后核对有没有被人改掉。
pub fn clip(bar: HWND, shapes: &[RECT], radius: i32) -> Option<RECT> {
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
        apply(bar, whole).then(|| region(bar)).flatten()
    }
}

/// 恢复原样。系统给任务栏设的就是一整条矩形，不是没有。
pub fn restore(bar: HWND) {
    let rect = rect(bar);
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

/// 现在裁成了多大的外框，没有裁剪时为空。
pub fn region(bar: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: 只写入一个 RECT
    let kind = unsafe { GetWindowRgnBox(bar, &mut rect) };
    (kind != RGN_ERROR).then_some(rect)
}
