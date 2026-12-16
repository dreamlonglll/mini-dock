//! 窗口背后清晰的实时画面。
//!
//! 公开接口只给模糊过的背景（`HostBackdropBrush`），做不出折射。DWM 自己画任务视图用的是 `dwmapi.dll` 里
//! 没有名字的导出，能把一个窗口的画面直接接进合成树：全程在显卡里，不截屏，也不影响别人截图。它没有文档，
//! 所以任何一步失败都要能退回毛玻璃。
//!
//! 背后有哪些窗口由 Shell 线程盯着（[`survey`]），每个窗口各取一份画面，由我们摆到和屏幕上一样的位置
//! （[`refresh`]）。DWM 也能一次给出“除我以外的所有窗口”，但那一份里窗口的位置是死的：一动就要整个重建，
//! 重建的空档和窗口之间的透色都会让整块玻璃闪一下。

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    rc::{Rc, Weak},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use windows::{
    UI::{
        Colors,
        Composition::{Compositor, ContainerVisual, SpriteVisual, Visual},
    },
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
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, WINDOW_EX_STYLE, WS_EX_LAYERED,
            WS_EX_TOOLWINDOW,
        },
    },
    core::{
        BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface as _, PCSTR, Result, h, interface,
        w,
    },
};
use windows_numerics::{Vector2, Vector3};

use super::{shell, taskbar};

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

type CreatePicture = unsafe extern "system" fn(
    HWND,
    HWND,
    u32,
    *const DWM_THUMBNAIL_PROPERTIES,
    *mut c_void,
    *mut *mut c_void,
    *mut isize,
) -> HRESULT;

/// `dwmapi.dll` 里只有序号的导出：把一个窗口的画面做成可以放进合成树的东西。
fn create_picture() -> Result<CreatePicture> {
    static LOADED: OnceLock<Option<CreatePicture>> = OnceLock::new();
    let load = || {
        // SAFETY: dwmapi 早已加载；签名对应 Windows 11 各版本
        unsafe {
            let dwm = GetModuleHandleW(w!("dwmapi.dll")).ok()?;
            let export = GetProcAddress(dwm, PCSTR(147 as *const u8))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreatePicture,
            >(export))
        }
    };
    (*LOADED.get_or_init(load)).ok_or_else(|| E_NOTIMPL.into())
}

/// 一个窗口的实时画面，丢弃时注销。
pub struct Picture {
    visual: IDCompositionVisual,
    thumbnail: isize,
}

impl Picture {
    /// 窗口 `source` 的画面，缩放到 `size`（物理像素），只能放进窗口 `host` 的合成树里。
    pub fn new(
        host: HWND,
        source: HWND,
        size: SIZE,
        device: &IDCompositionDesktopDevice,
    ) -> Result<Self> {
        Self::create(host, source, &properties(size, None), device)
    }

    fn create(
        host: HWND,
        source: HWND,
        properties: &DWM_THUMBNAIL_PROPERTIES,
        device: &IDCompositionDesktopDevice,
    ) -> Result<Self> {
        const SHARED: u32 = 2;
        let create = create_picture()?;
        let (mut visual, mut thumbnail) = (std::ptr::null_mut(), 0);
        // SAFETY: host 是本线程的窗口，device 有效；source 已经关了就返回错误。调用成功后 visual 是一个
        // 归我们所有的 COM 引用
        unsafe {
            let device = device.as_raw();
            create(
                host,
                source,
                SHARED,
                properties,
                device,
                &mut visual,
                &mut thumbnail,
            )
            .ok()?;
            let visual = IUnknown::from_raw(visual).cast()?;
            Ok(Self { visual, thumbnail })
        }
    }

    fn update(&self, properties: &DWM_THUMBNAIL_PROPERTIES) -> Result<()> {
        // SAFETY: 句柄由 DWM 给出，还没注销；窗口已经关了就返回错误
        unsafe { DwmUpdateThumbnailProperties(self.thumbnail, properties) }
    }

