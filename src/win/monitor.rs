use windows::{
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::MONITORINFOF_PRIMARY,
        },
    },
    core::BOOL,
};

/// 一块屏幕，坐标是虚拟桌面的物理像素（副屏可以是负数）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    pub handle: isize,
    pub bounds: RECT,
    /// 去掉任务栏等占用后的区域
    pub work: RECT,
    pub scale: f32,
    pub primary: bool,
}

pub fn all() -> Vec<Monitor> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        param: LPARAM,
    ) -> BOOL {
        // SAFETY: param 是下面传入的 &mut Vec，EnumDisplayMonitors 返回前一直有效
        let monitors = unsafe { &mut *(param.0 as *mut Vec<Monitor>) };
        monitors.extend(describe(monitor));
        BOOL(1)
    }

    let mut monitors = Vec::new();
    // SAFETY: 回调同步执行，只在本次调用期间使用 monitors
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&raw mut monitors as isize),
        )
    };
    monitors
}

pub fn describe(monitor: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info.cbSize 已设好
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let (mut dpi_x, mut dpi_y) = (96, 96);
    // SAFETY: 两个输出指针都有效；失败时按 96 处理
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    Some(Monitor {
        handle: monitor.0 as isize,
        bounds: info.rcMonitor,
        work: info.rcWork,
        scale: dpi_x as f32 / 96.0,
        primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}
