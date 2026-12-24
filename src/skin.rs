//! 一条任务栏的皮肤：把它裁成几段小岛，再配上两层鼠标穿透的装饰窗口。
//!
//! - 上层紧贴在任务栏上面：描边高光和投影，还有插件的内容。裁剪的边缘没有抗锯齿，靠描边盖住。
//! - 下层紧贴在任务栏身后：底色。系统的毛玻璃会把它柔化成淡彩，图标不受影响。
//!
//! 全程不碰资源管理器的进程。两层窗口也不能认任务栏做主人：那样它会同步等我们，我们一卡它就跟着卡。

use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionRoundedRectangleGeometry, CompositionSpriteShape,
            Compositor, Desktop::DesktopWindowTarget, ShapeVisual,
        },
    },
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Dwm::{
            DWMWA_EXCLUDED_FROM_PEEK, DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
        },
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::WindowsAndMessaging::*,
    },
    core::{Interface as _, PCWSTR, Result, w},
};
use windows_numerics::Vector2;

use mini_dock_core::config::{Config, Corner};

use crate::{
    bars,
    layout::{self, INSET, Island, Kind},
    motion::Spring,
    plugins::Shown,
    scan::Scan,
    tiles::{Painter, Strip},
};

const CLASS: PCWSTR = w!("MiniDockPane");
/// 投影分几圈，每圈一个逻辑像素
const RINGS: usize = 9;
/// 上层窗口比任务栏高出多少，给投影留地方
const ROOM: f32 = 8.0;

/// 画成什么颜色。
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    pub config: Config,
    pub dark: bool,
    /// 底色从左到右的渐变，空的就不垫
    pub base: Vec<Color>,
}

pub struct Skin {
    pub bar: HWND,
    rect: RECT,
    scale: f32,
    look: Look,
    compositor: Compositor,
    over: Pane,
    under: Pane,
    pieces: Vec<Piece>,
    /// 插件的内容，一次都没有过时为空
    strip: Option<Strip>,
    /// 插件的内容要多宽，没有时为 0
    need: f32,
    /// 整条模式下插件的内容写在哪里
    slot: Option<(f32, f32)>,
    /// 我们裁成的外框，和现在的对不上就是被系统改回去了
    clipped: Option<RECT>,
    /// 正在张开回到整条，走完就恢复原样
    leaving: bool,
}

/// 一段小岛。
struct Piece {
    kind: Kind,
    left: Spring,
    right: Spring,
    /// 正在合拢消失
    gone: bool,
    shapes: Shapes,
}

struct Shapes {
    base: Option<Rounded>,
    rim: Option<Rounded>,
    hairline: Option<Rounded>,
    rings: Vec<Rounded>,
}

impl Skin {
    pub fn new(scan: &Scan, look: Look, compositor: &Compositor) -> Result<Self> {
        let mut skin = Self {
            bar: HWND(scan.bar as _),
            rect: scan.rect,
            scale: scan.scale,
            look,
            compositor: compositor.clone(),
            over: Pane::new(compositor)?,
            under: Pane::new(compositor)?,
            pieces: Vec::new(),
            strip: None,
            need: 0.0,
            slot: None,
            clipped: None,
            leaving: false,
        };
        skin.place()?;
        skin.follow(scan)?;
        Ok(skin)
    }

    /// 任务栏的按钮、位置或大小变了。返回插件的内容要不要重画。
    pub fn follow(&mut self, scan: &Scan) -> Result<bool> {
        if self.leaving {
            return Ok(false);
        }
        let resized = (self.rect, self.scale) != (scan.rect, scan.scale);
        if resized {
            (self.rect, self.scale) = (scan.rect, scan.scale);
            self.pieces.clear();
            self.place()?;
        }
        let (split, width) = (self.look.config.split, self.width());
        let plan = layout::plan(&scan.buttons, width, self.scale, split, self.need);
        self.slot = plan.slot.filter(|_| !split);
        if plan.islands.is_empty() {
            // 读不到按钮：宁可不好看，也不能把任务栏裁没了
            self.pieces.clear();
            self.reset()?;
        } else {
            self.arrange(&plan.islands)?;
        }
        Ok(resized)
    }

