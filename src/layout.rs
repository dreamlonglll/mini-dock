//! dock 的几何：纯函数，单位都是逻辑像素，坐标以图标层窗口的左上角为原点。
//!
//! 从左到右是开始按钮、应用图标，再是右侧的托盘、系统状态和时钟。前两样随指针放大，右侧的大小固定。

/// 图标下方留给指示条的高度
const INDICATOR_SPACE: f32 = 6.0;
const PADDING: f32 = 8.0;
const SPACING: f32 = 8.0;
/// 区与区之间的空隙，分隔线画在正中
const DIVIDER: f32 = 12.0;
/// 放大影响的半径，以格为单位
const REACH: f32 = 2.5;
/// 底板上方留给提示气泡的高度
const BUBBLE_SPACE: f32 = 128.0;
/// 图标是这么大时，右侧的小图标和文字按原尺寸画
const USUAL_ICON: f32 = 40.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// 静止时的图标边长
    pub icon: f32,
    /// 悬停时的最大放大倍数
    pub magnify: f32,
    /// 整条缩小到几倍，放得下时是 1
    pub zoom: f32,
}

impl Metrics {
    pub fn bar_height(&self) -> f32 {
        self.icon + (PADDING * 2.0 + INDICATOR_SPACE) * self.zoom
    }

    /// 底板的圆角，随图标大小缩放
    pub fn radius(&self) -> f32 {
        self.icon * 0.3 + PADDING * self.zoom
    }

    /// 图标层窗口的高度：底板，加上放大后冒出去的部分或者提示气泡。窗口尺寸固定，动画期间不变。
    pub fn surface_height(&self) -> f32 {
        (self.bar_height() + self.overhang().max(BUBBLE_SPACE)).ceil()
    }

    /// 底板下沿离窗口底边多远。窗口一直伸到屏幕底边：平时留着 `gap`，`away` 从 0 到 1，整条连同投影一起
    /// 滑到窗口下面去。取整到物理像素，图标、底板和玻璃才会走得一样远。
    pub fn lift(&self, gap: f32, away: f32, shadow: f32, scale: f32) -> f32 {
        let lift = gap - (gap + self.bar_height() + shadow) * away;
        (lift * scale).round() / scale
    }

    /// 图标放大后最多冒出底板多高，多留两像素
    pub fn overhang(&self) -> f32 {
        self.icon * (self.magnify - 1.0) + 2.0
    }

    /// 图标底边的位置。从窗口底边往上算：改图标大小时，窗口高度和配置可能差一帧
    pub fn baseline(&self, height: f32) -> f32 {
        height - (PADDING + INDICATOR_SPACE) * self.zoom
    }

    /// 指示条中线的位置
    pub fn indicator_y(&self, height: f32) -> f32 {
        height - (PADDING + INDICATOR_SPACE) * 0.5 * self.zoom
    }

    /// 右侧的小图标和文字按几倍画。图标调得比平常小时它们不跟着缩，不然看不清
    pub fn detail(&self) -> f32 {
        (self.icon / USUAL_ICON).max(self.zoom)
    }

    fn slot(&self) -> f32 {
        self.icon + SPACING * self.zoom
    }

    /// 放大时整条最多变宽多少，指针在正中时左右各一半
    fn swell(&self) -> f32 {
        self.icon * (self.magnify - 1.0) * REACH
    }

    /// 放不下时整条等比缩小。`apps` 是应用图标的个数，出现和离开途中的不足一个。
    pub fn fit(self, width: f32, apps: f32, tail: &Tail) -> Self {
        let wanted = Rest::new(self, apps, tail).total + self.swell();
        // 图标再小就认不出来了，宁可超出屏幕
        let zoom = ((width - PADDING * 2.0) / wanted)
            .max(16.0 / self.icon)
            .min(1.0);
        Self {
            icon: self.icon * zoom,
            zoom,
            ..self
        }
    }
}

