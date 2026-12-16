//! dock 底板的玻璃，用系统合成器（Windows.UI.Composition）画在一个单独的窗口上。
//!
//! 系统自带的亚克力染色重、饱和度低，圆角固定 8 像素。这里自己搭，从下往上是：
//!
//! 1. 投影：只画在玻璃外面，不会从玻璃底下透上来把它弄脏；
//! 2. 玻璃本体：窗口背后的画面，提高饱和度后薄薄染一层色；
//! 3. 受光：上亮下暗的一层渐变；
//! 4. 边缘：往里渐隐的亮边，像有厚度的玻璃，最外面一圈是细高光。
//!
//! 窗口比玻璃大一圈，好放下投影；鼠标穿透，尺寸固定，玻璃在里面变宽变窄。全程在 DWM 里合成，
//! 不占 UI 线程。
//!
//! 液态玻璃把第 2 层换成 [`Lens`]：背后的画面基本清楚，到边缘被透镜弯进来。

use std::{
    cell::{Cell, OnceCell},
    ffi::c_void,
};

use windows::{
    Foundation::{IPropertyValue, PropertyValue},
    Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
    },
    System::DispatcherQueueController,
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionEffectSourceParameter, CompositionLinearGradientBrush,
            CompositionRoundedRectangleGeometry, CompositionStretch, CompositionSurfaceBrush,
            CompositionVisualSurface, Compositor, ContainerVisual, Desktop::DesktopWindowTarget,
            RectangleClip, ShapeVisual, SpriteVisual,
        },
        ViewManagement::UISettings,
    },
    Win32::{
        Foundation::{COLORREF, E_BOUNDS, E_NOTIMPL, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Direct2D::{CLSID_D2D1ColorMatrix, CLSID_D2D1GaussianBlur},
            DirectComposition::IDCompositionDesktopDevice,
            Dwm::{
                DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{
                Composition::ICompositorDesktopInterop,
                CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
                Graphics::Direct2D::{
                    GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop,
                    IGraphicsEffectD2D1Interop_Impl,
                },
            },
        },
        UI::WindowsAndMessaging::*,
    },
    core::{GUID, HSTRING, Interface as _, PCWSTR, Result, h, w},
};
use windows_core::implement;
use windows_numerics::{Vector2, Vector3};

use super::{
    live::{self, Live},
    peek,
};
use crate::config::Backdrop;

const GLASS_CLASS: PCWSTR = w!("MiniDockGlass");
/// 投影往外伸多远，逻辑像素。窗口四周至少要留出这么多
pub const SPREAD: f32 = 30.0;
/// 亮边往里渐隐的距离，逻辑像素
const RIM: f32 = 7.0;
/// 液态玻璃边缘的弧面有多宽，以及贴边处把画面往外拉多远，逻辑像素
const LENS: f32 = 15.0;
const PULL: f32 = 22.0;

/// 一种明暗下的玻璃配方。颜色分量都是 0~1。
struct Recipe {
    /// 背景还要模糊多少，逻辑像素。毛玻璃的背景由系统模糊过，不用再加
    blur: f32,
    /// 背景的饱和度倍数，鲜艳的底色透上来才像玻璃
    saturation: f32,
    /// 染色的灰度和占比。浅色时略低于纯白，玻璃压在白色窗口上才看得出来
    tint: f32,
    tint_amount: f32,
    /// 受光层在上沿的亮度，往下渐隐
    sheen: f32,
    /// 亮边在上沿、两侧、下沿贴边处的不透明度
    rim: [f32; 3],
    /// 最外一圈细高光沿渐变方向的不透明度
    highlight: [f32; 5],
    /// 高光渐变往右斜多少：0 是从上到下，1 是从左上到右下
    slant: f32,
    /// 远近两层投影
    ambient: Shadow,
    contact: Shadow,
    /// 纯色模式的灰度
    solid: f32,
}

/// 一层高斯投影。距离都是逻辑像素。
struct Shadow {
    opacity: f32,
    blur: f32,
    drop: f32,
}