    /// 重画插件的内容，宽度变了就重新排。没有插件时 `tiles` 为空。
    pub fn fill(
        &mut self,
        painter: Option<&Painter>,
        tiles: &[Shown],
        scan: Option<&Scan>,
    ) -> Result<()> {
        if self.leaving {
            return Ok(());
        }
        let mut need = 0.0;
        if let Some(painter) = painter {
            need = painter.measure(tiles, self.scale)?;
            let size = (need, self.height());
            let fits = |strip: &Strip| strip.size == size;
            if need > 0.0 && !self.strip.as_ref().is_some_and(fits) {
                self.forget();
                let strip = painter.strip(&self.compositor, size)?;
                self.over.shape.Children()?.InsertAtTop(&strip.sprite)?;
                self.strip = Some(strip);
                self.write()?;
            }
            if let Some(strip) = self.strip.as_ref().filter(|_| need > 0.0) {
                painter.paint(strip, tiles, self.scale, self.look.dark)?;
            }
        }
        if need != self.need {
            self.need = need;
            scan.map_or(Ok(false), |scan| self.follow(scan))?;
        }
        Ok(())
    }

    /// 扔掉画好的插件内容。显卡重置之后，旧的不能再用了。
    pub fn forget(&mut self) {
        if let Some(strip) = self.strip.take()
            && let Ok(children) = self.over.shape.Children()
        {
            let _ = children.Remove(&strip.sprite);
        }
    }

    pub fn restyle(&mut self, look: Look, scan: Option<&Scan>) -> Result<()> {
        self.look = look;
        for piece in &mut self.pieces {
            piece.shapes = Shapes::new(&self.compositor, &self.look, self.scale)?;
        }
        self.hang()?;
        scan.map_or(Ok(false), |scan| self.follow(scan))?;
        self.draw()
    }

    fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }

    fn height(&self) -> f32 {
        (self.rect.bottom - self.rect.top) as f32
    }

    fn arrange(&mut self, wanted: &[Island]) -> Result<()> {
        // 从整条开始收拢；整条和分段互换时，新的从旧的占着的地方长出来
        let starts = if self.pieces.is_empty() {
            Some(layout::slices(wanted, self.width()))
        } else if self
            .pieces
            .iter()
            .all(|p| wanted.iter().all(|w| w.kind != p.kind))
        {
            let left = self
                .pieces
                .iter()
                .map(|p| p.left.value)
                .fold(f32::MAX, f32::min);
            let right = self
                .pieces
                .iter()
                .map(|p| p.right.value)
                .fold(0.0, f32::max);
            self.pieces.clear();
            let mut slices = layout::slices(wanted, self.width());
            for (l, r) in &mut slices {
                (*l, *r) = (l.max(left), r.min(right));
            }
            Some(slices)
        } else {
            None
        };
        for piece in &mut self.pieces {
            match wanted.iter().find(|island| island.kind == piece.kind) {
                Some(island) => {
                    (piece.left.target, piece.right.target) = (island.left, island.right);
                    piece.gone = false;
                }
                None => {
                    let middle = (piece.left.target + piece.right.target) * 0.5;
                    (piece.left.target, piece.right.target) = (middle, middle);
                    piece.gone = true;
                }
            }
        }
        for (index, island) in wanted.iter().enumerate() {
            if self.pieces.iter().any(|piece| piece.kind == island.kind) {
                continue;
            }
            let middle = (island.left + island.right) * 0.5;
            let (left, right) = starts.as_ref().map_or((middle, middle), |s| s[index]);
            let mut piece = Piece {
                kind: island.kind,
                left: Spring::at(left),
                right: Spring::at(right),
                gone: false,
                shapes: Shapes::new(&self.compositor, &self.look, self.scale)?,
            };
            (piece.left.target, piece.right.target) = (island.left, island.right);
            self.pieces.push(piece);
        }
        self.hang()?;
        self.draw()
    }

    /// 退出前张开回到整条。
    pub fn leave(&mut self) {
        self.leaving = true;
        self.pieces.retain(|piece| !piece.gone);
        self.pieces
            .sort_by(|a, b| a.left.value.total_cmp(&b.left.value));
        let now = |p: &Piece| Island {
            kind: p.kind,
            left: p.left.value,
            right: p.right.value,
        };
        let islands: Vec<Island> = self.pieces.iter().map(now).collect();
        let slices = layout::slices(&islands, self.width());
        for (piece, (left, right)) in self.pieces.iter_mut().zip(slices) {
            (piece.left.target, piece.right.target) = (left, right);
        }
    }

    pub fn is_moving(&self) -> bool {
        let still = |s: &Spring| s.value == s.target;
        self.pieces
            .iter()
            .any(|piece| piece.gone || !still(&piece.left) || !still(&piece.right))
    }

    /// 推进动画。
    pub fn step(&mut self, dt: f32) -> Result<()> {
        if !self.is_moving() {
            return Ok(());
        }
        let count = self.pieces.len();
        self.pieces.retain_mut(|piece| {
            let moving = piece.left.step(dt) | piece.right.step(dt);
            moving || !piece.gone
        });
        if self.pieces.len() != count {
            self.hang()?;
        }
        self.draw()
    }

    /// 系统有时会把裁剪改回去，屏幕上的前后次序也会变。有动静时核对一遍。
    pub fn check(&mut self) -> Result<()> {
        let shown = bars::is_shown(self.bar) && !self.pieces.is_empty();
        self.over.set_visible(shown);
        self.under.set_visible(shown && !self.look.base.is_empty());
        if shown {
            self.stack();
        }
        if self.clipped.is_some() && bars::region(self.bar) != self.clipped {
            crate::log(format_args!("{:?} 的裁剪被改掉了，重来", self.bar));
            return self.draw();
        }
        Ok(())
    }

    /// 上下两层紧贴着任务栏。全屏程序盖住任务栏时，它们也就跟着在下面。
    fn stack(&self) {
        const KEEP: SET_WINDOW_POS_FLAGS =
            SET_WINDOW_POS_FLAGS(SWP_NOMOVE.0 | SWP_NOSIZE.0 | SWP_NOACTIVATE.0);
        // SAFETY: 只读查询和移动自己的窗口；任务栏没了就什么也不发生
        unsafe {
            let below = GetWindow(self.bar, GW_HWNDNEXT).unwrap_or_default();
            if below != self.under.window {
                let _ = SetWindowPos(self.under.window, Some(self.bar), 0, 0, 0, 0, KEEP);
            }
            let above = GetWindow(self.bar, GW_HWNDPREV).unwrap_or_default();
            if above != self.over.window {
                let after = if above.is_invalid() {
                    HWND_TOPMOST
                } else {
                    above
                };
                let _ = SetWindowPos(self.over.window, Some(after), 0, 0, 0, 0, KEEP);
            }
        }
    }

    /// 两层窗口跟着任务栏摆好。
    fn place(&mut self) -> Result<()> {
        let room = (ROOM * self.scale).round() as i32;
        let over = RECT {
            top: self.rect.top - room,
            ..self.rect
        };
        self.over.place(over)?;
        self.under.place(self.rect)?;
        self.stack();
        Ok(())
    }

    /// 把各段的图形挂到窗口上。
    fn hang(&self) -> Result<()> {
        let (over, under) = (self.over.shape.Shapes()?, self.under.shape.Shapes()?);
        over.Clear()?;
        under.Clear()?;
        for Piece { shapes, .. } in &self.pieces {
            if let Some(base) = &shapes.base {
                under.Append(&base.shape)?;
            }
            for ring in shapes.rings.iter().rev() {
                over.Append(&ring.shape)?;
            }
            for line in shapes.hairline.iter().chain(&shapes.rim) {
                over.Append(&line.shape)?;
            }
        }
        Ok(())
    }

    /// 按现在的位置裁剪，装饰跟上。
    fn draw(&mut self) -> Result<()> {
        let (s, height) = (self.scale, self.height());
        let (top, bottom) = ((INSET * s).round(), (height - INSET * s).round());
        let radius = match self.look.config.corner {
            Corner::Small => 7.0 * s,
            Corner::Medium => 13.0 * s,
            Corner::Full => (bottom - top) * 0.5,
        };
        let room = (ROOM * s).round();
        let mut shapes = Vec::with_capacity(self.pieces.len());
        for piece in &self.pieces {
            // 裁剪只能是整数，装饰跟它用同一组数，才不会错开半个像素
            let (left, right) = (piece.left.value.round(), piece.right.value.round());
            let place = |shape: &Rounded, grow: f32, down: f32| {
                let reach = radius.min((right - left) * 0.5).max(0.0);
                shape.place(
                    Vector2 {
                        X: left - grow,
                        Y: top - grow + down,
                    },
                    Vector2 {
                        X: (right - left + grow * 2.0).max(0.0),
                        Y: bottom - top + grow * 2.0,
                    },
                    (reach + grow).max(0.0),
                )
            };
            if let Some(base) = &piece.shapes.base {
                // 比小岛小一圈，从锯齿的缝里看不出来
                place(base, -s, 0.0)?;
            }
            if let Some(rim) = &piece.shapes.rim {
                place(rim, -0.5 * s, room)?;
            }
            if let Some(hairline) = &piece.shapes.hairline {
                place(hairline, 0.5, room)?;
            }
            for (index, ring) in piece.shapes.rings.iter().enumerate() {
                // 越往外越往下偏，但上沿始终在小岛外面，不会压到它身上
                let grow = (index as f32 + 1.0) * s;
                place(ring, grow, room + grow * 0.35)?;
            }
            if right > left {
                shapes.push(RECT {
                    left: left as i32,
                    top: top as i32,
                    right: right as i32,
                    bottom: bottom as i32,
                });
            }
        }
        if self.leaving && !self.is_moving() {
            return self.reset();
        }
        self.clipped = bars::clip(self.bar, self.rect, &shapes, radius.round() as i32);
        self.write()
    }

    /// 插件的内容跟上它那一段小岛。
    fn write(&self) -> Result<()> {
        let Some(strip) = &self.strip else {
            return Ok(());
        };
        let island = self.pieces.iter().find(|p| p.kind == Kind::Plugins);
        let island = island.map(|p| (p.left.value, p.right.value));
        let place = island.or(self.slot).filter(|_| !self.leaving);
        strip.sprite.SetIsVisible(place.is_some())?;
        let (left, right) = place.unwrap_or_default();
        strip.place(left, right, (ROOM * self.scale).round())
    }

    fn reset(&mut self) -> Result<()> {
        self.over.set_visible(false);
        self.under.set_visible(false);
        if self.clipped.take().is_some() {
            bars::restore(self.bar);
        }
        Ok(())
    }
}

