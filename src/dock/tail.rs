//! dock 右侧：托盘图标、系统状态和时钟。大小固定，不参与放大。

use std::sync::Arc;

use gpui::{App, Bounds, ContentMask, FontWeight, Pixels, Point, RenderImage, Window, point, px};

use super::{
    Target, glyphs,
    paint::{self, Palette, Text},
};
use crate::{
    layout::{self, Layout, Metrics, Part},
    motion::{self, Spring, Tick},
    win::{
        system::{Network, Status},
        tray::TrayIcon,
    },
};

/// 每一格的宽度都取它的倍数。这样在常见的缩放下，静止时左边的大图标总是落在整像素或半像素上，
/// 贴图才不发虚
const STEP: f32 = 4.0;
/// 一个托盘图标连同两侧空白的宽度，和图标本身的边长。16 正好是程序交来的原始尺寸，不用缩放
const CELL: f32 = 28.0;
const ICON: f32 = 16.0;
/// 展开箭头的宽度
const ARROW: f32 = 24.0;
/// 状态和时钟两侧的空白
const INSET: f32 = 10.0;
/// 状态图标的边长和间隔
const GLYPH: f32 = 16.0;
const GLYPH_GAP: f32 = 8.0;
const TIME: f32 = 13.0;
const DATE: f32 = 11.0;
/// 时间和日期的中线离整条中线多远
const LINE: f32 = 8.5;

/// 一个按钮对鼠标的反应。
pub struct Touch {
    pub hover: Spring,
    pub press: Spring,
}

impl Touch {
    pub fn new() -> Self {
        Self {
            hover: Spring::at(0.0),
            press: Spring::at(0.0),
        }
    }

    pub fn tick(&mut self, hot: bool, down: bool, tick: Tick) -> bool {
        self.hover.set_target(if hot { 1.0 } else { 0.0 });
        self.press.set_target(if hot && down { 1.0 } else { 0.0 });
        self.hover.tick(motion::TINT, 0.01, tick) | self.press.tick(motion::PRESS, 0.01, tick)
    }

    /// 底色的不透明度
    pub fn tint(&self) -> f32 {
        0.09 * self.hover.value() + 0.08 * self.press.value()
    }
}

struct Icon {
    icon: TrayIcon,
    /// 1 在场，0 已离开
    presence: Spring,
    touch: Touch,
}

/// 右侧的一格画的是什么。
#[derive(Clone, Copy, PartialEq)]
enum Cell {
    Arrow,
    Icon(usize),
    Status,
    Clock,
}

pub struct Tail {
    /// 收起来的在前，一直显示的在后
    icons: Vec<Icon>,
    /// 第一批托盘图标和第一份状态到达前为假：早就有的直接就位，不逐个弹出
    populated: bool,
    informed: bool,
    /// 展开箭头的出现进度。没有收起来的图标就不需要它
    arrow: Spring,
    arrow_touch: Touch,
    /// 托盘展开的程度
    open: Spring,
    status: Status,
    /// 状态和时钟的宽度，没有数据时是 0
    status_width: Spring,
    clock_width: Spring,
    status_touch: Touch,
    clock_touch: Touch,
    /// 动画是否播放。不播时按下只换底色，不缩小
    plays: bool,
}

impl Tail {
    pub fn new() -> Self {
        Self {
            icons: Vec::new(),
            populated: false,
            informed: false,
            arrow: Spring::at(0.0),
            arrow_touch: Touch::new(),
            open: Spring::at(0.0),
            status: Status::default(),
            status_width: Spring::at(0.0),
            clock_width: Spring::at(0.0),
            status_touch: Touch::new(),
            clock_touch: Touch::new(),
            plays: true,
        }
    }