const FROST_LIGHT: Recipe = Recipe {
    blur: 0.0,
    saturation: 2.0,
    tint: 0.86,
    tint_amount: 0.28,
    sheen: 0.22,
    rim: [0.34, 0.12, 0.2],
    highlight: [0.95, 0.6, 0.4, 0.5, 0.6],
    slant: 0.0,
    ambient: Shadow {
        opacity: 0.24,
        blur: 11.0,
        drop: 5.0,
    },
    contact: Shadow {
        opacity: 0.3,
        blur: 1.6,
        drop: 0.6,
    },
    solid: 0.95,
};
const FROST_DARK: Recipe = Recipe {
    blur: 0.0,
    saturation: 1.9,
    tint: 0.07,
    tint_amount: 0.5,
    sheen: 0.09,
    rim: [0.14, 0.04, 0.08],
    highlight: [0.46, 0.26, 0.14, 0.19, 0.24],
    slant: 0.0,
    ambient: Shadow {
        opacity: 0.42,
        blur: 12.0,
        drop: 6.0,
    },
    contact: Shadow {
        opacity: 0.5,
        blur: 1.6,
        drop: 0.6,
    },
    solid: 0.17,
};

/// 液态玻璃：几乎不染色，质感靠折射和左上、右下两处强高光。
const LIQUID_LIGHT: Recipe = Recipe {
    blur: 2.5,
    saturation: 1.5,
    tint: 0.95,
    tint_amount: 0.14,
    sheen: 0.12,
    rim: [0.3, 0.1, 0.22],
    highlight: [1.0, 0.45, 0.18, 0.45, 0.95],
    slant: 1.0,
    ..FROST_LIGHT
};
const LIQUID_DARK: Recipe = Recipe {
    blur: 2.5,
    saturation: 1.5,
    tint: 0.05,
    tint_amount: 0.32,
    sheen: 0.06,
    rim: [0.16, 0.04, 0.12],
    highlight: [0.8, 0.28, 0.1, 0.28, 0.7],
    slant: 1.0,
    ..FROST_DARK
};

/// 离边缘 `depth` 处看到的是离边缘多远的画面，逻辑像素。边缘是一圈圆弧形的凸面，光线往里折，
/// 所以贴边处看到的反而是更靠里的地方；过了弧面就不再弯。
fn bend(depth: f32) -> f32 {
    let rise = (1.0 - depth / LENS).clamp(0.0, 1.0);
    depth + PULL * (1.0 - (1.0 - rise * rise).sqrt())
}

/// 弧面要拆成哪几圈：每圈从离边缘多远开始、显示离边缘多远的画面，物理像素，从外到内。
///
/// 每多一圈显卡就多画一层，所以贴边弯得急的地方密、靠里弯得缓的地方疏，相邻两圈错开得不多就行。
/// 最后一圈不弯，就是玻璃的中间。
fn rings(scale: f32, line: f32) -> Vec<(f32, f32)> {
    const JUMP: f32 = 1.5;
    let pull = |depth: f32| bend(depth / scale) * scale - depth;
    let edge = LENS * scale;
    let mut rings = Vec::new();
    let mut depth = 0.0;
    while depth < edge {
        let mut next = depth + line;
        while next < edge && pull(depth) - pull(next + line) <= JUMP * line {
            next += line;
        }
        // 取这一圈中线上的弯曲程度
        rings.push((depth, depth + pull((depth + next) * 0.5)));
        depth = next;
    }
    rings.push((depth, depth));
    rings
}

/// 放大时玻璃每帧都在变宽，取景范围按这么多物理像素取整，不用每帧重建贴图
const STEP: f32 = 128.0;

/// 玻璃左右占着 `start..end`，要处理背景的哪一段。两边多留一点给模糊用；只处理这一块而不是整个窗口，
/// 显卡的负担小得多。
fn region(start: f32, end: f32, limit: f32) -> (f32, f32) {
    const MARGIN: f32 = 16.0;
    (
        (((start - MARGIN) / STEP).floor() * STEP).max(0.0),
        (((end + MARGIN) / STEP).ceil() * STEP).min(limit),
    )
}

impl Shadow {
    /// 离玻璃边缘 `distance` 处，上沿、两侧、下沿的不透明度。投影整体下移，所以上浅下深。
    fn around(&self, distance: f32) -> [f32; 3] {
        [self.drop, 0.0, -self.drop].map(|shift| {
            // 直边投影的剖面是高斯积分，用 logistic 近似，误差不到 1%
            self.opacity / (1.0 + (1.7 * (distance + shift) / self.blur).exp())
        })
    }
}