    /// DWM 给的画面不能直接放进高层的树，要包一层。
    pub fn wrap(&self, device: &IDCompositionDesktopDevice) -> Result<Visual> {
        // SAFETY: 都是同一个设备上的对象
        unsafe {
            let root = device.CreateVisual()?;
            root.AddVisual(&self.visual, true, None)?;
            root.cast::<IDCompositionVisual>()?.cast()
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: 句柄由 DWM 给出，只注销一次
        if let Err(error) = unsafe { DwmUnregisterThumbnail(self.thumbnail) } {
            log::debug!("注销窗口画面失败：{error}");
        }
    }
}

/// 把窗口的 `source` 这一块（不给就是整个）画到 `size` 这么大。
fn properties(size: SIZE, source: Option<RECT>) -> DWM_THUMBNAIL_PROPERTIES {
    let mut flags = DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_RECTDESTINATION;
    if source.is_some() {
        flags |= DWM_TNP_RECTSOURCE;
    }
    DWM_THUMBNAIL_PROPERTIES {
        dwFlags: flags,
        rcDestination: RECT {
            left: 0,
            top: 0,
            right: size.cx,
            bottom: size.cy,
        },
        rcSource: source.unwrap_or_default(),
        opacity: u8::MAX,
        fVisible: true.into(),
        ..Default::default()
    }
}

fn size_of_rect(rect: &RECT) -> SIZE {
    SIZE {
        cx: rect.right - rect.left,
        cy: rect.bottom - rect.top,
    }
}

/// 垫在画面底下的一块黑。自己用显卡画的窗口，取来的画面是半透明的，屏幕上却不是：垫上黑就和屏幕上一样了。
pub fn backing(compositor: &Compositor) -> Result<SpriteVisual> {
    let backing = compositor.CreateSpriteVisual()?;
    backing.SetBrush(&compositor.CreateColorBrushWithColor(Colors::Black()?)?)?;
    Ok(backing)
}

/// 桌面上看得见的一个窗口。
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pane {
    window: isize,
    rect: RECT,
    /// 不透明，挡得住它下面的窗口
    solid: bool,
}

/// 某一块地方有哪些窗口，都是从上到下。
#[derive(Debug, Default, PartialEq)]
struct View {
    /// 露出来的
    shown: Vec<Pane>,
    /// 被完全挡住的。不画，但画面先备着：换到前面时立刻就有，不会空一帧
    hidden: Vec<Pane>,
}

impl View {
    /// `panes` 从上到下。
    fn new(panes: &[Pane], frame: RECT) -> Self {
        let mut view = Self::default();
        // 还没被挡住的部分
        let mut open = vec![frame];
        for pane in panes.iter().filter(|pane| overlaps(&pane.rect, &frame)) {
            if !open.iter().any(|part| overlaps(&pane.rect, part)) {
                view.hidden.push(*pane);
                continue;
            }
            view.shown.push(*pane);
            if pane.solid {
                open = open
                    .iter()
                    .flat_map(|part| cut(*part, &pane.rect))
                    .collect();
            }
        }
        view
    }
}

/// Shell 线程最近一次看到的窗口，从上到下。
static PANES: Mutex<Vec<Pane>> = Mutex::new(Vec::new());
/// 有几块玻璃在用。没有时不用费劲去看
static USERS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static SCENES: RefCell<Vec<Weak<Scene>>> = const { RefCell::new(Vec::new()) };
}

/// 看看桌面上的窗口有没有变，变了就该在界面线程上 [`refresh`]。有窗口开关、移动或换了前后次序时由 Shell
/// 线程调用。
pub fn survey() -> bool {
    if USERS.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let panes = panes();
    let mut known = PANES.lock().unwrap();
    let changed = *known != panes;
    *known = panes;
    changed
}

/// 让每块玻璃背后的画面跟上 [`survey`] 看到的样子。只能在界面线程上调用。
pub fn refresh() {
    let panes = PANES.lock().unwrap().clone();
    SCENES.with_borrow_mut(|scenes| {
        scenes.retain(|scene| {
            let Some(scene) = scene.upgrade() else {
                return false;
            };
            if let Err(error) = scene.show(&panes, false) {
                log::warn!("刷新玻璃背后的画面失败：{error}");
            }
            true
        });
    });
}

