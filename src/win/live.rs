//! 窗口背后清晰的实时画面。
//!
//! 公开接口只给模糊过的背景（`HostBackdropBrush`），做不出折射。DWM 自己画任务视图用的是
//! `dwmapi.dll` 里几个没有名字的导出，能把“除我以外的所有窗口”直接接进合成树：全程在显卡里，
//! 不截屏，也不影响别人截图。它们没有文档，所以任何一步失败都要能退回毛玻璃。

use std::{
    cell::Cell,
    ffi::c_void,
    ptr::null,
    sync::{Mutex, OnceLock},
};

use windows::{
    UI::Composition::{Compositor, Visual},
    Win32::{
        Foundation::{E_NOTIMPL, HWND, LPARAM, RECT, SIZE},
        Graphics::{
            DirectComposition::{IDCompositionDesktopDevice, IDCompositionVisual},
            Dwm::{
                DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION,
                DWM_TNP_RECTSOURCE, DWM_TNP_VISIBLE, DwmUnregisterThumbnail,
                DwmUpdateThumbnailProperties,
            },
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Threading::GetCurrentProcessId,
            WinRT::RoGetActivationFactory,
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GetShellWindow, GetWindowLongPtrW, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, WINDOW_EX_STYLE, WS_EX_TOOLWINDOW,
        },
    },
    core::{
        BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface as _, PCSTR, Result, h, interface,
        w,
    },
};

/// 合成器和它底下的设备是同一个对象的两面；改动要由设备提交才会生效。
pub fn compositor() -> Result<(Compositor, IDCompositionDesktopDevice)> {
    /// `Compositor` 激活工厂上没有公开的接口。前三个方法是 `IInspectable` 的，只用来占位。
    #[interface("22118adf-23f1-4801-bcfa-66cbf48cc51b")]
    unsafe trait IInteropCompositorFactoryPartner: IUnknown {
        fn get_iids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
        fn get_runtime_class_name(&self, name: *mut *mut c_void) -> HRESULT;
        fn get_trust_level(&self, level: *mut i32) -> HRESULT;
        fn create_interop_compositor(
            &self,
            rendering_device: *mut c_void,
            callback: *mut c_void,
            iid: *const GUID,
            instance: *mut *mut c_void,
        ) -> HRESULT;
    }

    // SAFETY: 参数与接口约定一致；不自己画内容，所以不需要渲染设备和回调
    let device = unsafe {
        let factory: IInteropCompositorFactoryPartner =
            RoGetActivationFactory(h!("Windows.UI.Composition.Compositor"))?;
        let mut instance = std::ptr::null_mut();
        factory
            .create_interop_compositor(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &IDCompositionDesktopDevice::IID,
                &mut instance,
            )
            .map(|| IDCompositionDesktopDevice::from_raw(instance))?
    };
    Ok((device.cast()?, device))
}

type CreateWindows =
    unsafe extern "system" fn(HWND, *mut c_void, *mut *mut c_void, *mut isize) -> HRESULT;
type UpdateWindows = unsafe extern "system" fn(
    isize,
    *const HWND,
    u32,
    *const HWND,
    u32,
    *const RECT,
    *const SIZE,
    u32,
) -> HRESULT;
type CreateSingle = unsafe extern "system" fn(
    HWND,
    HWND,
    u32,
    *const DWM_THUMBNAIL_PROPERTIES,
    *mut c_void,
    *mut *mut c_void,
    *mut isize,
) -> HRESULT;

/// `dwmapi.dll` 里只有序号的导出。
struct Private {
    create_single: CreateSingle,
    create_windows: CreateWindows,
    update_windows: UpdateWindows,
}

impl Private {
    fn get() -> Result<&'static Self> {
        static LOADED: OnceLock<Option<Private>> = OnceLock::new();
        let load = || {
            // SAFETY: dwmapi 早已加载；签名对应 Windows 11 各版本
            unsafe {
                let dwm = GetModuleHandleW(w!("dwmapi.dll")).ok()?;
                let export = |ordinal: usize| GetProcAddress(dwm, PCSTR(ordinal as *const u8));
                let create_single: CreateSingle = std::mem::transmute(export(147)?);
                let create_windows: CreateWindows = std::mem::transmute(export(163)?);
                let update_windows: UpdateWindows = std::mem::transmute(export(164)?);
                Some(Self {
                    create_single,
                    create_windows,
                    update_windows,
                })
            }
        };
        LOADED
            .get_or_init(load)
            .as_ref()
            .ok_or_else(|| E_NOTIMPL.into())
    }
}