    /// `icons` 已经按显示顺序排好。不再用的图放进 `retired`。返回看得见的部分有没有变，不含提示。
    pub fn set_icons(&mut self, icons: &[TrayIcon], retired: &mut Vec<Arc<RenderImage>>) -> bool {
        let before = self.lineup();
        let unfolded = self.open.value() > 0.0 || self.open.target() > 0.0;
        let mut redrawn = false;
        // 在“收起来”和“一直显示”之间换了边的当成两个：一边离开，另一边出现
        let same = |a: &TrayIcon, b: &TrayIcon| a.id == b.id && a.pinned == b.pinned;
        for item in &mut self.icons {
            match icons.iter().find(|icon| same(icon, &item.icon)) {
                Some(icon) => {
                    let old = std::mem::replace(&mut item.icon, icon.clone());
                    redrawn |= old.image != icon.image && (icon.pinned || unfolded);
                    retired.extend(old.image.filter(|image| icon.image.as_ref() != Some(image)));
                    item.presence.set_target(1.0);
                }
                None => item.presence.set_target(0.0),
            }
        }
        for icon in icons {
            if self.icons.iter().all(|item| !same(icon, &item.icon)) {
                let mut presence = Spring::at(if self.populated { 0.0 } else { 1.0 });
                presence.set_target(1.0);
                self.icons.push(Icon {
                    icon: icon.clone(),
                    presence,
                    touch: Touch::new(),
                });
            }
        }
        // 正在离开的不在 `icons` 里，跟着左边的邻居走
        let mut rank = 0;
        let mut ranked: Vec<(bool, usize, Icon)> = Vec::with_capacity(self.icons.len());
        for item in self.icons.drain(..) {
            if let Some(index) = icons.iter().position(|icon| same(icon, &item.icon)) {
                rank = index + 1;
            }
            ranked.push((item.icon.pinned, rank, item));
        }
        ranked.sort_by_key(|(pinned, rank, _)| (*pinned, *rank));
        self.icons = ranked.into_iter().map(|(_, _, item)| item).collect();

        let folded = icons.iter().any(|icon| !icon.pinned);
        self.arrow.set_target(if folded { 1.0 } else { 0.0 });
        if !folded {
            self.open.set_target(0.0);
        }
        if !self.populated {
            self.arrow.jump(self.arrow.target());
            self.populated = !icons.is_empty();
        }
        redrawn || self.lineup() != before
    }

    /// 有哪些图标、怎么排、在不在场。
    fn lineup(&self) -> Vec<(u32, bool, bool)> {
        let icons = self.icons.iter();
        icons
            .map(|item| (item.icon.id, item.icon.pinned, item.presence.target() > 0.5))
            .collect()
    }

    pub fn set_status(&mut self, status: &Status) {
        self.status.clone_from(status);
    }

    /// 展开或收起托盘。动画途中再点一次就从当前位置折返。
    pub fn toggle(&mut self) {
        self.open.set_target(1.0 - self.open.target());
    }

    /// 按当前的内容定下状态和时钟要占多宽。
    pub fn measure(&mut self, window: &Window) {
        let Status { time, date, .. } = &self.status;
        let width = |text: &str, size, weight| {
            let text = &widest(text);
            Text { text, size, weight }.width(window)
        };
        let clock =
            width(time, TIME, FontWeight::MEDIUM).max(width(date, DATE, FontWeight::NORMAL));
        let glyphs = self.glyphs().len() as f32;
        let span = |content: f32| {
            if content > 0.0 {
                ((content + INSET * 2.0) / STEP).ceil() * STEP
            } else {
                0.0
            }
        };
        let known = self.status != Status::default();
        self.status_width.set_target(if known {
            span(glyphs * (GLYPH + GLYPH_GAP) - GLYPH_GAP)
        } else {
            0.0
        });
        self.clock_width.set_target(span(clock));
        if known && !self.informed {
            self.informed = true;
            for width in [&mut self.status_width, &mut self.clock_width] {
                width.jump(width.target());
            }
        }
    }

    /// 推进会改变排布的动画，返回是否还在动。
    pub fn tick(&mut self, tick: Tick) -> bool {
        self.plays = tick.plays;
        let presence = |spring: &mut Spring| {
            let token = if spring.target() > 0.5 {
                motion::ENTER
            } else {
                motion::EXIT
            };
            spring.tick(token, 0.004, tick)
        };
        let mut moving = presence(&mut self.arrow);
        for item in &mut self.icons {
            moving |= presence(&mut item.presence);
        }
        moving |= self.open.tick(motion::UNROLL, 0.002, tick);
        moving |= self.status_width.tick(motion::SHIFT, 0.1, tick);
        moving |= self.clock_width.tick(motion::SHIFT, 0.1, tick);
        moving
    }