/// 桌面上看得见的窗口，从上到下，不含桌面、dock 自己的和系统任务栏。
fn panes() -> Vec<Pane> {
    extern "system" fn collect(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: param 是下面传入的 &mut Vec，EnumWindows 返回前一直有效；其余是只读查询
        unsafe {
            let panes = &mut *(param.0 as *mut Vec<Pane>);
            if IsWindowVisible(window).as_bool()
                && !IsIconic(window).as_bool()
                && !super::is_cloaked(window)
                && !is_dock(window)
                && !taskbar::is_taskbar(window)
                && !matches!(shell::class_name(window).as_str(), "Progman" | "WorkerW")
                && let Some(rect) = shell::frame(window)
            {
                panes.push(Pane {
                    window: window.0 as isize,
                    rect,
                    solid: is_solid(window),
                });
            }
        }
        BOOL(1)
    }

    let mut panes = Vec::new();
    // SAFETY: 回调同步执行
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut panes as isize)) };
    panes
}

/// 会出现在任务栏上的普通窗口都当作不透明的。铺满屏幕的透明浮层、输入法面板不是这种窗口；整体半透明的窗口
/// 带分层样式。
fn is_solid(window: HWND) -> bool {
    // SAFETY: 只读查询
    let ex_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32);
    !ex_style.contains(WS_EX_LAYERED) && shell::is_app_window(window)
}

/// 右键菜单和窗口预览也算，设置窗口是正常窗口，不算。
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