/// 右侧的一格：展开箭头、一个托盘图标、系统状态或时钟。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Part {
    /// 前面的分隔线：1 有，0 没有，这一区出现和消失的途中在两者之间
    pub divider: f32,
    /// 还没乘 [`Metrics::detail`]
    pub width: f32,
}

impl Part {
    fn gap(&self, metrics: Metrics) -> f32 {
        DIVIDER * metrics.zoom * self.divider
    }

    fn width(&self, metrics: Metrics) -> f32 {
        self.width * metrics.detail()
    }
}

/// 右侧不放大的部分。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tail {
    pub parts: Vec<Part>,
    /// 其中展开的托盘图标占了多宽。这部分只往右伸，左边的都不动，刚点过的箭头才不会从指针下溜走
    pub spill: f32,
}

/// 指针对放大的影响。
#[derive(Debug, Clone, Copy)]
pub struct Focus {
    pub x: f32,
    /// 0 完全没有放大，1 完全展开
    pub amount: f32,
}

/// 指针落在哪里。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Spot {
    Start,
    App(usize),
    /// 右侧的第几格
    Part(usize),
}

/// 静止时整条有多宽、摆在哪里。
struct Rest {
    total: f32,
    /// 开始按钮和第一个应用之间的空隙，没有应用时不留
    gap: f32,
    spill: f32,
}

impl Rest {
    fn new(metrics: Metrics, apps: f32, tail: &Tail) -> Self {
        let gap = DIVIDER * metrics.zoom * apps.min(1.0);
        let parts = tail.parts.iter();
        let tail_width: f32 = parts.map(|p| p.gap(metrics) + p.width(metrics)).sum();
        Self {
            total: PADDING * 2.0 * metrics.zoom + metrics.slot() * (1.0 + apps) + gap + tail_width,
            gap,
            spill: tail.spill * metrics.detail(),
        }
    }

    /// 底板的左边。不算展开的托盘时整条居中；右边伸到头了，整条才往左让。
    fn left(&self, width: f32, metrics: Metrics) -> f32 {
        let margin = PADDING + metrics.swell() * 0.5;
        let centered = (width - self.total + self.spill) * 0.5;
        // 缩到最小还放不下时，两边超出一样多
        centered
            .min(width - margin - self.total)
            .max((width - self.total) * 0.5)
    }
}

/// 一次排布。会放大的那些，位置有两种量法：“格”是静止时的位置，第一个应用的左边是 0，一个图标占一格，
/// 开始按钮在 0 的左边；“像素”是放大之后实际画在哪里。
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// 底板的左右边（像素）
    pub left: f32,
    pub right: f32,
    /// 开始按钮的中心在第几格
    pub start: f32,
    /// 右侧每一格的左右边（像素）
    pub parts: Vec<(f32, f32)>,
    /// 各条分隔线的位置（像素）和浓淡
    pub dividers: Vec<(f32, f32)>,
    /// 格子之间每条边界的位置：（格，像素）。头两条是开始按钮的
    edges: Vec<(f32, f32)>,
    metrics: Metrics,
    /// 指针在第几格
    focus: f32,
    amount: f32,
}

