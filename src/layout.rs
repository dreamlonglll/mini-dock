//! dock 的几何：纯函数，单位都是逻辑像素，坐标以图标层窗口的左上角为原点。

/// 图标下方留给指示条的高度
const INDICATOR_SPACE: f32 = 6.0;
const PADDING: f32 = 8.0;
const SPACING: f32 = 8.0;
/// 放大影响的半径，以格为单位
const REACH: f32 = 2.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// 静止时的图标边长
    pub icon: f32,
    /// 悬停时的最大放大倍数
    pub magnify: f32,
}

impl Metrics {
    pub fn bar_height(&self) -> f32 {
        self.icon + PADDING * 2.0 + INDICATOR_SPACE
    }

    /// 底板的圆角，随图标大小缩放
    pub fn radius(&self) -> f32 {
        self.icon * 0.3 + PADDING
    }

    /// 图标层窗口的高度：底板再加上放大后冒出去的部分。窗口尺寸固定，动画期间不变。
    pub fn surface_height(&self) -> f32 {
        (self.bar_height() + self.icon * (self.magnify - 1.0)).ceil() + 2.0
    }

    /// 图标底边的位置。从窗口底边往上算：改图标大小时，窗口高度和配置可能差一帧
    pub fn baseline(&self, height: f32) -> f32 {
        height - PADDING - INDICATOR_SPACE
    }

    /// 指示条中线的位置
    pub fn indicator_y(&self, height: f32) -> f32 {
        height - PADDING * 0.5 - INDICATOR_SPACE * 0.5
    }

    fn slot(&self) -> f32 {
        self.icon + SPACING
    }

    /// 图标太多放不下时整体缩小。
    pub fn fit(self, width: f32, count: usize) -> Self {
        let room = width - PADDING * 4.0 - self.icon * (self.magnify - 1.0) * REACH * 2.0;
        let wanted = self.slot() * count as f32;
        if count == 0 || wanted <= room {
            return self;
        }
        Self {
            icon: (room / count as f32 - SPACING).max(16.0),
            ..self
        }
    }
}

/// 指针对放大的影响。
#[derive(Debug, Clone, Copy)]
pub struct Focus {
    pub x: f32,
    /// 0 完全没有放大，1 完全展开
    pub amount: f32,
}

/// 一次排布。位置有两种量法：“格”是静止时的位置，最左边是 0，一个图标占一格；
/// “像素”是放大之后实际画在哪里。
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// 底板的左右边（像素）
    pub left: f32,
    pub right: f32,
    /// 格子之间每条边界的位置：（格，像素）
    edges: Vec<(f32, f32)>,
    metrics: Metrics,
    /// 指针在第几格
    focus: f32,
    amount: f32,
}

impl Layout {
    /// `presence` 是每个图标的出现进度（0~1，可略微过冲），决定它占多宽。
    ///
    /// 放大时保持指针下的那一点不动、两侧向外让开，所以指针底下的图标不会溜走。
    pub fn new(width: f32, presence: &[f32], metrics: Metrics, focus: Focus) -> Self {
        let total: f32 = presence.iter().map(|p| p.max(0.0)).sum();
        let mut layout = Self {
            left: 0.0,
            right: 0.0,
            edges: Vec::with_capacity(presence.len() + 1),
            metrics,
            focus: (focus.x - width * 0.5) / metrics.slot() + total * 0.5,
            amount: focus.amount,
        };
        // 先从 0 排起，再整体平移到指针下的那一点不动的位置
        let (mut place, mut x) = (0.0, 0.0);
        layout.edges.push((place, x));
        for p in presence.iter().map(|p| p.max(0.0)) {
            let scale = layout.scale(place + p * 0.5);
            place += p;
            x += (metrics.icon * scale + SPACING) * p;
            layout.edges.push((place, x));
        }
        let origin = focus.x - layout.x(layout.focus);
        for edge in &mut layout.edges {
            edge.1 += origin;
        }
        layout.left = origin - PADDING;
        layout.right = origin + x + PADDING;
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

    /// 指针落在哪个图标的格子里。
    pub fn hit(&self, x: f32) -> Option<usize> {
        self.edges
            .windows(2)
            .position(|edges| (edges[0].1..edges[1].1).contains(&x))
    }

    fn x(&self, place: f32) -> f32 {
        convert(self.edges.iter().copied(), self.metrics.slot(), place)
    }

    fn scale(&self, place: f32) -> f32 {
        let near = falloff((place - self.focus).abs() / REACH);
        1.0 + (self.metrics.magnify - 1.0) * self.amount * near
    }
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
    };
    const WIDTH: f32 = 1920.0;

    fn at(x: f32, amount: f32) -> Layout {
        Layout::new(WIDTH, &[1.0; 8], METRICS, Focus { x, amount })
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
        for (index, (center, scale)) in icons(&layout).into_iter().enumerate() {
            assert!((center - (WIDTH * 0.5 + (index as f32 - 3.5) * 48.0)).abs() < 0.01);
            assert_eq!(scale, 1.0);
        }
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
        for x in (rest.left as i32 + 9)..(rest.right as i32 - 9) {
            let x = x as f32 + 0.5;
            let hit = at(x, 0.0).hit(x);
            assert!(hit.is_some());
            for step in 0..=10 {
                assert_eq!(at(x, step as f32 / 10.0).hit(x), hit, "x={x} step={step}");
            }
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
                let metrics = Metrics { icon, magnify };
                assert!(metrics.baseline(metrics.surface_height()) - icon * magnify >= 0.0);
            }
        }
    }

    #[test]
    fn 离开中的图标让出空间() {
        let focus = Focus {
            x: 0.0,
            amount: 0.0,
        };
        let full = Layout::new(WIDTH, &[1.0, 1.0, 1.0], METRICS, focus);
        let leaving = Layout::new(WIDTH, &[1.0, 0.0, 1.0], METRICS, focus);
        assert!((full.right - full.left - (leaving.right - leaving.left) - 48.0).abs() < 0.01);
    }

    #[test]
    fn 图标过多时缩小到能放下() {
        let metrics = METRICS.fit(WIDTH, 60);
        assert!(metrics.icon < 40.0);
        let focus = Focus {
            x: 960.0,
            amount: 1.0,
        };
        let layout = Layout::new(WIDTH, &[1.0; 60], metrics, focus);
        assert!(layout.left >= 0.0 && layout.right <= WIDTH);
        assert_eq!(METRICS.fit(WIDTH, 8), METRICS);
    }

    #[test]
    fn 没有图标也能算() {
        let layout = Layout::new(
            WIDTH,
            &[],
            METRICS,
            Focus {
                x: 5.0,
                amount: 1.0,
            },
        );
        assert!((layout.left + layout.right - WIDTH).abs() < 0.01);
        assert_eq!(layout.hit(960.0), None);
    }

    #[test]
    fn 格和像素能来回换算() {
        // 中间那个正在离开，已经不占宽度
        let presence = [1.0, 0.4, 0.0, 1.0, 1.0];
        let focus = Focus {
            x: 930.0,
            amount: 0.7,
        };
        let layout = Layout::new(WIDTH, &presence, METRICS, focus);
        for step in -10..60 {
            let place = step as f32 * 0.1;
            let back = layout.place(layout.icon(place).0);
            assert!((back - place).abs() < 1e-3, "{place} -> {back}");
        }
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