impl Drop for Skin {
    fn drop(&mut self) {
        let _ = self.reset();
    }
}

impl Shapes {
    fn new(compositor: &Compositor, look: &Look, scale: f32) -> Result<Self> {
        let Look { config, dark, base } = look;
        let stroke = |brush: &CompositionBrush, thickness: f32| {
            let shape = Rounded::new(compositor)?;
            shape.shape.SetStrokeBrush(brush)?;
            shape.shape.SetStrokeThickness(thickness)?;
            Ok::<_, windows::core::Error>(shape)
        };
        let mut shapes = Self {
            base: None,
            rim: None,
            hairline: None,
            rings: Vec::new(),
        };
        if !base.is_empty() {
            let fill = Rounded::new(compositor)?;
            fill.shape
                .SetFillBrush(&gradient(compositor, base, (1.0, 0.0))?)?;
            shapes.base = Some(fill);
        }
        if config.rim {
            let (top, bottom) = if *dark { (110, 30) } else { (250, 130) };
            let light = [white(top), white(bottom)];
            let brush = gradient(compositor, &light, (0.0, 1.0))?;
            shapes.rim = Some(stroke(&brush, 1.5 * scale)?);
        }
        // 外面一圈极细的暗边：压在白色窗口上时也看得出轮廓，还能盖住锯齿
        let dim = black(if *dark { 130 } else { 46 });
        let brush = compositor.CreateColorBrushWithColor(dim)?.cast()?;
        shapes.hairline = Some(stroke(&brush, 1.0)?);
        if config.shadow {
            let peak = if *dark { 80.0 } else { 38.0 };
            for index in 0..RINGS {
                let fade = 1.0 - index as f32 / RINGS as f32;
                let tone = black((peak * fade * fade) as u8);
                let brush = compositor.CreateColorBrushWithColor(tone)?.cast()?;
                shapes.rings.push(stroke(&brush, scale)?);
            }
        }
        Ok(shapes)
    }
}