impl Recipe {
    /// 离边缘 `distance`（往外为正，逻辑像素）的那一圈在上、中、下三处的颜色。
    fn ring(&self, distance: f32) -> [Color; 3] {
        if distance > 0.0 {
            // 在窗口边上收到 0，免得投影被切出一条直线
            let fade = ((SPREAD - distance) / (SPREAD * 0.4)).clamp(0.0, 1.0);
            let (far, near) = (self.ambient.around(distance), self.contact.around(distance));
            std::array::from_fn(|i| gray(0.0, (far[i] + near[i]).min(1.0) * fade))
        } else {
            let depth = (1.0 + distance / RIM).clamp(0.0, 1.0);
            self.rim.map(|alpha| gray(1.0, alpha * depth * depth))
        }
    }
}

/// 与玻璃同心的一圈描边。投影和亮边都由许多 1 像素宽的圈拼成：不用位图，
/// 改大小时只改几何，玻璃底下也不会有投影。
struct Ring {
    geometry: CompositionRoundedRectangleGeometry,
    brush: CompositionLinearGradientBrush,
    /// 描边中线离玻璃边缘的距离，物理像素，往外为正
    outset: f32,
}

/// 液态玻璃的本体。系统合成器不能跑自定义着色器，折射用同心的一圈圈拼：每圈 1 像素宽，把背景按
/// 不同比例缩放，合起来就是连续的弯曲。
struct Lens {
    live: Live,
    /// 清晰的实时画面，和模糊、调色之后的成品，都只有玻璃附近那一块（见 [`region`]）
    raw: CompositionVisualSurface,
    toned: SpriteVisual,
    cooked: CompositionVisualSurface,
    /// 从外到内，后一圈盖住前一圈的中间
    bands: Vec<Band>,
    visual: ContainerVisual,
    frame: Cell<RECT>,
    region: Cell<Option<[f32; 3]>>,
}

struct Band {
    sprite: SpriteVisual,
    clip: RectangleClip,
    brush: CompositionSurfaceBrush,
    /// 这一圈离玻璃边缘多远，以及显示离边缘多远的画面，物理像素
    depth: f32,
    source: f32,
}

pub struct Glass {
    window: HWND,
    compositor: Compositor,
    /// 为空时用的是公开的合成器，改动自动提交，但做不了液态玻璃
    device: Option<IDCompositionDesktopDevice>,
    target: DesktopWindowTarget,
    /// 第一次用到时才创建
    lens: OnceCell<Option<Lens>>,
    body: ContainerVisual,
    fill: SpriteVisual,
    sheen: SpriteVisual,
    clip: RectangleClip,
    edges: ShapeVisual,
    rings: Vec<Ring>,
    highlight: Ring,
    scale: f32,
    placed: Cell<Option<(RECT, RECT, i32)>>,
}

impl Glass {
    /// 创建玻璃窗口，先不显示。
    pub fn new(scale: f32) -> Result<Self> {
        let window = create_window(GLASS_CLASS)?;
        Self::compose(window, scale).inspect_err(|_| {
            // SAFETY: 窗口刚由本线程创建，还没有别人用
            let _ = unsafe { DestroyWindow(window) };
        })
    }

    fn compose(window: HWND, scale: f32) -> Result<Self> {
        let (compositor, device) = compositor()?;
        let interop: ICompositorDesktopInterop = compositor.cast()?;
        // SAFETY: window 是本线程的窗口，合成目标先于它释放
        let target = unsafe { interop.CreateDesktopWindowTarget(window, false) }?;

        let root = compositor.CreateContainerVisual()?;
        let body = compositor.CreateContainerVisual()?;
        let fill = compositor.CreateSpriteVisual()?;
        let sheen = compositor.CreateSpriteVisual()?;
        let whole = Vector2 { X: 1.0, Y: 1.0 };
        root.SetRelativeSizeAdjustment(whole)?;
        fill.SetRelativeSizeAdjustment(whole)?;
        sheen.SetRelativeSizeAdjustment(whole)?;
        let clip = compositor.CreateRectangleClip()?;
        body.SetClip(&clip)?;
        body.Children()?.InsertAtTop(&fill)?;
        body.Children()?.InsertAtTop(&sheen)?;
        let edges = compositor.CreateShapeVisual()?;
        root.Children()?.InsertAtTop(&body)?;
        root.Children()?.InsertAtTop(&edges)?;
        target.SetRoot(&root)?;

        let line = hairline(scale);
        let count = |length: f32| (length * scale / line).ceil() as i32;
        let rings = (-count(RIM)..count(SPREAD))
            .map(|i| Ring::new(&compositor, &edges, (i as f32 + 0.5) * line, line))
            .collect::<Result<_>>()?;
        Ok(Self {
            window,
            highlight: Ring::new(&compositor, &edges, -0.5 * line, line)?,
            rings,
            compositor,
            device,
            target,
            lens: OnceCell::new(),
            body,
            fill,
            sheen,
            clip,
            edges,
            scale,
            placed: Cell::new(None),
        })
    }

