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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub left: f32,
    pub width: f32,
    /// 图标的放大倍数
    pub scale: f32,
}

impl Slot {
    pub fn center(&self) -> f32 {
        self.left + self.width * 0.5
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub slots: Vec<Slot>,
    /// 底板的左右边
    pub left: f32,
    pub right: f32,
}

impl Layout {
    /// `presence` 是每个图标的出现进度（0~1，可略微过冲），决定它占多宽。
    ///
    /// 放大时保持指针下的那一点不动、两侧向外让开，所以指针底下的图标不会溜走。
    pub fn new(width: f32, presence: &[f32], metrics: Metrics, focus: Focus) -> Self {
        let slot = metrics.slot();
        let rest_total: f32 = presence.iter().map(|p| slot * p.max(0.0)).sum();
        let rest_left = (width - rest_total) * 0.5;

        let mut rest = rest_left;
        let mut grown = 0.0;
        // 指针所在的静止坐标，对应到放大后的排布里是多少
        let mut pointer = (focus.x <= rest_left).then_some(focus.x - rest_left);
        let mut slots = Vec::with_capacity(presence.len());
        for p in presence.iter().map(|p| p.max(0.0)) {
            let rest_width = slot * p;
            let center = rest + rest_width * 0.5;
            let near = falloff((center - focus.x).abs() / (slot * REACH));
            let scale = 1.0 + (metrics.magnify - 1.0) * focus.amount * near;
            let grown_width = (metrics.icon * scale + SPACING) * p;
            if pointer.is_none() && focus.x <= rest + rest_width {
                let fraction = (focus.x - rest) / rest_width.max(f32::EPSILON);
                pointer = Some(grown + fraction * grown_width);
            }
            slots.push(Slot {
                left: grown,
                width: grown_width,
                scale,
            });
            rest += rest_width;
            grown += grown_width;
        }
        let pointer = pointer.unwrap_or(grown + focus.x - rest);

        let origin = focus.x - pointer;
        for slot in &mut slots {
            slot.left += origin;
        }
        Self {
            slots,
            left: origin - PADDING,
            right: origin + grown + PADDING,
        }
    }

    /// 指针落在哪个图标的格子里。
    pub fn hit(&self, x: f32) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| (slot.left..slot.left + slot.width).contains(&x))
    }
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

    #[test]
    fn 静止时居中且等宽() {
        let layout = at(300.0, 0.0);
        assert!((layout.left + layout.right - WIDTH).abs() < 0.01);
        assert!(
            layout
                .slots
                .iter()
                .all(|s| s.width == 48.0 && s.scale == 1.0)
        );
    }

    #[test]
    fn 放大后图标不重叠() {
        let layout = at(960.0, 1.0);
        for pair in layout.slots.windows(2) {
            assert!((pair[0].left + pair[0].width - pair[1].left).abs() < 0.01);
            let gap = (pair[1].center() - METRICS.icon * pair[1].scale * 0.5)
                - (pair[0].center() + METRICS.icon * pair[0].scale * 0.5);
            assert!(gap > 0.0);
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
            for (a, b) in last.slots.iter().zip(&next.slots) {
                assert!((a.left - b.left).abs() < 0.5);
                assert!((a.scale - b.scale).abs() < 0.01);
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
        assert!(layout.slots.is_empty());
        assert!((layout.left + layout.right - WIDTH).abs() < 0.01);
        assert_eq!(layout.hit(960.0), None);
    }
}