/// 一个圆角矩形，填充或者描边。
struct Rounded {
    geometry: CompositionRoundedRectangleGeometry,
    shape: CompositionSpriteShape,
}

impl Rounded {
    fn new(compositor: &Compositor) -> Result<Self> {
        let geometry = compositor.CreateRoundedRectangleGeometry()?;
        let shape = compositor.CreateSpriteShapeWithGeometry(&geometry)?;
        Ok(Self { geometry, shape })
    }

    fn place(&self, corner: Vector2, size: Vector2, radius: f32) -> Result<()> {
        self.geometry.SetOffset(corner)?;
        self.geometry.SetSize(size)?;
        self.geometry.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })
    }
}

/// 从左上角朝 `to` 的方向均匀渐变。
fn gradient(compositor: &Compositor, colors: &[Color], to: (f32, f32)) -> Result<CompositionBrush> {
    let brush = compositor.CreateLinearGradientBrush()?;
    brush.SetStartPoint(Vector2 { X: 0.0, Y: 0.0 })?;
    brush.SetEndPoint(Vector2 { X: to.0, Y: to.1 })?;
    let stops = brush.ColorStops()?;
    let last = colors.len().saturating_sub(1).max(1) as f32;
    for (index, color) in colors.iter().enumerate() {
        let stop =
            compositor.CreateColorGradientStopWithOffsetAndColor(index as f32 / last, *color)?;
        stops.Append(&stop)?;
    }
    brush.cast()
}

fn white(alpha: u8) -> Color {
    let v = 255;
    Color {
        A: alpha,
        R: v,
        G: v,
        B: v,
    }
}

fn black(alpha: u8) -> Color {
    Color {
        A: alpha,
        R: 0,
        G: 0,
        B: 0,
    }
}

/// 一层装饰窗口：看得见，但鼠标直接穿过去，也不会被激活。
struct Pane {
    window: HWND,
    _target: DesktopWindowTarget,
    shape: ShapeVisual,
}

impl Pane {
    fn new(compositor: &Compositor) -> Result<Self> {
        extern "system" fn procedure(
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: 原样交给系统
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
        // SAFETY: 窗口类只注册一次（重复注册会失败，忽略即可），其余参数都有效
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            });
            let style = WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_TRANSPARENT
                | WS_EX_LAYERED
                | WS_EX_NOREDIRECTIONBITMAP;
            let window = CreateWindowExW(
                style,
                CLASS,
                None,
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
            let build = || {
                SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)?;
                for attribute in [DWMWA_EXCLUDED_FROM_PEEK, DWMWA_TRANSITIONS_FORCEDISABLED] {
                    let on = 1i32;
                    DwmSetWindowAttribute(window, attribute, (&raw const on).cast(), 4)?;
                }
                let interop: ICompositorDesktopInterop = compositor.cast()?;
                let target = interop.CreateDesktopWindowTarget(window, false)?;
                let shape = compositor.CreateShapeVisual()?;
                target.SetRoot(&shape)?;
                Ok((target, shape))
            };
            match build() {
                Ok((target, shape)) => Ok(Self {
                    window,
                    _target: target,
                    shape,
                }),
                Err(error) => {
                    let _ = DestroyWindow(window);
                    Err(error)
                }
            }
        }
    }

    fn place(&self, rect: RECT) -> Result<()> {
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        self.shape.SetSize(Vector2 {
            X: width as f32,
            Y: height as f32,
        })?;
        let keep = SWP_NOZORDER | SWP_NOACTIVATE;
        // SAFETY: 自己的窗口
        unsafe { SetWindowPos(self.window, None, rect.left, rect.top, width, height, keep) }
    }

    fn set_visible(&self, visible: bool) {
        // SAFETY: 自己的窗口
        unsafe {
            if IsWindowVisible(self.window).as_bool() != visible {
                let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
                let _ = ShowWindow(self.window, command);
            }
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        // SAFETY: 自己的窗口，只销毁一次
        let _ = unsafe { DestroyWindow(self.window) };
    }
}