    /// 更新各个按钮对鼠标的反应，返回是否还在动。
    pub fn touch(&mut self, hot: Option<&Target>, down: bool, tick: Tick) -> bool {
        let mut moving = false;
        let mut touch = |touch: &mut Touch, target: Target| {
            moving |= touch.tick(hot == Some(&target), down, tick);
        };
        touch(&mut self.arrow_touch, Target::Arrow);
        for item in &mut self.icons {
            touch(&mut item.touch, Target::Tray(item.icon.id));
        }
        touch(&mut self.status_touch, Target::Status);
        touch(&mut self.clock_touch, Target::Clock);
        moving
    }

    /// 移除已经完全离开的图标。
    pub fn sweep(&mut self, retired: &mut Vec<Arc<RenderImage>>) {
        let gone = |item: &mut Icon| item.presence.target() == 0.0 && item.presence.value() == 0.0;
        for item in self.icons.extract_if(.., gone) {
            retired.extend(item.icon.image);
        }
    }

    /// 从左到右的每一格。
    fn cells(&self) -> (Vec<(Cell, Part)>, f32) {
        let presence = |item: &Icon| item.presence.value().max(0.0);
        let (folded, pinned): (Vec<_>, Vec<_>) = self
            .icons
            .iter()
            .enumerate()
            .partition(|(_, item)| !item.icon.pinned);
        let widths: Vec<f32> = folded
            .iter()
            .map(|(_, item)| CELL * presence(item))
            .collect();
        let shown = layout::unroll(&widths, self.open.value());

        let arrow = self.arrow.value().max(0.0);
        let mut cells = vec![(Cell::Arrow, ARROW * arrow)];
        cells.extend(
            folded
                .iter()
                .zip(&shown)
                .map(|((i, _), width)| (Cell::Icon(*i), *width)),
        );
        cells.extend(
            pinned
                .iter()
                .map(|(i, item)| (Cell::Icon(*i), CELL * presence(item))),
        );
        // 整个托盘区只有一条分隔线，第一个图标出现时跟着出现
        let tray = arrow + pinned.iter().map(|(_, item)| presence(item)).sum::<f32>();
        let mut divider = tray.min(1.0);
        let mut cells: Vec<(Cell, Part)> = cells
            .into_iter()
            .map(|(cell, width)| {
                let divider = std::mem::take(&mut divider);
                (cell, Part { divider, width })
            })
            .collect();
        for (cell, width) in [
            (Cell::Status, &self.status_width),
            (Cell::Clock, &self.clock_width),
        ] {
            let width = width.value();
            if width > 0.0 {
                let divider = (width / (INSET * 2.0)).min(1.0);
                cells.push((cell, Part { divider, width }));
            }
        }
        (cells, shown.iter().sum())
    }

    pub fn layout(&self) -> layout::Tail {
        let (cells, spill) = self.cells();
        layout::Tail {
            parts: cells.into_iter().map(|(_, part)| part).collect(),
            spill,
        }
    }

    /// 第 `index` 格是什么。正在离开的不算，点不到。
    pub fn target(&self, index: usize) -> Option<Target> {
        match self.cells().0.get(index)?.0 {
            Cell::Arrow => (self.arrow.target() > 0.5).then_some(Target::Arrow),
            Cell::Icon(index) => {
                let item = &self.icons[index];
                (item.presence.target() > 0.5).then_some(Target::Tray(item.icon.id))
            }
            Cell::Status => Some(Target::Status),
            Cell::Clock => Some(Target::Clock),
        }
    }

    /// `target` 在第几格。
    pub fn position(&self, target: &Target) -> Option<usize> {
        let count = self.cells().0.len();
        (0..count).find(|index| self.target(*index).as_ref() == Some(target))
    }

    /// 停在上面时给出的说明，没有就不提示。
    pub fn tip(&self, target: &Target) -> Option<String> {
        let tip = match target {
            Target::Tray(id) => {
                // 换边的途中同一个图标有两份，正在离开的那份不算
                let here = |item: &&Icon| item.icon.id == *id && item.presence.target() > 0.5;
                let item = self.icons.iter().find(here)?;
                item.icon.tip.replace('\r', "").trim().to_owned()
            }
            Target::Status => describe(&self.status),
            Target::Clock => "通知和日历".to_owned(),
            _ => return None,
        };
        (!tip.is_empty()).then_some(tip)
    }