fn overlaps(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// `whole` 里去掉 `hole` 之后剩下的部分：上、下各一条，左、右各一块。
fn cut(whole: RECT, hole: &RECT) -> impl Iterator<Item = RECT> {
    let top = hole.top.clamp(whole.top, whole.bottom);
    let bottom = hole.bottom.clamp(whole.top, whole.bottom);
    let above = RECT {
        bottom: top,
        ..whole
    };
    let below = RECT {
        top: bottom,
        ..whole
    };
    let left = RECT {
        top,
        bottom,
        left: whole.left,
        right: hole.left.clamp(whole.left, whole.right),
    };
    let right = RECT {
        left: hole.right.clamp(whole.left, whole.right),
        right: whole.right,
        ..left
    };
    let parts = [above, below, left, right].into_iter();
    parts.filter(|part| part.left < part.right && part.top < part.bottom)
}

/// 某个窗口背后的画面：壁纸在下，其他窗口一个个摆在上面。
pub struct Live(Rc<Scene>);

impl Live {
    pub fn new(
        window: HWND,
        compositor: &Compositor,
        device: &IDCompositionDesktopDevice,
    ) -> Result<Self> {
        // 缺了这个导出就什么都取不到，早点报出去，改用毛玻璃
        create_picture()?;
        let (root, windows) = (
            compositor.CreateContainerVisual()?,
            compositor.CreateContainerVisual()?,
        );
        root.Children()?.InsertAtTop(&windows)?;
        let scene = Rc::new(Scene {
            window,
            compositor: compositor.clone(),
            device: device.clone(),
            root,
            windows,
            wallpaper: RefCell::new(None),
            frame: Cell::default(),
            sights: RefCell::default(),
        });
        SCENES.with_borrow_mut(|scenes| scenes.push(Rc::downgrade(&scene)));
        USERS.fetch_add(1, Ordering::Relaxed);
        Ok(Self(scene))
    }

    pub fn visual(&self) -> &ContainerVisual {
        &self.0.root
    }

    /// 改看屏幕上 `frame` 这一块，由调用方提交。之后由 [`refresh`] 保持最新。
    pub fn capture(&self, frame: RECT) -> Result<()> {
        self.0.frame.set(frame);
        self.0.show(&panes(), true)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        USERS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Scene {
    window: HWND,
    compositor: Compositor,
    device: IDCompositionDesktopDevice,
    root: ContainerVisual,
    windows: ContainerVisual,
    /// 壁纸属于 Explorer，它重启后要重新取。取不到的画面为空
    wallpaper: RefCell<Option<(isize, Option<Picture>)>>,
    /// 看的是屏幕上的哪一块
    frame: Cell<RECT>,
    sights: RefCell<Sights>,
}

#[derive(Default)]
struct Sights {
    view: View,
    /// `view` 里每个窗口的画面，次序不定。取不到的不在里面
    ready: Vec<Sight>,
}

/// 一个窗口的画面，和底下垫的黑。
struct Sight {
    pane: Pane,
    visual: ContainerVisual,
    backing: SpriteVisual,
    picture: Picture,
}

impl Scene {
    /// 按 `panes` 摆好各个窗口，没有变化时什么都不做。`aimed` 为真表示看的地方变了，全都要重摆，由调用方提交。
    fn show(&self, panes: &[Pane], aimed: bool) -> Result<()> {
        let view = View::new(panes, self.frame.get());
        let mut sights = self.sights.borrow_mut();
        let repapered = self.show_wallpaper(aimed);
        if view == sights.view && !repapered && !aimed {
            return Ok(());
        }
        log::trace!("玻璃背后有变化：{view:?}");
        let order = |view: &View| view.shown.iter().map(|p| p.window).collect::<Vec<_>>();
        let mut shuffled = order(&view) != order(&sights.view);
        let mut old = std::mem::take(&mut sights.ready);
        for pane in view.shown.iter().chain(&view.hidden) {
            let found = old
                .iter()
                .position(|sight| sight.pane.window == pane.window);
            let sight = match found.map(|index| old.swap_remove(index)) {
                Some(sight) => Ok(sight),
                None => {
                    shuffled = true;
                    Sight::new(self, *pane)
                }
            };
            // 窗口可能刚好关了，也有不让取的
            let moved = sight.and_then(|mut sight| {
                sight.follow(*pane, self.frame.get())?;
                Ok(sight)
            });
            match moved {
                Ok(sight) => sights.ready.push(sight),
                Err(error) => log::debug!("取不到窗口 {:#x} 的画面：{error}", pane.window),
            }
        }
        if shuffled {
            let children = self.windows.Children()?;
            children.RemoveAll()?;
            for pane in &view.shown {
                let sight = sights.ready.iter().find(|s| s.pane.window == pane.window);
                if let Some(sight) = sight {
                    children.InsertAtBottom(&sight.visual)?;
                }
            }
        }
        sights.view = view;
        if !aimed {
            // SAFETY: 设备有效
            unsafe { self.device.Commit() }?;
        }
        // 不再需要的画面这时才注销，免得还在屏幕上就没了
        drop(old);
        Ok(())
    }

    /// 让壁纸就位，没有变化时什么都不做。`aimed` 为真表示看的地方变了。返回有没有动过。
    fn show_wallpaper(&self, aimed: bool) -> bool {
        // SAFETY: 只读查询
        let desktop = unsafe { GetShellWindow() };
        let mut wallpaper = self.wallpaper.borrow_mut();
        let known = wallpaper
            .as_ref()
            .filter(|(of, _)| *of == desktop.0 as isize);
        if desktop.is_invalid() || (known.is_some() && !aimed) {
            return false;
        }
        let frame = self.frame.get();
        let mut origin = RECT::default();
        // SAFETY: 句柄失效时返回错误，矩形留空
        let _ = unsafe { GetWindowRect(desktop, &mut origin) };
        let source = RECT {
            left: frame.left - origin.left,
            top: frame.top - origin.top,
            right: frame.right - origin.left,
            bottom: frame.bottom - origin.top,
        };
        let properties = properties(size_of_rect(&frame), Some(source));
        let known = known.and_then(|(_, picture)| picture.as_ref());
        if known.is_some_and(|picture| picture.update(&properties).is_ok()) {
            return true;
        }
        let hang = || {
            let picture = Picture::create(self.window, desktop, &properties, &self.device)?;
            let children = self.root.Children()?;
            children.RemoveAll()?;
            children.InsertAtTop(&picture.wrap(&self.device)?)?;
            children.InsertAtTop(&self.windows)?;
            Ok::<_, windows::core::Error>(picture)
        };
        let picture =
            hang().inspect_err(|error| log::warn!("取不到壁纸，玻璃下没有窗口时会是空的：{error}"));
        *wallpaper = Some((desktop.0 as isize, picture.ok()));
        true
    }
}

impl Sight {
    fn new(scene: &Scene, pane: Pane) -> Result<Self> {
        let source = HWND(pane.window as *mut c_void);
        let picture = Picture::new(
            scene.window,
            source,
            size_of_rect(&pane.rect),
            &scene.device,
        )?;
        let visual = scene.compositor.CreateContainerVisual()?;
        let backing = backing(&scene.compositor)?;
        let children = visual.Children()?;
        children.InsertAtTop(&backing)?;
        children.InsertAtTop(&picture.wrap(&scene.device)?)?;
        let sight = Self {
            pane,
            visual,
            backing,
            picture,
        };
        sight.resize(&pane)?;
        Ok(sight)
    }

    /// 窗口挪动或者变了大小，画面跟过去。`frame` 是玻璃看着的那一块。
    fn follow(&mut self, pane: Pane, frame: RECT) -> Result<()> {
        let size = size_of_rect(&pane.rect);
        if size != size_of_rect(&self.pane.rect) {
            self.picture.update(&properties(size, None))?;
        }
        if size != size_of_rect(&self.pane.rect) || pane.solid != self.pane.solid {
            self.resize(&pane)?;
        }
        self.pane = pane;
        self.visual.SetOffset(Vector3 {
            X: (pane.rect.left - frame.left) as f32,
            Y: (pane.rect.top - frame.top) as f32,
            Z: 0.0,
        })
    }

    fn resize(&self, pane: &Pane) -> Result<()> {
        let SIZE { cx, cy } = size_of_rect(&pane.rect);
        let size = Vector2 {
            X: cx as f32,
            Y: cy as f32,
        };
        self.visual.SetSize(size)?;
        self.backing.SetSize(size)?;
        self.backing.SetIsVisible(pane.solid)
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

    const FRAME: RECT = rect(0, 900, 1920, 1032);

    /// `windows` 从上到下，编号从 1 起。返回露出来的和被挡住的编号。
    fn view(windows: &[(RECT, bool)]) -> (Vec<isize>, Vec<isize>) {
        let panes: Vec<Pane> = (1..)
            .zip(windows)
            .map(|(window, &(rect, solid))| Pane {
                window,
                rect,
                solid,
            })
            .collect();
        let View { shown, hidden } = View::new(&panes, FRAME);
        let numbers = |panes: Vec<Pane>| panes.into_iter().map(|pane| pane.window).collect();
        (numbers(shown), numbers(hidden))
    }

    #[test]
    fn 只关心压在取景范围里的窗口() {
        let over = rect(100, 100, 800, 901);
        let above = rect(100, 100, 800, 900);
        let beside = rect(1920, 0, 3000, 1080);
        let whole = rect(-8, -8, 1928, 1040);
        let windows = [over, above, beside, whole].map(|rect| (rect, true));
        assert_eq!(view(&windows), (vec![1, 4], vec![]));
    }

    #[test]
    fn 被完全挡住的单独列出来() {
        let whole = rect(-8, -8, 1928, 1040);
        let small = rect(300, 950, 500, 1000);
        // 小窗挡不住大的；大的下面全看不见
        assert_eq!(
            view(&[(small, true), (whole, true), (small, true), (whole, true)]),
            (vec![1, 2], vec![3, 4])
        );
        // 透明的浮层不挡
        assert_eq!(view(&[(whole, false), (whole, true)]), (vec![1, 2], vec![]));
        // 左右各半屏，拼起来挡住
        let (left, right) = (rect(0, 0, 960, 1040), rect(960, 0, 1920, 1040));
        assert_eq!(
            view(&[(left, true), (right, true), (whole, true)]),
            (vec![1, 2], vec![3])
        );
        // 中间露着一条缝
        let right = rect(961, 0, 1920, 1040);
        assert_eq!(
            view(&[(left, true), (right, true), (small, true), (whole, true)]),
            (vec![1, 2, 4], vec![3])
        );
    }
}
