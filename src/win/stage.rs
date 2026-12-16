//! 几个窗口的实时画面，摆在一个鼠标穿透的窗口里，压在展开的卡片上面。
//!
//! 画面由 DWM 直接画，我们不截屏；圆角、缩放和淡入都在合成器里完成，不占界面线程。

use windows::{
    UI::Composition::{Compositor, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual},
    Win32::{
        Foundation::{E_NOTIMPL, HWND, RECT, SIZE},
        Graphics::DirectComposition::IDCompositionDesktopDevice,
        System::WinRT::Composition::ICompositorDesktopInterop,
        UI::WindowsAndMessaging::*,
    },
    core::{Interface as _, PCWSTR, Result, w},
};
use windows_numerics::{Vector2, Vector3};

use super::{
    glass,
    live::{self, Picture},
};

const STAGE_CLASS: PCWSTR = w!("MiniDockStage");

/// 丢弃时销毁窗口。
pub struct Stage {
    window: HWND,
    target: DesktopWindowTarget,
    root: ContainerVisual,
    device: IDCompositionDesktopDevice,
    /// 取不到画面的为空，那张卡片上就只有应用图标
    cards: Vec<Option<Card>>,
}

struct Card {
    visual: ContainerVisual,
    backing: SpriteVisual,
    _picture: Picture,
}

impl Stage {
    /// `frame` 是窗口在屏幕上的位置，`cards` 是各个窗口和它的画面有多大，`radius` 是画面的圆角，都是物理像素。
    /// 先不显示。不能在 gpui 的 update 里调用。
    pub fn new(frame: RECT, cards: &[(isize, SIZE)], radius: f32) -> Result<Self> {
        let (compositor, device) = glass::compositor()?;
        let device = device.ok_or(E_NOTIMPL)?;
        let window = glass::create_window(STAGE_CLASS)?;
        let build = || {
            let interop: ICompositorDesktopInterop = compositor.cast()?;
            // SAFETY: window 是本线程的窗口，合成目标先于它释放
            let target = unsafe { interop.CreateDesktopWindowTarget(window, false) }?;
            let root = compositor.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let cards = cards.iter().map(|(source, size)| {
                let card = Card::new(&compositor, &device, window, *source, *size, radius);
                let card = card
                    .inspect_err(|error| log::warn!("取不到窗口 {source:#x} 的画面：{error}"))
                    .ok()?;
                root.Children().ok()?.InsertAtTop(&card.visual).ok()?;
                Some(card)
            });
            let cards = cards.collect();
            // SAFETY: window 是本线程的窗口，它的窗口过程不会进入 gpui
            unsafe {
                SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    frame.left,
                    frame.top,
                    frame.right - frame.left,
                    frame.bottom - frame.top,
                    SWP_NOACTIVATE,
                )?;
            }
            Ok((target, root, cards))
        };
        match build() {
            Ok((target, root, cards)) => Ok(Self {
                window,
                target,
                root,
                device,
                cards,
            }),
            Err(error) => {
                // SAFETY: 窗口刚由本线程创建，还没有别人用
                let _ = unsafe { DestroyWindow(window) };
                Err(error)
            }
        }
    }

    /// 给 [`show`] 用。
    pub fn window(&self) -> HWND {
        self.window
    }

    /// 第 `index` 个窗口的画面取到了没有。
    pub fn has(&self, index: usize) -> bool {
        self.cards.get(index).is_some_and(Option::is_some)
    }

    /// 第 `index` 张画面的左上角（窗口里的物理像素）、缩放和不透明度。改完一帧要 [`Self::commit`]。
    pub fn place(&self, index: usize, left: f32, top: f32, scale: f32, alpha: f32) -> Result<()> {
        let Some(Some(card)) = self.cards.get(index) else {
            return Ok(());
        };
        card.visual.SetOffset(Vector3 {
            X: left,
            Y: top,
            Z: 0.0,
        })?;
        card.visual.SetScale(Vector3 {
            X: scale,
            Y: scale,
            Z: 1.0,
        })?;
        card.visual.SetOpacity(alpha.clamp(0.0, 1.0))
    }

    /// 第 `index` 个窗口是不是快要关了。窗口一没，画面就是空的，先撤掉底下垫的黑，免得露出一块黑来。
    pub fn set_fading(&self, index: usize, fading: bool) -> Result<()> {
        match self.cards.get(index) {
            Some(Some(card)) => card.backing.SetIsVisible(!fading),
            _ => Ok(()),
        }
    }

    /// 撤掉第 `index` 张画面，其余的编号不变。
    pub fn remove(&mut self, index: usize) -> Result<()> {
        match self.cards.get_mut(index).and_then(Option::take) {
            Some(card) => self.root.Children()?.Remove(&card.visual),
            None => Ok(()),
        }
    }

    pub fn commit(&self) -> Result<()> {
        // SAFETY: 设备有效
        unsafe { self.device.Commit() }
    }
}

/// 让 [`Stage`] 的窗口显示出来，压在 `below` 上面。不能在 gpui 的 update 里调用。
pub fn show(window: HWND, below: HWND) {
    // SAFETY: 两个窗口都属于本线程。归 below 所有，系统会一直让它待在 below 之上
    unsafe {
        SetWindowLongPtrW(window, GWLP_HWNDPARENT, below.0 as isize);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, keep);
    }
}

impl Card {
    fn new(
        compositor: &Compositor,
        device: &IDCompositionDesktopDevice,
        host: HWND,
        source: isize,
        size: SIZE,
        radius: f32,
    ) -> Result<Self> {
        let picture = Picture::new(host, HWND(source as *mut _), size, device)?;
        let (width, height) = (size.cx as f32, size.cy as f32);
        let whole = Vector2 {
            X: width,
            Y: height,
        };
        let visual = compositor.CreateContainerVisual()?;
        visual.SetSize(whole)?;
        visual.SetOpacity(0.0)?;
        let clip = compositor.CreateRectangleClip()?;
        clip.SetRight(width)?;
        clip.SetBottom(height)?;
        let corner = Vector2 {
            X: radius,
            Y: radius,
        };
        clip.SetTopLeftRadius(corner)?;
        clip.SetTopRightRadius(corner)?;
        clip.SetBottomLeftRadius(corner)?;
        clip.SetBottomRightRadius(corner)?;
        visual.SetClip(&clip)?;
        let backing = live::backing(compositor)?;
        backing.SetSize(whole)?;
        let children = visual.Children()?;
        children.InsertAtTop(&backing)?;
        children.InsertAtTop(&picture.wrap(device)?)?;
        Ok(Self {
            visual,
            backing,
            _picture: picture,
        })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // 画面挂在窗口上，要先注销
        self.cards.clear();
        if let Err(error) = self.target.Close() {
            log::warn!("释放窗口画面失败：{error}");
        }
        // SAFETY: 窗口由本线程创建。它的主人先没了的话，系统已经把它一起销毁了
        unsafe {
            if IsWindow(Some(self.window)).as_bool()
                && let Err(error) = DestroyWindow(self.window)
            {
                log::warn!("销毁窗口画面失败：{error}");
            }
        }
    }
}