/// DWM 给的一份画面，丢弃时注销。
struct Picture {
    visual: IDCompositionVisual,
    thumbnail: isize,
}

impl Picture {
    /// 调用一个“输出画面和句柄”的导出。
    fn create(call: impl FnOnce(*mut *mut c_void, *mut isize) -> HRESULT) -> Result<Self> {
        let (mut visual, mut thumbnail) = (std::ptr::null_mut(), 0);
        call(&mut visual, &mut thumbnail).ok()?;
        // SAFETY: 调用成功，visual 是一个归我们所有的 COM 引用
        let visual = unsafe { IUnknown::from_raw(visual) }.cast()?;
        Ok(Self { visual, thumbnail })
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: 句柄由 DWM 给出，只注销一次
        if let Err(error) = unsafe { DwmUnregisterThumbnail(self.thumbnail) } {
            log::debug!("注销背景画面失败：{error}");
        }
    }
}

/// 让窗口不出现在 [`Live`] 的画面里。
pub fn exclude(window: HWND) {
    const WCA_EXCLUDED_FROM_LIVEPREVIEW: u32 = 13;
    super::set_composition_attribute(window, WCA_EXCLUDED_FROM_LIVEPREVIEW, 1u32);
}

/// 一份正在显示的画面取自哪里。窗口的内容会自己更新，但有哪些窗口、各在什么位置是取景那一刻的
/// 快照，所以窗口一动就要重取。
struct Scene {
    thumbnail: isize,
    window: isize,
    frame: RECT,
    /// 上次取景时这一块里的窗口，从上到下
    behind: Vec<(isize, RECT)>,
}

static SCENES: Mutex<Vec<Scene>> = Mutex::new(Vec::new());

/// 有窗口开关、移动或换了前后次序时调用，重取受影响的画面。每取一次要等 DWM 约 3 毫秒，
/// 所以在 Shell 线程上做，没有变化的不取。
pub fn refresh() {
    let mut scenes = SCENES.lock().unwrap();
    if scenes.is_empty() {
        return;
    }
    let windows = visible_windows();
    for scene in scenes.iter_mut() {
        let behind = overlapping(&windows, scene.frame);
        if behind != scene.behind {
            scene.behind = behind;
            log::trace!("玻璃背后有变化，重新取景：{} 个窗口", scene.behind.len());
            if let Err(error) = scene.capture() {
                log::warn!("刷新玻璃背后的画面失败：{error}");
            }
        }
    }
}

impl Scene {
    fn capture(&self) -> Result<()> {
        const DEFAULT: u32 = 1;
        let hidden = HWND(self.window as *mut c_void);
        let size = SIZE {
            cx: self.frame.right - self.frame.left,
            cy: self.frame.bottom - self.frame.top,
        };
        // SAFETY: 参数都有效；句柄已注销时只会返回错误
        unsafe {
            (Private::get()?.update_windows)(
                self.thumbnail,
                null(),
                0,
                &hidden,
                1,
                &self.frame,
                &size,
                DEFAULT,
            )
        }
        .ok()
    }
}

/// 桌面上看得见的窗口，从上到下，不含 dock 自己的。
fn visible_windows() -> Vec<(isize, RECT)> {
    extern "system" fn collect(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: param 是下面传入的 &mut Vec，EnumWindows 返回前一直有效；其余是只读查询
        unsafe {
            let windows = &mut *(param.0 as *mut Vec<(isize, RECT)>);
            let mut rect = RECT::default();
            if IsWindowVisible(window).as_bool()
                && !IsIconic(window).as_bool()
                && !super::is_cloaked(window)
                && !is_dock(window)
                && GetWindowRect(window, &mut rect).is_ok()
            {
                windows.push((window.0 as isize, rect));
            }
        }
        BOOL(1)
    }

    let mut windows = Vec::new();
    // SAFETY: 回调同步执行
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut windows as isize)) };
    windows
}

/// 右键菜单也算，设置窗口是正常窗口，不算。
fn is_dock(window: HWND) -> bool {
    let mut process = 0;
    // SAFETY: 只读查询
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        process == GetCurrentProcessId()
            && WINDOW_EX_STYLE(GetWindowLongPtrW(window, GWL_EXSTYLE) as u32)
                .contains(WS_EX_TOOLWINDOW)
    }
}