impl Layout {
    /// `presence` 是每个应用图标的出现进度（0~1，可略微过冲），决定它占多宽。
    ///
    /// 放大时保持指针下的那一点不动、两侧向外让开，所以指针底下的图标不会溜走。指针在右侧时也一样：
    /// 右侧始终待在静止时的位置，只有它左边的在动。
    pub fn new(width: f32, presence: &[f32], tail: &Tail, metrics: Metrics, focus: Focus) -> Self {
        let apps: f32 = presence.iter().map(|p| p.max(0.0)).sum();
        let rest = Rest::new(metrics, apps, tail);
        let (slot, zoom) = (metrics.slot(), metrics.zoom);
        let (padding, spacing) = (PADDING * zoom, SPACING * zoom);
        let gap = rest.gap / slot;
        let zero = rest.left(width, metrics) + padding + slot + rest.gap;
        let mut layout = Self {
            left: 0.0,
            right: 0.0,
            start: -gap - 0.5,
            parts: Vec::with_capacity(tail.parts.len()),
            dividers: Vec::with_capacity(tail.parts.len() + 1),
            edges: Vec::with_capacity(presence.len() + 3),
            metrics,
            focus: (focus.x - zero) / slot,
            amount: focus.amount,
        };

        // 先从 0 排起，再整体平移到指针下的那一点不动的位置
        let start = metrics.icon * layout.scale(layout.start) + spacing;
        let (mut place, mut x) = (0.0, start + rest.gap);
        layout
            .edges
            .extend([(-gap - 1.0, 0.0), (-gap, start), (place, x)]);
        for p in presence.iter().map(|p| p.max(0.0)) {
            let scale = layout.scale(place + p * 0.5);
            place += p;
            x += (metrics.icon * scale + spacing) * p;
            layout.edges.push((place, x));
        }
        let origin = focus.x - layout.x(layout.focus);
        let (origin, mut x) = (steady(origin), steady(origin + x));
        for edge in &mut layout.edges {
            edge.1 += origin;
        }
        layout.left = origin - padding;

        let middle = origin + start + rest.gap * 0.5;
        layout.dividers.push((middle, apps.min(1.0)));
        for part in &tail.parts {
            let left = x + part.gap(metrics);
            layout.dividers.push(((x + left) * 0.5, part.divider));
            x = left + part.width(metrics);
            layout.parts.push((left, x));
        }
        layout.right = x + padding;
        layout
    }

    /// 中心在第 `place` 格的图标画在哪里：中心（像素）和放大倍数。
    pub fn icon(&self, place: f32) -> (f32, f32) {
        (self.x(place), self.scale(place))
    }

    /// 像素换算成格，是 [`Self::icon`] 的反过来。
    pub fn place(&self, x: f32) -> f32 {
        let edges = self.edges.iter().map(|(place, x)| (*x, *place));
        convert(edges, 1.0 / self.metrics.slot(), x)
    }

    /// 指针落在哪个应用图标的格子里。
    fn hit(&self, x: f32) -> Option<usize> {
        self.edges[2..]
            .windows(2)
            .position(|edges| (edges[0].1..edges[1].1).contains(&x))
    }

    /// 指针落在哪里。最左和最右两样一直算到底板的边上，鼠标甩过头也点得中。
    pub fn spot(&self, x: f32) -> Option<Spot> {
        if (self.left..self.edges[1].1).contains(&x) {
            return Some(Spot::Start);
        }
        if let Some(index) = self.hit(x) {
            return Some(Spot::App(index));
        }
        // 收起来的图标宽度是 0，看不见也就点不到
        let shown = |(left, right): &(f32, f32)| right > left;
        let mut parts = self.parts.iter();
        let index = parts.rposition(|part| shown(part) && x >= part.0)?;
        let last = !self.parts[index + 1..].iter().any(shown);
        let right = if last {
            self.right
        } else {
            self.parts[index].1
        };
        (x < right).then_some(Spot::Part(index))
    }

    /// 右侧从哪里开始（像素）。
    pub fn tail(&self) -> f32 {
        self.edges.last().map_or(0.0, |(_, x)| *x)
    }

    fn x(&self, place: f32) -> f32 {
        convert(self.edges.iter().copied(), self.metrics.slot(), place)
    }

    fn scale(&self, place: f32) -> f32 {
        let near = falloff((place - self.focus).abs() / REACH);
        1.0 + (self.metrics.magnify - 1.0) * self.amount * near
    }
}

