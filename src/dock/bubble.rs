//! 提示气泡：指针停在托盘图标、系统状态或时钟上时，在底板上方显示一段说明。

use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, BoxShadow, ContentMask, FontWeight, Hsla, Task, TextAlign, TextRun, TruncateFrom,
    Window, WrappedLine, hsla, point, px, size, white,
};

use super::paint::{self, Palette};
use crate::motion::{self, Spring, Tick};

/// 停多久才出现，和 Windows 默认的悬停时间一样
pub const DELAY: Duration = Duration::from_millis(400);
/// 离开后这么快又指到下一个，就当作还在挨个看，不再等 [`DELAY`]
const GRACE: Duration = Duration::from_millis(300);

const FONT: f32 = 12.0;
const LINE_HEIGHT: f32 = 17.0;
const MAX_WIDTH: f32 = 300.0;
/// 再长的说明也只显示这么多行，超出的换成省略号，窗口才放得下。系统规定托盘图标的说明最多 127 个字，
/// 全是汉字时差不多就是这么多行
const MAX_LINES: usize = 6;
const INSET: (f32, f32) = (10.0, 6.0);
/// 离底板多远，离屏幕左右边至少多远
const GAP: f32 = 8.0;
const MARGIN: f32 = 8.0;
/// 浮现时往上升多少
const RISE: f32 = 4.0;

pub struct Bubble {
    /// 指着的东西有说明
    aimed: bool,
    /// 1 完全显示，0 看不见
    shown: Spring,
    text: String,
    /// 指着的东西的中线
    x: f32,
    /// 最近一次因为指针离开而消失的时刻
    left: Option<Instant>,
    /// 等 [`DELAY`] 的计时，丢弃就是取消
    pub timer: Option<Task<()>>,
}

impl Bubble {
    pub fn new() -> Self {
        Self {
            aimed: false,
            shown: Spring::at(0.0),
            text: String::new(),
            x: 0.0,
            left: None,
            timer: None,
        }
    }

    /// 看过指针下是什么之后调用：`changed` 是有没有换目标，`tip` 是这个目标有没有说明。
    /// 返回真表示要等 [`DELAY`]，到时间再调用 [`Self::open`]。
    pub fn aim(&mut self, changed: bool, tip: bool, now: Instant) -> bool {
        // 没换目标也可能忽然有了说明：有的程序等指针来了才写
        if !changed && tip == self.aimed {
            return false;
        }
        self.aimed = tip;
        self.timer = None;
        let visible = self.shown.target() == 1.0;
        if !tip {
            if visible {
                self.left = Some(now);
                self.shown.set_target(0.0);
            }
            return false;
        }
        let browsing = visible || self.left.is_some_and(|left| now - left < GRACE);
        if browsing {
            // 挨个看的时候直接换内容，重播一遍浮现只会碍事
            self.open();
            self.shown.jump(1.0);
        }
        !browsing
    }

    pub fn open(&mut self) {
        self.shown.set_target(1.0);
    }

    /// 已经点下去了，不用再解释。要离开之后重新指过来才会再出现。
    pub fn dismiss(&mut self) {
        self.timer = None;
        self.left = None;
        self.shown.set_target(0.0);
    }

    /// 内容和位置跟着指着的东西走：音量在变，托盘图标也可能在动。
    pub fn follow(&mut self, text: String, x: f32) {
        if self.shown.target() == 1.0 {
            self.text = text;
            self.x = x;
        }
    }

    pub fn tick(&mut self, tick: Tick) -> bool {
        self.shown.tick(motion::BUBBLE, 0.01, tick)
    }