    /// 状态区里要画的图标。
    fn glyphs(&self) -> Vec<String> {
        let Status {
            network,
            volume,
            battery,
            ..
        } = &self.status;
        let mut glyphs = vec![glyphs::network(*network)];
        glyphs.extend(volume.map(glyphs::volume));
        glyphs.extend(battery.map(glyphs::battery));
        glyphs
    }

    pub fn paint(
        &self,
        layout: &Layout,
        metrics: Metrics,
        height: f32,
        palette: Palette,
        window: &mut Window,
        cx: &mut App,
    ) {
        let unit = metrics.detail();
        let bar = metrics.bar_height();
        let middle = height - bar * 0.5;
        for ((cell, _), (left, right)) in self.cells().0.into_iter().zip(&layout.parts) {
            if right <= left {
                continue;
            }
            let bounds = Bounds::from_corners(
                point(px(*left), px(height - bar)),
                point(px(*right), px(height)),
            );
            // 正在展开的图标从左往右露出来，正在变宽的状态和时钟也一样，没轮到的部分先裁掉
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                let touch = match cell {
                    Cell::Arrow => &self.arrow_touch,
                    Cell::Icon(index) => &self.icons[index].touch,
                    Cell::Status => &self.status_touch,
                    Cell::Clock => &self.clock_touch,
                };
                let plate = Bounds::from_corners(
                    bounds.origin + point(px(0.0), px(6.0 * metrics.zoom)),
                    bounds.bottom_right() - point(px(0.0), px(6.0 * metrics.zoom)),
                );
                paint::fill(
                    plate,
                    8.0 * metrics.zoom,
                    palette.ink.opacity(touch.tint()),
                    window,
                );
                let press = if self.plays { touch.press.value() } else { 0.0 };
                let shrink = |least: f32| 1.0 - (1.0 - least) * press;
                let center = point(px((left + right) * 0.5), px(middle));
                match cell {
                    Cell::Arrow => {
                        let scale = unit * shrink(motion::PRESSED_DETAIL);
                        let presence = self.arrow.value().clamp(0.0, 1.0);
                        glyphs::chevron(
                            center,
                            scale,
                            self.open.value(),
                            presence,
                            palette,
                            window,
                        );
                    }
                    Cell::Icon(index) => {
                        let item = &self.icons[index];
                        let presence = item.presence.value();
                        let whole = CELL * presence * unit;
                        let shown = ((right - left) / whole.max(f32::EPSILON)).min(1.0);
                        let side = ICON * unit * (0.6 + 0.4 * presence);
                        let side = side * shrink(motion::PRESSED_DETAIL);
                        let center = snap(point(px(left + whole * 0.5), px(middle)), side, window);
                        let bounds = paint::square(center, side);
                        let alpha = presence.min(1.0) * shown;
                        // 程序把图标设成空的，就该什么都看不见：有的程序靠这样来回切换让图标闪烁
                        if let Some(image) = &item.icon.image {
                            paint::picture(Some(image), bounds, alpha, window, cx);
                        }
                    }
                    Cell::Status => {
                        let scale = unit * shrink(motion::PRESSED_SCALE);
                        let glyphs = self.glyphs();
                        let step = GLYPH + GLYPH_GAP;
                        let first = -step * (glyphs.len() as f32 - 1.0) * 0.5;
                        for (index, body) in glyphs.iter().enumerate() {
                            let offset = (first + step * index as f32) * scale;
                            let center = center + point(px(offset), px(0.0));
                            glyphs::draw(body, center, scale, palette, window, cx);
                        }
                    }
                    Cell::Clock => {
                        // 每种字号的字形都要在显存里留一份，而且不回收，所以缩小的途中只经过几档。一档
                        // 不到 0.2 像素，看不出来
                        const STEPS: f32 = 5.0;
                        let press = (press * STEPS).round() / STEPS;
                        let scale = unit * (1.0 - (1.0 - motion::PRESSED_SCALE) * press);
                        let Status { time, date, .. } = &self.status;
                        let mut line =
                            |text: &str, size: f32, weight, offset: f32, strength: f32| {
                                let size = size * scale;
                                let center = center + point(px(0.0), px(offset * scale));
                                let color = palette.ink.opacity(strength);
                                Text { text, size, weight }.paint(
                                    center,
                                    color,
                                    palette.halo,
                                    window,
                                    cx,
                                );
                            };
                        line(time, TIME, FontWeight::MEDIUM, -LINE, 0.92);
                        line(date, DATE, FontWeight::NORMAL, LINE, 0.72);
                    }
                }
            });
        }
    }
}