    pub fn window(&self) -> HWND {
        self.window
    }

    pub fn set_theme(&self, backdrop: Backdrop, dark: bool) -> Result<()> {
        let compositor = &self.compositor;
        // 系统关掉“透明效果”（包括省电模式）后取不到窗口背后的画面，用户也不想看到
        let clear = UISettings::new()?.AdvancedEffectsEnabled()?;
        let lens = match backdrop {
            Backdrop::Liquid if clear => self.lens(),
            _ => None,
        };
        let recipe = match (lens.is_some(), dark) {
            (true, false) => &LIQUID_LIGHT,
            (true, true) => &LIQUID_DARK,
            (false, false) => &FROST_LIGHT,
            (false, true) => &FROST_DARK,
        };
        if let Some(Some(created)) = self.lens.get() {
            created.visual.SetIsVisible(lens.is_some())?;
        }
        self.fill.SetIsVisible(lens.is_none())?;
        if let Some(lens) = lens {
            lens.tone(compositor, recipe, self.scale)?;
            // 下次摆放时重新取景：壁纸可能换了来源
            lens.frame.set(RECT::default());
            self.placed.set(None);
        } else if clear && backdrop != Backdrop::Solid {
            // 系统给的画面已经模糊过，半径和 mac 的差不多；再模糊只会把颜色抹平
            let backdrop = compositor.CreateHostBackdropBrush()?;
            let brush = material(compositor, recipe, self.scale, &backdrop.cast()?)?;
            self.fill.SetBrush(&brush)?;
        } else {
            let color = gray(recipe.solid, 1.0);
            self.fill
                .SetBrush(&compositor.CreateColorBrushWithColor(color)?)?;
        }

        let sheen = gradient(compositor, 0.0)?;
        // 中段就已经很淡，光像是落在上半截
        let levels = [1.0, 0.3, 0.0].map(|level| gray(1.0, recipe.sheen * level));
        set_stops(compositor, &sheen, &levels)?;
        self.sheen.SetBrush(&sheen)?;

        for ring in &self.rings {
            set_stops(
                compositor,
                &ring.brush,
                &recipe.ring(ring.outset / self.scale),
            )?;
        }
        let highlight = recipe.highlight.map(|alpha| gray(1.0, alpha));
        self.highlight.brush.SetEndPoint(Vector2 {
            X: recipe.slant,
            Y: 1.0,
        })?;
        set_stops(compositor, &self.highlight.brush, &highlight)?;
        self.commit()
    }

    fn lens(&self) -> Option<&Lens> {
        let create = || {
            let device = self.device.as_ref()?;
            Lens::new(self.window, &self.compositor, device, self.scale)
                .and_then(|lens| {
                    self.body
                        .Children()?
                        .InsertAbove(&lens.visual, &self.fill)?;
                    Ok(lens)
                })
                .inspect_err(|error| log::warn!("液态玻璃不可用，改用毛玻璃：{error}"))
                .ok()
        };
        self.lens.get_or_init(create).as_ref()
    }

    /// `frame` 是窗口在屏幕上的位置，`glass` 是玻璃在屏幕上的位置，单位都是物理像素。
    pub fn place(&self, frame: RECT, glass: RECT, radius: i32) -> Result<()> {
        let place = Some((frame, glass, radius));
        if self.placed.replace(place) == place {
            return Ok(());
        }
        let [left, top, width, height, radius] = [
            glass.left - frame.left,
            glass.top - frame.top,
            glass.right - glass.left,
            glass.bottom - glass.top,
            radius,
        ]
        .map(|v| v as f32);
        if let Some(Some(lens)) = self.lens.get() {
            lens.place(frame, at(left, top), width, height, radius)?;
        }
        self.body.SetOffset(at(left, top))?;
        self.body.SetSize(Vector2 {
            X: width,
            Y: height,
        })?;
        let corner = square(radius);
        self.clip.SetRight(width)?;
        self.clip.SetBottom(height)?;
        self.clip.SetTopLeftRadius(corner)?;
        self.clip.SetTopRightRadius(corner)?;
        self.clip.SetBottomLeftRadius(corner)?;
        self.clip.SetBottomRightRadius(corner)?;

        let margin = (SPREAD * self.scale).ceil() + 2.0;
        self.edges.SetOffset(at(left - margin, top - margin))?;
        self.edges.SetSize(Vector2 {
            X: width + margin * 2.0,
            Y: height + margin * 2.0,
        })?;
        for ring in self.rings.iter().chain([&self.highlight]) {
            ring.geometry.SetOffset(square(margin - ring.outset))?;
            ring.geometry.SetSize(Vector2 {
                X: (width + ring.outset * 2.0).max(0.0),
                Y: (height + ring.outset * 2.0).max(0.0),
            })?;
            ring.geometry
                .SetCornerRadius(square((radius + ring.outset).max(0.0)))?;
        }
        self.commit()
    }

