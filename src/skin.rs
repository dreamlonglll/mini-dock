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
            CompositionBrush, CompositionRoundedRectangleGeometry, CompositionShapeCollection,
            CompositionSpriteShape, Compositor, Desktop::DesktopWindowTarget, ShapeVisual,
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

use mini_dock_core::config::{Config, Corner, Places};

use crate::{
    bars,
    grip::{Grip, Mouse},
    layout::{self, EDGE, INSET, Island, Kind},
    motion::Spring,
    plugins::Shown,
    scan::Scan,
    shelf::{Shelf, View},
    tiles::Painter,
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
    /// 在哪块屏幕上，插件的位置按它分开记
    screen: String,
    rect: RECT,
    view: View,
    look: Look,
    compositor: Compositor,
    over: Pane,
    under: Pane,
    grip: Grip,
    pieces: Vec<Piece>,
    shelf: Shelf,
    card: Option<Card>,
    /// 鼠标拖到了新地方，下一帧要重新排
    stale: bool,
    /// 我们裁成的外框，和现在的对不上就是被系统改回去了
    clipped: Option<RECT>,
    /// 正在张开回到整条，走完就恢复原样
    leaving: bool,
}

/// 拿在手里的那一格底下垫的牌子。会经过图标上面，所以不能靠任务栏自己的底。
struct Card {
    id: String,
    visual: ShapeVisual,
    shapes: Shapes,
    /// 0 到 100
    fade: Spring,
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
        let bar = HWND(scan.bar as _);
        let mut skin = Self {
            bar,
            screen: String::new(),
            // 留空，下面跟上的时候会当成刚变了大小
            rect: RECT::default(),
            view: view(scan, &look),
            look,
            compositor: compositor.clone(),
            over: Pane::new(compositor)?,
            under: Pane::new(compositor)?,
            grip: Grip::new()?,
            pieces: Vec::new(),
            shelf: Shelf::default(),
            card: None,
            stale: false,
            clipped: None,
            leaving: false,
        };
        skin.follow(scan)?;
        Ok(skin)
    }

    /// 任务栏的按钮、位置或大小变了。返回插件的内容要不要重画。
    pub fn follow(&mut self, scan: &Scan) -> Result<bool> {
        if self.leaving {
            return Ok(false);
        }
        let resized = (self.rect, self.view.scale) != (scan.rect, scan.scale);
        self.view = view(scan, &self.look);
        if resized {
            self.rect = scan.rect;
            self.screen = bars::screen(self.bar);
            self.shelf.places = self.places();
            self.pieces.clear();
            self.forget();
            self.place()?;
        }
        self.lay()?;
        self.draw()?;
        Ok(resized)
    }

    /// 重画插件的内容。没有插件时 `all` 为空。
    pub fn fill(&mut self, painter: Option<&Painter>, all: &[Shown]) -> Result<()> {
        if self.leaving {
            return Ok(());
        }
        let children = self.over.shape.Children()?;
        let (shelf, compositor) = (&mut self.shelf, &self.compositor);
        if shelf.fill(painter, all, &self.view, compositor, &children)? {
            self.lay()?;
            self.draw()?;
        }
        Ok(())
    }

    /// 扔掉画好的插件内容。显卡重置之后，旧的不能再用了。
    pub fn forget(&mut self) {
        if let Ok(children) = self.over.shape.Children() {
            self.shelf.forget(&children);
            if let Some(card) = self.card.take() {
                let _ = children.Remove(&card.visual);
            }
        }
    }

    pub fn restyle(&mut self, look: Look) -> Result<()> {
        self.look = look;
        (self.view.split, self.view.dark) = (self.look.config.split, self.look.dark);
        self.shelf.places = self.places();
        for piece in &mut self.pieces {
            piece.shapes = Shapes::new(&self.compositor, &self.look, self.view.scale)?;
        }
        self.hang()?;
        self.lay()?;
        self.draw()
    }

    fn places(&self) -> Places {
        let screens = &self.look.config.screens;
        screens.get(&self.screen).cloned().unwrap_or_default()
    }

    /// 接鼠标的窗口是不是这一条的。
    pub fn owns(&self, window: isize) -> bool {
        self.grip.window.0 as isize == window
    }

    /// 在插件的格子上按下、拖动或松手。放到了新地方就返回要存的内容：哪块屏幕，以及各个插件的位置。
    pub fn mouse(&mut self, action: Mouse) -> Result<Option<(String, Places)>> {
        let mut moved = None;
        match action {
            _ if self.leaving => {}
            Mouse::Down(x) => _ = self.shelf.press(x as f32),
            Mouse::Move(x) => self.stale |= self.shelf.pull(x as f32, &self.view),
            Mouse::Up(x) => {
                // 最后一段移动可能还没排过
                if self.shelf.pull(x as f32, &self.view) {
                    self.lay()?;
                }
                if self.shelf.release(&self.view) {
                    let places = self.shelf.places.clone();
                    let screens = &mut self.look.config.screens;
                    screens.insert(self.screen.clone(), places.clone());
                    moved = Some((self.screen.clone(), places));
                }
                self.stale = true;
            }
            Mouse::Lost => self.stale |= self.shelf.let_go(),
        }
        Ok(moved)
    }

    /// 重新算各段小岛和各个插件的位置，由弹簧带过去。
    fn lay(&mut self) -> Result<()> {
        let wanted = self.shelf.lay(&self.view);
        let (top, bottom) = self.inset();
        let spot = |(left, right)| RECT {
            left,
            top: top as i32,
            right,
            bottom: bottom as i32,
        };
        self.grip
            .cover(self.shelf.spots().into_iter().map(spot).collect());
        if wanted.is_empty() {
            // 读不到按钮：宁可不好看，也不能把任务栏裁没了
            self.pieces.clear();
            return self.reset();
        }
        self.arrange(&wanted)
    }

    /// 小岛的上边和下边。
    fn inset(&self) -> (f32, f32) {
        let inset = INSET * self.view.scale;
        (inset.round(), (self.view.height - inset).round())
    }

    fn arrange(&mut self, wanted: &[Island]) -> Result<()> {
        // 从整条开始收拢；整条和分段互换时，新的从旧的占着的地方长出来
        let starts = if self.pieces.is_empty() {
            Some(layout::slices(wanted, self.view.width))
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
            let mut slices = layout::slices(wanted, self.view.width);
            for (l, r) in &mut slices {
                (*l, *r) = (l.max(left), r.min(right));
            }
            Some(slices)
        } else {
            None
        };
        let target = |p: &Piece| Island {
            kind: p.kind,
            left: p.left.target,
            right: p.right.target,
        };
        let now: Vec<Island> = self.pieces.iter().map(target).collect();
        let pairs = layout::pair(&now, wanted);
        for (piece, pair) in self.pieces.iter_mut().zip(&pairs) {
            let middle = (piece.left.target + piece.right.target) * 0.5;
            let to = pair.map_or((middle, middle), |i| (wanted[i].left, wanted[i].right));
            (piece.left.target, piece.right.target) = to;
            piece.gone = pair.is_none();
        }
        let mut added = false;
        for (index, island) in wanted.iter().enumerate() {
            if pairs.contains(&Some(index)) {
                continue;
            }
            let middle = (island.left + island.right) * 0.5;
            let (left, right) = starts.as_ref().map_or((middle, middle), |s| s[index]);
            let mut piece = Piece {
                kind: island.kind,
                left: Spring::at(left),
                right: Spring::at(right),
                gone: false,
                shapes: Shapes::new(&self.compositor, &self.look, self.view.scale)?,
            };
            (piece.left.target, piece.right.target) = (island.left, island.right);
            self.pieces.push(piece);
            added = true;
        }
        if added { self.hang() } else { Ok(()) }
    }

    /// 退出前张开回到整条。
    pub fn leave(&mut self) {
        self.leaving = true;
        self.shelf.leave();
        self.pieces.retain(|piece| !piece.gone);
        self.pieces
            .sort_by(|a, b| a.left.value.total_cmp(&b.left.value));
        let now = |p: &Piece| Island {
            kind: p.kind,
            left: p.left.value,
            right: p.right.value,
        };
        let islands: Vec<Island> = self.pieces.iter().map(now).collect();
        let slices = layout::slices(&islands, self.view.width);
        for (piece, (left, right)) in self.pieces.iter_mut().zip(slices) {
            (piece.left.target, piece.right.target) = (left, right);
        }
    }

    pub fn is_moving(&self) -> bool {
        self.stale || self.is_sliding() || self.shelf.is_moving() || {
            let card = self.card.as_ref();
            card.is_some_and(|card| card.fade.value != card.fade.target)
        }
    }

    /// 小岛还在动。
    fn is_sliding(&self) -> bool {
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
        if std::mem::take(&mut self.stale) && !self.leaving {
            self.lay()?;
        }
        let count = self.pieces.len();
        self.pieces.retain_mut(|piece| {
            let moving = piece.left.step(dt) | piece.right.step(dt);
            moving || !piece.gone
        });
        if self.pieces.len() != count {
            self.hang()?;
        }
        self.shelf.step(dt, &self.over.shape.Children()?);
        self.carry(dt)?;
        self.draw()
    }

    /// 拿起来时垫上牌子，放下后淡掉。
    fn carry(&mut self, dt: f32) -> Result<()> {
        let children = self.over.shape.Children()?;
        let held = self.shelf.held();
        if let Some(id) = held
            && self.card.as_ref().is_none_or(|card| card.id != id)
        {
            if let Some(old) = self.card.take() {
                children.Remove(&old.visual)?;
            }
            let tone = if self.look.dark { 44 } else { 250 };
            let plate = Color {
                A: 240,
                R: tone,
                G: tone,
                B: tone,
            };
            let look = Look {
                base: vec![plate, plate],
                ..self.look.clone()
            };
            let card = Card {
                id: id.to_owned(),
                visual: self.compositor.CreateShapeVisual()?,
                shapes: Shapes::new(&self.compositor, &look, self.view.scale)?,
                fade: Spring::at(0.0),
            };
            card.visual.SetSize(self.over.shape.Size()?)?;
            card.shapes
                .hang(&card.visual.Shapes()?, &card.visual.Shapes()?)?;
            children.InsertAtTop(&card.visual)?;
            if let Some((strip, ..)) = self.shelf.range(id) {
                children.Remove(&strip.sprite)?;
                children.InsertAtTop(&strip.sprite)?;
            }
            self.card = Some(card);
        }
        if let Some(card) = &mut self.card {
            card.fade.target = if held.is_some() { 100.0 } else { 0.0 };
            if !card.fade.step(dt) && held.is_none() {
                children.Remove(&card.visual)?;
                self.card = None;
            }
        }
        Ok(())
    }

    /// 系统有时会把裁剪改回去，屏幕上的前后次序也会变。有动静时核对一遍。
    pub fn check(&mut self) -> Result<()> {
        let shown = bars::is_shown(self.bar) && !self.pieces.is_empty();
        self.over.set_visible(shown);
        self.under.set_visible(shown && !self.look.base.is_empty());
        show(self.grip.window, shown);
        if shown {
            self.stack();
        }
        if self.clipped.is_some() && bars::region(self.bar) != self.clipped {
            crate::log(format_args!("{:?} 的裁剪被改掉了，重来", self.bar));
            return self.draw();
        }
        Ok(())
    }

    /// 几层窗口紧贴着任务栏，从下往上是底色、任务栏、装饰、接鼠标的。
    /// 全屏程序盖住任务栏时，它们也就跟着在下面。
    fn stack(&self) {
        const KEEP: SET_WINDOW_POS_FLAGS =
            SET_WINDOW_POS_FLAGS(SWP_NOMOVE.0 | SWP_NOSIZE.0 | SWP_NOACTIVATE.0);
        // SAFETY: 只读查询和移动自己的窗口；任务栏没了就什么也不发生
        unsafe {
            let below = GetWindow(self.bar, GW_HWNDNEXT).unwrap_or_default();
            if below != self.under.window {
                let _ = SetWindowPos(self.under.window, Some(self.bar), 0, 0, 0, 0, KEEP);
            }
            let layers = [self.bar, self.over.window, self.grip.window];
            for pair in layers.windows(2) {
                let above = GetWindow(pair[0], GW_HWNDPREV).unwrap_or_default();
                if above != pair[1] {
                    let after = if above.is_invalid() {
                        HWND_TOPMOST
                    } else {
                        above
                    };
                    let _ = SetWindowPos(pair[1], Some(after), 0, 0, 0, 0, KEEP);
                }
            }
        }
    }

    /// 几层窗口跟着任务栏摆好。
    fn place(&mut self) -> Result<()> {
        let room = (ROOM * self.view.scale).round() as i32;
        let over = RECT {
            top: self.rect.top - room,
            ..self.rect
        };
        self.over.place(over)?;
        self.under.place(self.rect)?;
        move_to(self.grip.window, self.rect)?;
        self.stack();
        Ok(())
    }

    /// 把各段的图形挂到窗口上。
    fn hang(&self) -> Result<()> {
        let (over, under) = (self.over.shape.Shapes()?, self.under.shape.Shapes()?);
        over.Clear()?;
        under.Clear()?;
        for piece in &self.pieces {
            piece.shapes.hang(&under, &over)?;
        }
        Ok(())
    }

    /// 按现在的位置裁剪，装饰跟上。
    fn draw(&mut self) -> Result<()> {
        let scale = self.view.scale;
        let (top, bottom) = self.inset();
        let radius = match self.look.config.corner {
            Corner::Small => 7.0 * scale,
            Corner::Medium => 13.0 * scale,
            Corner::Full => (bottom - top) * 0.5,
        };
        let room = (ROOM * scale).round();
        let area = |left: f32, right: f32| Area {
            // 裁剪只能是整数，装饰跟它用同一组数，才不会错开半个像素
            left: left.round(),
            right: right.round(),
            top,
            bottom,
            radius,
            scale,
        };
        let mut shapes = Vec::with_capacity(self.pieces.len());
        for piece in &self.pieces {
            let area = area(piece.left.value, piece.right.value);
            piece.shapes.place(&area, 0.0, room)?;
            if area.right > area.left {
                shapes.push(RECT {
                    left: area.left as i32,
                    top: top as i32,
                    right: area.right as i32,
                    bottom: bottom as i32,
                });
            }
        }
        self.shelf.draw(room)?;
        if let Some(card) = &self.card
            && let Some((_, left, right)) = self.shelf.range(&card.id)
        {
            let edge = EDGE * scale;
            card.shapes
                .place(&area(left - edge, right + edge), room, room)?;
            card.visual
                .SetOpacity((card.fade.value / 100.0).clamp(0.0, 1.0))?;
        }
        if self.leaving && !self.is_sliding() {
            return self.reset();
        }
        self.clipped = bars::clip(self.bar, self.rect, &shapes, radius.round() as i32);
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.over.set_visible(false);
        self.under.set_visible(false);
        show(self.grip.window, false);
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

fn view(scan: &Scan, look: &Look) -> View {
    View {
        buttons: scan.buttons.clone(),
        width: scan.rect.right - scan.rect.left,
        height: (scan.rect.bottom - scan.rect.top) as f32,
        scale: scan.scale,
        split: look.config.split,
        dark: look.dark,
    }
}

/// 一段小岛占的地方。
struct Area {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    radius: f32,
    scale: f32,
}

impl Shapes {
    /// 底色挂到 `under`，其余挂到 `over`。
    fn hang(
        &self,
        under: &CompositionShapeCollection,
        over: &CompositionShapeCollection,
    ) -> Result<()> {
        if let Some(base) = &self.base {
            under.Append(&base.shape)?;
        }
        for ring in self.rings.iter().rev() {
            over.Append(&ring.shape)?;
        }
        for line in self.hairline.iter().chain(&self.rim) {
            over.Append(&line.shape)?;
        }
        Ok(())
    }

    /// `under` 和 `over` 是两层窗口各自的上边比任务栏高出多少。
    fn place(&self, area: &Area, under: f32, over: f32) -> Result<()> {
        let (s, width) = (area.scale, area.right - area.left);
        let reach = area.radius.min(width * 0.5).max(0.0);
        let place = |shape: &Rounded, grow: f32, down: f32| {
            let corner = Vector2 {
                X: area.left - grow,
                Y: area.top - grow + down,
            };
            let size = Vector2 {
                X: (width + grow * 2.0).max(0.0),
                Y: area.bottom - area.top + grow * 2.0,
            };
            shape.place(corner, size, (reach + grow).max(0.0))
        };
        if let Some(base) = &self.base {
            // 比小岛小一圈，从锯齿的缝里看不出来
            place(base, -s, under)?;
        }
        if let Some(rim) = &self.rim {
            place(rim, -0.5 * s, over)?;
        }
        if let Some(hairline) = &self.hairline {
            place(hairline, 0.5, over)?;
        }
        for (index, ring) in self.rings.iter().enumerate() {
            // 越往外越往下偏，但上沿始终在小岛外面，不会压到它身上
            let grow = (index as f32 + 1.0) * s;
            place(ring, grow, over + grow * 0.35)?;
        }
        Ok(())
    }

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
        move_to(self.window, rect)
    }

    fn set_visible(&self, visible: bool) {
        show(self.window, visible);
    }
}

fn move_to(window: HWND, rect: RECT) -> Result<()> {
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    let keep = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: 自己的窗口
    unsafe { SetWindowPos(window, None, rect.left, rect.top, width, height, keep) }
}

fn show(window: HWND, visible: bool) {
    // SAFETY: 自己的窗口
    unsafe {
        if IsWindowVisible(window).as_bool() != visible {
            let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
            let _ = ShowWindow(window, command);
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        // SAFETY: 自己的窗口，只销毁一次
        let _ = unsafe { DestroyWindow(self.window) };
    }
}