    /// 画在底板上沿 `bar` 的上方，不超出窗口的左右边。
    pub fn paint(&self, bar: f32, palette: Palette, window: &mut Window, cx: &mut App) {
        let shown = self.shown.value();
        if shown <= 0.0 || self.text.is_empty() {
            return;
        }
        let (ink, paper, edge, shade) = if palette.dark {
            (
                white().opacity(0.95),
                hsla(0.0, 0.0, 0.16, 0.97),
                white().opacity(0.12),
                0.45,
            )
        } else {
            (
                gpui::black().opacity(0.88),
                hsla(0.0, 0.0, 0.985, 0.97),
                gpui::black().opacity(0.1),
                0.22,
            )
        };
        let lines = self.shape(ink.opacity(shown), window);
        let width = lines.iter().map(|line| f32::from(line.width()));
        let width = width.fold(0.0, f32::max).ceil() + INSET.0 * 2.0;
        let rows = lines.iter().map(|line| line.wrap_boundaries().len() + 1);
        // 截断时按字宽估算换行，和实际排出来的可能差一行，多出来的裁掉
        let rows = rows.sum::<usize>().min(MAX_LINES);
        let height = rows as f32 * LINE_HEIGHT + INSET.1 * 2.0;

        let room = f32::from(window.viewport_size().width) - MARGIN - width;
        let left = (self.x - width * 0.5).min(room).max(MARGIN).round();
        let top = bar - GAP - height + RISE * (1.0 - shown);
        let bounds = Bounds::new(point(px(left), px(top)), size(px(width), px(height)));
        let shadow = BoxShadow {
            color: gpui::black().opacity(shade * shown),
            offset: point(px(0.0), px(2.0)),
            blur_radius: px(8.0),
            spread_radius: px(0.0),
            inset: false,
        };
        window.paint_drop_shadows(bounds, px(6.0).into(), &[shadow]);
        paint::fill(bounds.dilate(px(1.0)), 7.0, edge.opacity(shown), window);
        paint::fill(bounds, 6.0, paper.opacity(shown), window);

        let mut origin = bounds.origin + point(px(INSET.0), px(INSET.1));
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for line in lines {
                let row = px(LINE_HEIGHT);
                if let Err(error) = line.paint(origin, row, TextAlign::Left, None, window, cx) {
                    log::error!("画提示文字失败：{error}");
                }
                origin.y += line.size(row).height;
            }
        });
    }

    fn shape(&self, color: Hsla, window: &Window) -> Vec<WrappedLine> {
        let font = paint::font(FontWeight::NORMAL);
        let runs = [TextRun {
            len: self.text.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
        let system = window.text_system();
        let width = px(MAX_WIDTH);
        // `shape_text` 自己的行数上限不管用：超出的文字照样排在最后一行，伸到气泡外面
        let (text, runs) = system.line_wrapper(font, px(FONT)).truncate_wrapped_line(
            self.text.clone().into(),
            width,
            MAX_LINES,
            "…",
            &runs,
            TruncateFrom::End,
        );
        match system.shape_text(text, px(FONT), &runs, Some(width), None) {
            Ok(lines) => lines.into_vec(),
            Err(error) => {
                log::error!("排提示文字失败：{error}");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Tick = Tick {
        dt: 1.0 / 60.0,
        plays: true,
    };

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    /// 已经完全显示的气泡
    fn visible(now: Instant) -> Bubble {
        let mut bubble = Bubble::new();
        assert!(bubble.aim(true, true, now));
        bubble.open();
        bubble.follow("第一个".into(), 10.0);
        while bubble.tick(FRAME) {}
        bubble
    }

    #[test]
    fn 第一次要等一会儿() {
        let now = Instant::now();
        let mut bubble = Bubble::new();
        assert!(bubble.aim(true, true, now));
        assert!(!bubble.tick(FRAME));
        assert_eq!(bubble.shown.value(), 0.0);
        // 没等到时间就走了，什么都不出现
        assert!(!bubble.aim(true, false, after(now, 100)));
        assert!(!bubble.tick(FRAME));
        assert!(bubble.aim(true, true, after(now, 200)));
    }

    #[test]
    fn 相邻目标之间立即切换不重播() {
        let now = Instant::now();
        let mut bubble = visible(now);
        assert!(!bubble.aim(true, true, after(now, 500)));
        bubble.follow("第二个".into(), 40.0);
        assert_eq!(bubble.shown.value(), 1.0);
        assert_eq!((bubble.text.as_str(), bubble.x), ("第二个", 40.0));
        assert!(!bubble.tick(FRAME));
    }

    #[test]
    fn 经过分隔线再指到下一个也不用重新等() {
        let now = Instant::now();
        let mut bubble = visible(now);
        bubble.aim(true, false, after(now, 500));
        bubble.tick(FRAME);
        assert!(bubble.shown.value() < 1.0);
        assert!(!bubble.aim(true, true, after(now, 600)));
        assert_eq!(bubble.shown.value(), 1.0);

        bubble.aim(true, false, after(now, 700));
        while bubble.tick(FRAME) {}
        assert!(bubble.aim(true, true, after(now, 1100)));
        assert_eq!(bubble.shown.value(), 0.0);
    }

    #[test]
    fn 说明晚一点才有也会出现() {
        let now = Instant::now();
        let mut bubble = Bubble::new();
        assert!(!bubble.aim(true, false, now));
        assert!(bubble.aim(false, true, after(now, 100)));
        // 等的时候每一帧都会再看一遍，不能重新开始等
        assert!(!bubble.aim(false, true, after(now, 200)));
        bubble.open();
        while bubble.tick(FRAME) {}
        assert!(!bubble.aim(false, false, after(now, 900)));
        while bubble.tick(FRAME) {}
        assert_eq!(bubble.shown.value(), 0.0);
    }

    #[test]
    fn 点过之后不再出现() {
        let now = Instant::now();
        let mut bubble = visible(now);
        bubble.dismiss();
        bubble.follow("第一个".into(), 10.0);
        while bubble.tick(FRAME) {}
        assert_eq!(bubble.shown.value(), 0.0);
        // 马上指到旁边的也要重新等，免得挡住刚弹出来的菜单
        assert!(bubble.aim(true, true, after(now, 50)));
    }
}