/// 去掉浮点误差。底板、指示条和右侧的小图标最后都对齐到整像素，静止时又常常正好落在两个像素中间，
/// 误差会让它们随着指针移动来回跳一格。
fn steady(x: f32) -> f32 {
    const STEPS: f32 = 64.0;
    (x * STEPS).round() / STEPS
}

/// 抽屉拉开 `open`（0~1）时各格露出多宽：从左边起依次露出来，每一格的位置始终不变。
pub fn unroll(widths: &[f32], open: f32) -> Vec<f32> {
    let mut room = widths.iter().sum::<f32>() * open.clamp(0.0, 1.0);
    let shown = widths.iter().map(|width| {
        let shown = room.min(*width);
        room -= shown;
        shown
    });
    shown.collect()
}

/// 每个图标的中心在第几格。
pub fn centers(presence: &[f32]) -> Vec<f32> {
    let mut left = 0.0;
    let center = |p: &f32| {
        let p = p.max(0.0);
        left += p;
        left - p * 0.5
    };
    presence.iter().map(center).collect()
}

/// 拖着的图标现在排第 `index`，中心被拖到了第 `place` 格，它该排第几。
pub fn destination(presence: &[f32], index: usize, place: f32) -> usize {
    // 越过边界一点才换位，免得停在边界上时来回跳
    const STICKY: f32 = 0.06;
    let mut left = 0.0;
    let mut found = None;
    for (slot, p) in presence.iter().map(|p| p.max(0.0)).enumerate() {
        let right = left + p;
        if slot == index && (left - STICKY..=right + STICKY).contains(&place) {
            return index;
        }
        if found.is_none() && place < right {
            found = Some(slot);
        }
        left = right;
    }
    found.unwrap_or(presence.len().saturating_sub(1))
}

/// 拖到两头以外时越拖越沉，最多再出去一点，不会离开底板。
pub fn hold(place: f32, presence: &[f32]) -> f32 {
    const SLACK: f32 = 0.15;
    let total: f32 = presence.iter().map(|p| p.max(0.0)).sum();
    let inside = place.clamp(0.5, (total - 0.5).max(0.5));
    let over = place - inside;
    inside + over * SLACK / (SLACK + over.abs())
}

/// 按一串从小到大的对应点换算：两点之间按比例，两头以外按 `slope` 延伸。
fn convert(mut points: impl Iterator<Item = (f32, f32)>, slope: f32, value: f32) -> f32 {
    let (mut from, mut to) = points.next().unwrap_or_default();
    if value > from {
        for (next_from, next_to) in points {
            if value <= next_from {
                return to + (value - from) / (next_from - from) * (next_to - to);
            }
            (from, to) = (next_from, next_to);
        }
    }
    to + (value - from) * slope
}