    fn commit(&self) -> Result<()> {
        match &self.device {
            // SAFETY: 设备有效
            Some(device) => unsafe { device.Commit() },
            None => Ok(()),
        }
    }
}

impl Lens {
    fn new(
        window: HWND,
        compositor: &Compositor,
        device: &IDCompositionDesktopDevice,
        scale: f32,
    ) -> Result<Self> {
        let live = Live::new(window, compositor, device)?;
        let raw = compositor.CreateVisualSurface()?;
        raw.SetSourceVisual(live.visual())?;
        let toned = compositor.CreateSpriteVisual()?;
        let cooked = compositor.CreateVisualSurface()?;
        cooked.SetSourceVisual(&toned)?;

        let visual = compositor.CreateContainerVisual()?;
        visual.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        let line = hairline(scale);
        let bands = rings(scale, line)
            .into_iter()
            .map(|(depth, source)| {
                let band = Band::new(compositor, &cooked, depth, source)?;
                visual.Children()?.InsertAtTop(&band.sprite)?;
                Ok(band)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            live,
            raw,
            toned,
            cooked,
            bands,
            visual,
            frame: Cell::default(),
            region: Cell::new(None),
        })
    }

    fn tone(&self, compositor: &Compositor, recipe: &Recipe, scale: f32) -> Result<()> {
        let raw = compositor.CreateSurfaceBrushWithSurface(&self.raw)?;
        raw.SetStretch(CompositionStretch::None)?;
        let brush = material(compositor, recipe, scale, &raw.cast()?)?;
        self.toned.SetBrush(&brush)
    }

    fn place(
        &self,
        frame: RECT,
        origin: Vector3,
        width: f32,
        height: f32,
        radius: f32,
    ) -> Result<()> {
        let (frame_width, frame_height) = (
            (frame.right - frame.left) as f32,
            (frame.bottom - frame.top) as f32,
        );
        if self.frame.replace(frame) != frame {
            self.live.visual().SetSize(Vector2 {
                X: frame_width,
                Y: frame_height,
            })?;
            self.live.capture(frame)?;
        }
        let (left, right) = region(origin.X, origin.X + width, frame_width);
        // 上下取整个窗口：本来就高不了多少，dock 滑出屏幕的途中也不用换范围
        let region = Some([left, right, frame_height]);
        if self.region.replace(region) != region {
            let size = Vector2 {
                X: right - left,
                Y: frame_height,
            };
            self.raw.SetSourceOffset(Vector2 { X: left, Y: 0.0 })?;
            self.raw.SetSourceSize(size)?;
            self.toned.SetSize(size)?;
            self.cooked.SetSourceSize(size)?;
        }
        let origin = at(origin.X - left, origin.Y);
        for band in &self.bands {
            band.place(origin, width, height, radius)?;
        }
        Ok(())
    }
}

impl Band {
    fn new(
        compositor: &Compositor,
        picture: &CompositionVisualSurface,
        depth: f32,
        source: f32,
    ) -> Result<Self> {
        let sprite = compositor.CreateSpriteVisual()?;
        sprite.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        let clip = compositor.CreateRectangleClip()?;
        clip.SetLeft(depth)?;
        clip.SetTop(depth)?;
        sprite.SetClip(&clip)?;
        let brush = compositor.CreateSurfaceBrushWithSurface(picture)?;
        brush.SetStretch(CompositionStretch::None)?;
        brush.SetHorizontalAlignmentRatio(0.0)?;
        brush.SetVerticalAlignmentRatio(0.0)?;
        sprite.SetBrush(&brush)?;
        Ok(Self {
            sprite,
            clip,
            brush,
            depth,
            source,
        })
    }