fn overlapping(windows: &[(isize, RECT)], frame: RECT) -> Vec<(isize, RECT)> {
    let inside = |rect: &RECT| {
        rect.left < frame.right
            && rect.right > frame.left
            && rect.top < frame.bottom
            && rect.bottom > frame.top
    };
    let touching = windows.iter().filter(|(_, rect)| inside(rect));
    touching.copied().collect()
}

/// 某个窗口背后的画面：壁纸在下，其他窗口在上。
pub struct Live {
    window: HWND,
    device: IDCompositionDesktopDevice,
    root: IDCompositionVisual,
    windows: Picture,
    /// 壁纸属于 Explorer，它重启后要重新取
    wallpaper: Cell<Option<(isize, Picture)>>,
}

impl Live {
    pub fn new(window: HWND, device: &IDCompositionDesktopDevice) -> Result<Self> {
        let private = Private::get()?;
        let windows = Picture::create(|visual, thumbnail| {
            // SAFETY: window 是本线程的窗口，device 有效
            unsafe { (private.create_windows)(window, device.as_raw(), visual, thumbnail) }
        })?;
        // SAFETY: 都是同一个设备上的对象。DWM 给的画面不能直接放进高层的树，要包一层
        let root: IDCompositionVisual = unsafe {
            let root = device.CreateVisual()?;
            root.AddVisual(&windows.visual, true, None)?;
            root.cast()?
        };
        Ok(Self {
            window,
            device: device.clone(),
            root,
            windows,
            wallpaper: Cell::new(None),
        })
    }

    pub fn visual(&self) -> Result<Visual> {
        self.root.cast()
    }

    /// 取屏幕上 `frame` 这一块，不包括自己和其他 [`exclude`] 过的窗口。之后由 [`refresh`] 保持最新。
    pub fn capture(&self, frame: RECT) -> Result<()> {
        self.capture_wallpaper(frame)
            .unwrap_or_else(|error| log::warn!("取不到壁纸，玻璃下没有窗口时会是空的：{error}"));
        let scene = Scene {
            thumbnail: self.windows.thumbnail,
            window: self.window.0 as isize,
            frame,
            behind: overlapping(&visible_windows(), frame),
        };
        let captured = scene.capture();
        let mut scenes = SCENES.lock().unwrap();
        scenes.retain(|old| old.thumbnail != scene.thumbnail);
        scenes.push(scene);
        captured
    }

    fn capture_wallpaper(&self, frame: RECT) -> Result<()> {
        // SAFETY: 句柄可能已经失效，各调用会返回错误
        unsafe {
            let desktop = GetShellWindow();
            let mut origin = RECT::default();
            GetWindowRect(desktop, &mut origin)?;
            let properties = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_RECTDESTINATION
                    | DWM_TNP_RECTSOURCE,
                rcDestination: RECT {
                    left: 0,
                    top: 0,
                    right: frame.right - frame.left,
                    bottom: frame.bottom - frame.top,
                },
                rcSource: RECT {
                    left: frame.left - origin.left,
                    top: frame.top - origin.top,
                    right: frame.right - origin.left,
                    bottom: frame.bottom - origin.top,
                },
                opacity: u8::MAX,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };

            let current = self.wallpaper.take().filter(|(of, picture)| {
                *of == desktop.0 as isize
                    && DwmUpdateThumbnailProperties(picture.thumbnail, &properties).is_ok()
            });
            let picture = match current {
                Some((_, picture)) => picture,
                None => {
                    const SHARED: u32 = 2;
                    let create = Private::get()?.create_single;
                    let picture = Picture::create(|visual, thumbnail| {
                        create(
                            self.window,
                            desktop,
                            SHARED,
                            &properties,
                            self.device.as_raw(),
                            visual,
                            thumbnail,
                        )
                    })?;
                    self.root
                        .AddVisual(&picture.visual, false, &self.windows.visual)?;
                    picture
                }
            };
            self.wallpaper.set(Some((desktop.0 as isize, picture)));
            Ok(())
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut scenes = SCENES.lock().unwrap();
        scenes.retain(|scene| scene.thumbnail != self.windows.thumbnail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn 只关心压在取景范围里的窗口() {
        let frame = rect(0, 900, 1920, 1032);
        let over = (1, rect(100, 100, 800, 901));
        let above = (2, rect(100, 100, 800, 900));
        let beside = (3, rect(1920, 0, 3000, 1080));
        let whole = (4, rect(-8, -8, 1928, 1040));
        assert_eq!(
            overlapping(&[over, above, beside, whole], frame),
            [over, whole]
        );
    }
}