/// 把中心挪到让边缘落在整像素上的位置。托盘图标很小，差半个像素就发虚。
fn snap(center: Point<Pixels>, side: f32, window: &Window) -> Point<Pixels> {
    let scale = window.scale_factor();
    center.map(|v| {
        let edge = (f32::from(v) - side * 0.5) * scale;
        px(edge.round() / scale + side * 0.5)
    })
}

/// 同一种格式里最宽的写法：数字都换成 0，一位数按两位算。按它留位置，时间怎么走宽度都不变。
fn widest(text: &str) -> String {
    let mut wide = String::with_capacity(text.len() + 2);
    let mut digits = 0;
    for c in text.chars().chain(['\0']) {
        if c.is_ascii_digit() {
            digits += 1;
            wide.push('0');
            continue;
        }
        if digits == 1 {
            wide.push('0');
        }
        digits = 0;
        wide.push(c);
    }
    wide.pop();
    wide
}

/// 系统状态的说明，一样一行。
fn describe(status: &Status) -> String {
    let mut lines = vec![match status.network {
        Network::Offline => "没有连接网络".to_owned(),
        Network::Wired => "有线网络已连接".to_owned(),
        Network::Wifi(level) => {
            let strength = ["很弱", "较弱", "一般", "良好"][usize::from(level.min(3))];
            format!("无线网络已连接，信号{strength}")
        }
    }];
    lines.extend(status.volume.map(|volume| {
        if volume.muted {
            "已静音".to_owned()
        } else {
            format!("音量 {}%", volume.percent)
        }
    }));
    lines.extend(status.battery.map(|battery| {
        let plugged = if battery.plugged {
            "，已接通电源"
        } else {
            ""
        };
        format!("电量 {}%{plugged}", battery.percent)
    }));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::system::{Battery, Volume};

    const FRAME: Tick = Tick {
        dt: 1.0 / 60.0,
        plays: true,
    };

    fn icon(id: u32, pinned: bool) -> TrayIcon {
        TrayIcon {
            id,
            image: None,
            tip: format!("图标 {id}"),
            pinned,
        }
    }

    fn tail(icons: &[TrayIcon]) -> Tail {
        let mut tail = Tail::new();
        tail.set_icons(icons, &mut Vec::new());
        tail
    }

    fn settle(tail: &mut Tail) {
        while tail.tick(FRAME) {}
        tail.sweep(&mut Vec::new());
    }

    /// 每一格是什么，以及宽度
    fn seen(tail: &Tail) -> Vec<(Option<Target>, f32)> {
        let parts = tail.layout().parts;
        let cells = parts.iter().enumerate();
        cells
            .map(|(i, part)| (tail.target(i), part.width))
            .collect()
    }

    #[test]
    fn 收起来的展开后才占地方() {
        let mut tail = tail(&[icon(1, true), icon(2, false), icon(3, true), icon(4, false)]);
        let tray = |id| Some(Target::Tray(id));
        let closed = [
            (Some(Target::Arrow), ARROW),
            (tray(2), 0.0),
            (tray(4), 0.0),
            (tray(1), CELL),
            (tray(3), CELL),
        ];
        assert_eq!(seen(&tail), closed);
        assert_eq!(tail.layout().spill, 0.0);

        tail.toggle();
        settle(&mut tail);
        assert_eq!(seen(&tail)[1..3], [(tray(2), CELL), (tray(4), CELL)]);
        assert_eq!(tail.layout().spill, CELL * 2.0);
        tail.toggle();
        settle(&mut tail);
        assert_eq!(seen(&tail), closed);
    }

    #[test]
    fn 看不见的变化不重画() {
        let picture = || {
            let frame = image::Frame::new(image::RgbaImage::new(1, 1));
            Some(Arc::new(RenderImage::new([frame])))
        };
        let mut icons = [icon(1, true), icon(2, false)];
        let mut retired = Vec::new();
        let mut tail = Tail::new();
        assert!(tail.set_icons(&icons, &mut retired));
        assert!(!tail.set_icons(&icons, &mut retired));

        // 只改提示，或者换的是收起来的图：不重画，但旧图照样交出来
        icons[0].tip = "换了".into();
        icons[1].image = picture();
        assert!(!tail.set_icons(&icons, &mut retired));
        icons[1].image = picture();
        assert!(!tail.set_icons(&icons, &mut retired));
        assert_eq!(retired.len(), 1);

        // 一直显示的，和展开之后的
        icons[0].image = picture();
        assert!(tail.set_icons(&icons, &mut retired));
        tail.toggle();
        icons[1].image = picture();
        assert!(tail.set_icons(&icons, &mut retired));
        // 走了一个，又回来了
        assert!(tail.set_icons(&icons[..1], &mut retired));
        assert!(tail.set_icons(&icons, &mut retired));
    }

    #[test]
    fn 没有收起来的就没有箭头() {
        let mut tail = tail(&[icon(1, true)]);
        assert_eq!(seen(&tail)[0], (None, 0.0));
        tail.set_icons(&[icon(1, true), icon(2, false)], &mut Vec::new());
        tail.toggle();
        settle(&mut tail);
        assert_eq!(seen(&tail).len(), 3);
        // 最后一个收起来的也走了，展开的状态不留到下次
        tail.set_icons(&[icon(1, true)], &mut Vec::new());
        settle(&mut tail);
        tail.set_icons(&[icon(1, true), icon(2, false)], &mut Vec::new());
        settle(&mut tail);
        assert_eq!(tail.layout().spill, 0.0);
    }

    #[test]
    fn 展开途中折返不跳() {
        let mut tail = tail(&[icon(1, false), icon(2, false), icon(3, false)]);
        tail.toggle();
        let mut last = 0.0;
        for _ in 0..6 {
            tail.tick(FRAME);
            let spill = tail.layout().spill;
            assert!(spill > last);
            last = spill;
        }
        tail.toggle();
        assert_eq!(tail.layout().spill, last);
        for _ in 0..60 {
            tail.tick(FRAME);
            let spill = tail.layout().spill;
            assert!((spill - last).abs() < CELL * 3.0 * 0.2);
            last = spill;
        }
        assert_eq!(last, 0.0);
    }

    #[test]
    fn 新来的逐渐出现且离开的点不到() {
        let mut tail = tail(&[icon(1, true), icon(2, true)]);
        tail.set_icons(&[icon(2, true), icon(3, true)], &mut Vec::new());
        // 1 正在离开，排在原来的地方；3 还没占地方
        let targets: Vec<_> = seen(&tail).into_iter().skip(1).collect();
        let tray = |id| Some(Target::Tray(id));
        assert_eq!(targets, [(None, CELL), (tray(2), CELL), (tray(3), 0.0)]);
        settle(&mut tail);
        assert_eq!(seen(&tail)[1..], [(tray(2), CELL), (tray(3), CELL)]);
    }

    #[test]
    fn 时间怎么走宽度都不变() {
        for (a, b) in [
            ("9:05", "23:59"),
            ("上午9:05", "下午12:41"),
            ("2026/9/1", "2026/12/16"),
            ("1月2日周三", "12月31日周四"),
        ] {
            let digits = |text: &str| widest(text).chars().filter(char::is_ascii_digit).count();
            assert_eq!(digits(a), digits(b));
        }
        assert_eq!(widest("2026/9/1"), "0000/00/00");
        assert_eq!(widest(""), "");
        assert_eq!(widest("7"), "00");
    }

    #[test]
    fn 状态的说明() {
        let mut status = Status {
            network: Network::Wired,
            volume: Some(Volume {
                percent: 50,
                muted: false,
            }),
            ..Status::default()
        };
        assert_eq!(describe(&status), "有线网络已连接\n音量 50%");
        status.volume = Some(Volume {
            percent: 50,
            muted: true,
        });
        status.battery = Some(Battery {
            percent: 80,
            plugged: true,
        });
        status.network = Network::Wifi(9);
        assert_eq!(
            describe(&status),
            "无线网络已连接，信号良好\n已静音\n电量 80%，已接通电源"
        );
    }
}