    /// 把画面里离玻璃边缘 `source` 的矩形，缩放到离边缘 `depth` 的矩形上。
    fn place(&self, origin: Vector3, width: f32, height: f32, radius: f32) -> Result<()> {
        self.clip.SetRight(width - self.depth)?;
        self.clip.SetBottom(height - self.depth)?;
        let corner = square((radius - self.depth).max(0.0));
        self.clip.SetTopLeftRadius(corner)?;
        self.clip.SetTopRightRadius(corner)?;
        self.clip.SetBottomLeftRadius(corner)?;
        self.clip.SetBottomRightRadius(corner)?;
        let fit = |length: f32| {
            (length - self.depth * 2.0).max(1.0) / (length - self.source * 2.0).max(1.0)
        };
        let (x, y) = (fit(width), fit(height));
        self.brush.SetScale(Vector2 { X: x, Y: y })?;
        self.brush.SetOffset(Vector2 {
            X: self.depth - (origin.X + self.source) * x,
            Y: self.depth - (origin.Y + self.source) * y,
        })
    }
}

impl Drop for Glass {
    fn drop(&mut self) {
        // 背景画面挂在窗口上，要先注销
        self.lens.take();
        if let Err(error) = self.target.Close() {
            log::warn!("释放玻璃失败：{error}");
        }
        // SAFETY: 窗口由本线程创建；归它所有的窗口要由调用方先解除关系
        if let Err(error) = unsafe { DestroyWindow(self.window) } {
            log::warn!("销毁玻璃窗口失败：{error}");
        }
    }
}

impl Ring {
    fn new(
        compositor: &Compositor,
        edges: &ShapeVisual,
        outset: f32,
        thickness: f32,
    ) -> Result<Self> {
        let geometry = compositor.CreateRoundedRectangleGeometry()?;
        let brush = gradient(compositor, 0.0)?;
        let shape = compositor.CreateSpriteShapeWithGeometry(&geometry)?;
        shape.SetStrokeBrush(&brush)?;
        shape.SetStrokeThickness(thickness)?;
        edges.Shapes()?.Append(&shape)?;
        Ok(Self {
            geometry,
            brush,
            outset,
        })
    }
}

/// 内容全部由合成器画、鼠标穿透的置顶窗口，先不显示。
pub(super) fn create_window(class: PCWSTR) -> Result<HWND> {
    extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        // SAFETY: 原样交给系统
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    // SAFETY: 窗口类只注册一次（重复注册会失败，忽略即可）；属性传的是局部变量的地址和大小
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        // 窗口自己没有位图；鼠标穿透到下面，dock 的鼠标由底板接收
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT,
            class,
            w!("mini-dock"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)?;
        let on = 1i32;
        for attribute in [DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_TRANSITIONS_FORCEDISABLED] {
            let value = (&raw const on).cast::<c_void>();
            DwmSetWindowAttribute(window, attribute, value, size_of::<i32>() as u32)?;
        }
        peek::exclude(window);
        Ok(window)
    }
}

/// 从上到下、往右斜 `slant` 的渐变，颜色由 [`set_stops`] 填。
fn gradient(compositor: &Compositor, slant: f32) -> Result<CompositionLinearGradientBrush> {
    let brush = compositor.CreateLinearGradientBrush()?;
    brush.SetEndPoint(Vector2 { X: slant, Y: 1.0 })?;
    Ok(brush)
}

/// 背景经过模糊、调色之后的画刷。
fn material(
    compositor: &Compositor,
    recipe: &Recipe,
    scale: f32,
    backdrop: &CompositionBrush,
) -> Result<CompositionBrush> {
    let name = h!("backdrop");
    let mut source = CompositionEffectSourceParameter::Create(name)?.cast()?;
    if recipe.blur > 0.0 {
        source = blur_effect(recipe.blur * scale, &source)?.cast()?;
    }
    let effect = color_effect(recipe, &source)?;
    let brush = compositor.CreateEffectFactory(&effect)?.CreateBrush()?;
    brush.SetSourceParameter(name, backdrop)?;
    brush.cast()
}

fn set_stops(
    compositor: &Compositor,
    brush: &CompositionLinearGradientBrush,
    colors: &[Color],
) -> Result<()> {
    let stops = brush.ColorStops()?;
    stops.Clear()?;
    for (index, color) in colors.iter().enumerate() {
        let offset = index as f32 / (colors.len() - 1) as f32;
        stops.Append(&compositor.CreateColorGradientStopWithOffsetAndColor(offset, *color)?)?;
    }
    Ok(())
}