/// 升余弦：中心为 1，边缘为 0，两端斜率都是 0，放大区移动时没有折角。
fn falloff(distance: f32) -> f32 {
    if distance >= 1.0 {
        0.0
    } else {
        0.5 + 0.5 * (std::f32::consts::PI * distance).cos()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: Metrics = Metrics {
        icon: 40.0,
        magnify: 1.25,
        zoom: 1.0,
    };
    const WIDTH: f32 = 1920.0;
    const STILL: Focus = Focus {
        x: 0.0,
        amount: 0.0,
    };

    const fn part(divider: f32, width: f32) -> Part {
        Part { divider, width }
    }

    /// 箭头、两个收起来的图标（展开到 `open`）、一个一直显示的图标、状态、时钟
    fn tail(open: f32) -> Tail {
        let hidden = unroll(&[28.0; 2], open);
        Tail {
            parts: vec![
                part(1.0, 22.0),
                part(0.0, hidden[0]),
                part(0.0, hidden[1]),
                part(0.0, 28.0),
                part(1.0, 80.0),
                part(1.0, 70.0),
            ],
            spill: hidden.iter().sum(),
        }
    }

    fn at(x: f32, amount: f32) -> Layout {
        Layout::new(WIDTH, &[1.0; 8], &tail(0.0), METRICS, Focus { x, amount })
    }

    /// 8 个图标各自的（中心，放大倍数）
    fn icons(layout: &Layout) -> Vec<(f32, f32)> {
        let centers = centers(&[1.0; 8]);
        centers.iter().map(|place| layout.icon(*place)).collect()
    }

    #[test]
    fn 静止时居中且等宽() {
        let layout = at(300.0, 0.0);
        assert!((layout.left + layout.right - WIDTH).abs() < 0.01);
        let first = layout.left + PADDING + 48.0 + DIVIDER + 24.0;
        for (index, (center, scale)) in icons(&layout).into_iter().enumerate() {
            assert!((center - (first + index as f32 * 48.0)).abs() < 0.01);
            assert_eq!(scale, 1.0);
        }
        let (start, scale) = layout.icon(layout.start);
        assert!((start - (layout.left + PADDING + 24.0)).abs() < 0.01);
        assert_eq!(scale, 1.0);
    }

    #[test]
    fn 放大后图标不重叠() {
        let layout = at(960.0, 1.0);
        for pair in icons(&layout).windows(2) {
            let gap = (pair[1].0 - METRICS.icon * pair[1].1 * 0.5)
                - (pair[0].0 + METRICS.icon * pair[0].1 * 0.5);
            assert!((gap - SPACING).abs() < 0.01);
        }
    }

    #[test]
    fn 展开过程中指针下的图标不变() {
        let rest = at(0.0, 0.0);
        let mut seen = Vec::new();
        for x in (rest.left as i32 + 1)..(rest.right as i32 - 1) {
            let x = x as f32 + 0.5;
            let spot = at(x, 0.0).spot(x);
            for step in 0..=10 {
                assert_eq!(at(x, step as f32 / 10.0).spot(x), spot, "x={x} step={step}");
            }
            if seen.last() != Some(&spot) {
                seen.push(spot);
            }
        }
        // 从左扫到右，每样东西都指得到，中间只有分隔线处落空
        let part = |index| Some(Spot::Part(index));
        let mut all = vec![Some(Spot::Start), None];
        all.extend((0..8).map(|index| Some(Spot::App(index))));
        all.extend([None, part(0), part(3), None, part(4), None, part(5)]);
        assert_eq!(seen, all);
    }

    #[test]
    fn 收起来的图标点不到() {
        let parts = vec![part(1.0, 24.0), part(0.0, 0.0), part(0.0, 0.0)];
        let tail = Tail { parts, spill: 0.0 };
        let layout = Layout::new(WIDTH, &[1.0; 8], &tail, METRICS, STILL);
        for x in [layout.tail() + DIVIDER, layout.right - 1.0] {
            assert_eq!(layout.spot(x), Some(Spot::Part(0)));
        }
    }

    #[test]
    fn 指针移动时布局连续() {
        let mut last = at(700.0, 1.0);
        for i in 1..2000 {
            let next = at(700.0 + i as f32 * 0.25, 1.0);
            for (a, b) in icons(&last).into_iter().zip(icons(&next)) {
                assert!((a.0 - b.0).abs() < 0.5);
                assert!((a.1 - b.1).abs() < 0.01);
            }
            last = next;
        }
    }

    #[test]
    fn 放大后仍在窗口高度内() {
        for icon in [24.0, 40.0, 96.0] {
            for magnify in [1.0, 1.25, 2.0] {
                let metrics = Metrics {
                    icon,
                    magnify,
                    ..METRICS
                };
                assert!(metrics.baseline(metrics.surface_height()) - icon * magnify >= 0.0);
            }
        }
    }

    #[test]
    fn 滑出屏幕时整条连投影都出界() {
        for (gap, scale) in [(0.0, 1.0), (8.0, 1.25), (64.0, 2.0)] {
            let lift = |away| METRICS.lift(gap, away, 30.0, scale);
            assert_eq!(lift(0.0), gap);
            // 投影的上沿正好落到窗口底边
            assert!((lift(1.0) + METRICS.bar_height() + 30.0).abs() <= 0.5 / scale);
            for step in 1..=20 {
                let (last, next) = (lift((step - 1) as f32 / 20.0), lift(step as f32 / 20.0));
                assert!(next < last);
                assert!((next * scale).fract().abs() < 1e-3, "{next}");
            }
        }
    }

    #[test]
    fn 离开中的图标让出空间() {
        let strip = |presence| Layout::new(WIDTH, presence, &tail(0.0), METRICS, STILL);
        let (full, leaving) = (strip(&[1.0, 1.0, 1.0]), strip(&[1.0, 0.0, 1.0]));
        assert!((full.right - full.left - (leaving.right - leaving.left) - 48.0).abs() < 0.01);
    }

    #[test]
    fn 图标过多时缩小到能放下() {
        for open in [0.0, 1.0] {
            let tail = tail(open);
            let metrics = METRICS.fit(WIDTH, 60.0, &tail);
            assert!(metrics.icon < 40.0);
            for x in 0..WIDTH as i32 {
                let focus = Focus {
                    x: x as f32,
                    amount: 1.0,
                };
                let layout = Layout::new(WIDTH, &[1.0; 60], &tail, metrics, focus);
                assert!(layout.left >= 0.0 && layout.right <= WIDTH, "x={x}");
            }
            assert_eq!(METRICS.fit(WIDTH, 8.0, &tail), METRICS);
        }
    }

    #[test]
    fn 缩小时各部分比例不变() {
        let tail = tail(1.0);
        let small = METRICS.fit(WIDTH, 60.0, &tail);
        let wide = Layout::new(WIDTH, &[1.0; 60], &tail, METRICS, STILL);
        let fitted = Layout::new(WIDTH, &[1.0; 60], &tail, small, STILL);
        let ratio = (fitted.right - fitted.left) / (wide.right - wide.left);
        assert!((ratio - small.zoom).abs() < 1e-4);
        let clock = |layout: &Layout| layout.parts[5].1 - layout.parts[5].0;
        assert!((clock(&fitted) / clock(&wide) - small.zoom).abs() < 1e-3);
        assert!((small.bar_height() / METRICS.bar_height() - small.zoom).abs() < 1e-4);
    }

    #[test]
    fn 没有图标也能算() {
        let focus = Focus {
            x: 5.0,
            amount: 1.0,
        };
        for tail in [Tail::default(), tail(0.0)] {
            let layout = Layout::new(WIDTH, &[], &tail, METRICS, focus);
            assert!((layout.left + layout.right - WIDTH).abs() < 0.01);
            assert_eq!(layout.hit(960.0), None);
            assert_eq!(layout.dividers[0].1, 0.0);
            assert_eq!(layout.spot(layout.left + 10.0), Some(Spot::Start));
        }
    }

    #[test]
    fn 格和像素能来回换算() {
        // 中间那个正在离开，已经不占宽度
        let presence = [1.0, 0.4, 0.0, 1.0, 1.0];
        let focus = Focus {
            x: 930.0,
            amount: 0.7,
        };
        let layout = Layout::new(WIDTH, &presence, &tail(0.0), METRICS, focus);
        for step in -20..60 {
            let place = step as f32 * 0.1;
            let back = layout.place(layout.icon(place).0);
            assert!((back - place).abs() < 1e-3, "{place} -> {back}");
        }
    }

    #[test]
    fn 指针在右侧时右侧一点都不动() {
        let rest = at(0.0, 0.0);
        for x in rest.tail() as i32 + 1..rest.right as i32 {
            for step in 0..=10 {
                let layout = at(x as f32 + 0.3, step as f32 / 10.0);
                assert_eq!(layout.parts, rest.parts);
                assert_eq!(layout.right, rest.right);
            }
        }
    }

    #[test]
    fn 没放大时位置和指针在哪里无关() {
        // 整条宽度是奇数，底板的边正好在两个像素中间
        let strip = |x| {
            let parts = vec![part(1.0, 23.0)];
            let tail = Tail { parts, spill: 0.0 };
            let layout = Layout::new(WIDTH, &[1.0; 8], &tail, METRICS, Focus { x, ..STILL });
            let icons = icons(&layout);
            (
                layout.left,
                layout.right,
                layout.parts,
                layout.dividers,
                icons,
            )
        };
        let rest = strip(0.0);
        assert_eq!(rest.0.fract(), 0.5);
        for step in 0..4000 {
            assert_eq!(strip(step as f32 * 0.47), rest);
        }
    }

    #[test]
    fn 展开托盘时左边的都不动() {
        let strip = |open| Layout::new(WIDTH, &[1.0; 8], &tail(open), METRICS, STILL);
        let closed = strip(0.0);
        for step in 0..=10 {
            let open = strip(step as f32 / 10.0);
            assert!((open.left - closed.left).abs() < 0.01);
            // 箭头，以及右边那些整体右移的距离
            assert!((open.parts[0].0 - closed.parts[0].0).abs() < 0.01);
            assert!((open.right - closed.right - 5.6 * step as f32).abs() < 0.01);
        }
    }

    #[test]
    fn 右边没地方时展开托盘整条往左让() {
        let hidden = [28.0; 30];
        let strip = |open| {
            let shown = unroll(&hidden, open);
            let spill = shown.iter().sum();
            let parts = shown.into_iter().map(|width| part(0.0, width)).collect();
            Layout::new(WIDTH, &[1.0; 16], &Tail { parts, spill }, METRICS, STILL)
        };
        let mut last = strip(0.0);
        for step in 1..=200 {
            let next = strip(step as f32 / 200.0);
            assert!(next.left <= last.left + 0.01 && next.right >= last.right - 0.01);
            assert!(next.left >= 0.0 && next.right <= WIDTH);
            // 不会忽然跳一大步
            assert!(last.left - next.left < 5.0);
            last = next;
        }
        assert!(last.left < strip(0.0).left);
    }

    #[test]
    fn 抽屉从左边起依次露出来() {
        let widths = [20.0, 28.0, 28.0];
        assert_eq!(unroll(&widths, 0.0), [0.0; 3]);
        assert_eq!(unroll(&widths, 0.5), [20.0, 18.0, 0.0]);
        assert_eq!(unroll(&widths, 1.0), widths);
        assert!(unroll(&[], 0.5).is_empty());
    }

    #[test]
    fn 拖过邻居一半才换位且不抖() {
        let all = [1.0; 4];
        assert_eq!(destination(&all, 1, 1.5), 1);
        assert_eq!(destination(&all, 1, 2.05), 1);
        assert_eq!(destination(&all, 1, 2.1), 2);
        // 换过去之后退回同一点，不会马上又换回来
        assert_eq!(destination(&all, 2, 2.05), 2);
        assert_eq!(destination(&all, 2, 1.95), 2);
        assert_eq!(destination(&all, 2, 1.9), 1);
        // 一下拖出很远，直接到头
        assert_eq!(destination(&all, 1, 9.0), 3);
        assert_eq!(destination(&all, 1, -9.0), 0);
    }

    #[test]
    fn 拖出两头时越来越沉() {
        let all = [1.0; 4];
        assert_eq!(hold(2.0, &all), 2.0);
        assert!((hold(3.51, &all) - 3.51).abs() < 0.002);
        let (near, far) = (hold(4.0, &all), hold(40.0, &all));
        assert!(near < far && far < 3.65);
        assert!(hold(-40.0, &all) > 0.35);
        // 只有一个图标也不会出错
        assert!((hold(0.5, &[0.3]) - 0.5).abs() < 1e-6);
    }
}