/// 一圈描边的粗细，物理像素。取整数才不会发虚
fn hairline(scale: f32) -> f32 {
    scale.floor().max(1.0)
}

/// 合成器，以及提交改动用的设备（见 [`Glass::device`]）。
type Engine = (Compositor, Option<IDCompositionDesktopDevice>);

/// 本线程共用的合成器。它要求线程上有 DispatcherQueue，gpui 没建，这里补上。
pub(super) fn compositor() -> Result<Engine> {
    thread_local! {
        static SHARED: OnceCell<(Engine, DispatcherQueueController)> = const { OnceCell::new() };
    }
    SHARED.with(|shared| {
        if let Some((engine, _)) = shared.get() {
            return Ok(engine.clone());
        }
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        // SAFETY: options 已填好；本线程的消息循环由 gpui 运行
        let queue = unsafe { CreateDispatcherQueueController(options) }?;
        let engine = match live::compositor() {
            Ok((compositor, device)) => (compositor, Some(device)),
            Err(error) => {
                log::warn!("只能用公开的合成器，没有液态玻璃：{error}");
                (Compositor::new()?, None)
            }
        };
        let _ = shared.set((engine.clone(), queue));
        Ok(engine)
    })
}

/// 一个内置的 Direct2D 效果。系统只认 COM 接口，所以要包一层。
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct Effect {
    id: GUID,
    /// 顺序与 Direct2D 文档里的属性编号一致
    properties: Vec<IPropertyValue>,
    source: IGraphicsEffectSource,
}

impl IGraphicsEffectSource_Impl for Effect_Impl {}

impl IGraphicsEffect_Impl for Effect_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(HSTRING::new())
    }

    fn SetName(&self, _: &HSTRING) -> Result<()> {
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for Effect_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(self.id)
    }

    /// 只有要按名字做属性动画时才用得到。
    fn GetNamedPropertyMapping(
        &self,
        _: &PCWSTR,
        _: *mut u32,
        _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(self.properties.len() as u32)
    }

    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        let property = self.properties.get(index as usize);
        property.cloned().ok_or_else(|| E_BOUNDS.into())
    }

    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(E_BOUNDS.into())
        }
    }

    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

fn blur_effect(radius: f32, source: &IGraphicsEffectSource) -> Result<IGraphicsEffect> {
    const BALANCED: u32 = 1;
    // 边缘按最外圈像素延伸，否则靠边会发暗
    const HARD_BORDER: u32 = 1;
    let effect = Effect {
        id: CLSID_D2D1GaussianBlur,
        properties: vec![
            PropertyValue::CreateSingle(radius)?.cast()?,
            PropertyValue::CreateUInt32(BALANCED)?.cast()?,
            PropertyValue::CreateUInt32(HARD_BORDER)?.cast()?,
        ],
        source: source.clone(),
    };
    Ok(effect.into())
}

fn color_effect(recipe: &Recipe, source: &IGraphicsEffectSource) -> Result<IGraphicsEffect> {
    const PREMULTIPLIED: u32 = 1;
    let effect = Effect {
        id: CLSID_D2D1ColorMatrix,
        properties: vec![
            PropertyValue::CreateSingleArray(&color_matrix(recipe))?.cast()?,
            PropertyValue::CreateUInt32(PREMULTIPLIED)?.cast()?,
            // 提高饱和度后会超出 0~1
            PropertyValue::CreateBoolean(true)?.cast()?,
        ],
        source: source.clone(),
    };
    Ok(effect.into())
}

/// 先调饱和度，再按比例混入染色，合成一个 5×4 矩阵。行是输入 R、G、B、A、1，列是输出 R、G、B、A；
/// 输出固定为不透明。
fn color_matrix(recipe: &Recipe) -> [f32; 20] {
    const LUMINANCE: [f32; 3] = [0.2126, 0.7152, 0.0722];
    let keep = 1.0 - recipe.tint_amount;
    let mut matrix = [0.0; 20];
    for (input, weight) in LUMINANCE.into_iter().enumerate() {
        for output in 0..3 {
            let own = if input == output {
                recipe.saturation
            } else {
                0.0
            };
            matrix[input * 4 + output] = keep * (weight * (1.0 - recipe.saturation) + own);
        }
    }
    matrix[16..19].fill(recipe.tint * recipe.tint_amount);
    matrix[19] = 1.0;
    matrix
}

fn gray(level: f32, alpha: f32) -> Color {
    let byte = |v: f32| (v * 255.0).round() as u8;
    Color {
        A: byte(alpha),
        R: byte(level),
        G: byte(level),
        B: byte(level),
    }
}

fn square(value: f32) -> Vector2 {
    Vector2 { X: value, Y: value }
}

fn at(x: f32, y: f32) -> Vector3 {
    Vector3 { X: x, Y: y, Z: 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(recipe: &Recipe, rgb: [f32; 3]) -> [f32; 4] {
        let input = [rgb[0], rgb[1], rgb[2], 1.0, 1.0];
        let matrix = color_matrix(recipe);
        std::array::from_fn(|out| (0..5).map(|i| input[i] * matrix[i * 4 + out]).sum())
    }

    #[test]
    fn 灰色只受染色影响() {
        for recipe in [&FROST_LIGHT, &FROST_DARK, &LIQUID_LIGHT, &LIQUID_DARK] {
            let [r, g, b, a] = apply(recipe, [0.5; 3]);
            let expected = 0.5 * (1.0 - recipe.tint_amount) + recipe.tint * recipe.tint_amount;
            assert!((r - expected).abs() < 1e-5 && (g - r).abs() < 1e-5 && (b - r).abs() < 1e-5);
            assert_eq!(a, 1.0);
        }
    }

    #[test]
    fn 彩色更鲜艳() {
        let [r, _, b, _] = apply(&FROST_LIGHT, [0.6, 0.4, 0.3]);
        // 染色会按比例压低反差，除回去之后应当大于原来的 0.3
        assert!((r - b) / (1.0 - FROST_LIGHT.tint_amount) > 0.3 * 1.5);
    }

    #[test]
    fn 压在白色和黑色上都看得出来() {
        let [white, ..] = apply(&FROST_LIGHT, [1.0; 3]);
        assert!((0.9..0.98).contains(&white), "{white}");
        let [black, ..] = apply(&FROST_DARK, [0.0; 3]);
        assert!((0.01..0.1).contains(&black), "{black}");
    }

    #[test]
    fn 投影向外渐隐且上浅下深() {
        for recipe in [&FROST_LIGHT, &FROST_DARK, &LIQUID_LIGHT, &LIQUID_DARK] {
            let mut last = recipe.ring(0.5);
            for step in 1..SPREAD as i32 {
                let next = recipe.ring(step as f32 + 0.5);
                assert!(last.iter().zip(&next).all(|(a, b)| a.A >= b.A));
                assert!(next[0].A <= next[1].A && next[1].A <= next[2].A);
                last = next;
            }
            assert!(recipe.ring(SPREAD).iter().all(|color| color.A == 0));
        }
    }

    #[test]
    fn 折射只发生在边缘() {
        assert_eq!(bend(LENS), LENS);
        assert_eq!(bend(LENS + 5.0), LENS + 5.0);
        assert!((bend(0.0) - PULL).abs() < 1e-3);
        // 往里弯得越来越少，弧面内侧接得上
        let pull = |depth: f32| bend(depth) - depth;
        for step in 1..=LENS as i32 {
            assert!(pull(step as f32) < pull(step as f32 - 1.0));
        }
        assert!(pull(LENS - 1.0) < 0.1);
    }

    #[test]
    fn 取景范围罩住玻璃且不超出窗口() {
        assert_eq!(region(904.0, 1016.0, 1920.0), (768.0, 1152.0));
        // 小幅变宽不换范围
        assert_eq!(region(890.0, 1030.0, 1920.0), (768.0, 1152.0));
        assert_eq!(region(10.0, 1900.0, 1920.0), (0.0, 1920.0));
    }

    #[test]
    fn 折射圈由密到疏() {
        for scale in [1.0, 1.25, 2.0] {
            let rings = rings(scale, hairline(scale));
            assert_eq!(rings[0].0, 0.0);
            assert!(rings.len() < 15, "{}", rings.len());
            let widths: Vec<f32> = rings.windows(2).map(|w| w[1].0 - w[0].0).collect();
            assert!(widths.iter().all(|width| *width > 0.0));
            let (center, source) = *rings.last().unwrap();
            assert!(center == source && center >= LENS * scale);
            // 越靠里，画面被拉开得越少
            assert!(rings.windows(2).all(|w| w[0].1 - w[0].0 > w[1].1 - w[1].0));
        }
    }
}
