//! 基本画法：颜色、底色块、贴图和文字。只管画，不管动画。

use std::sync::Arc;

use gpui::{
    App, BorderStyle, Bounds, Font, FontFeatures, FontWeight, Hsla, Interactivity, Pixels, Point,
    RenderImage, ShapedLine, SharedString, TextAlign, TextRun, Window, hsla, point, px, quad, size,
    transparent_black, white,
};

use super::marks::Badge;

/// 一种明暗下用到的颜色。
#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// 文字、图标和底色块用的颜色
    pub ink: Hsla,
    /// 反色的描边：玻璃很透，背后和 `ink` 一样深浅时靠它看清
    pub halo: Hsla,
}

impl Palette {
    pub fn new(dark: bool) -> Self {
        let (ink, halo) = if dark {
            (white(), gpui::black())
        } else {
            (gpui::black(), white())
        };
        Self {
            dark,
            ink,
            halo: halo.opacity(0.35),
        }
    }

    /// 浮在 dock 上面的东西用的颜色。
    pub fn sheet(&self) -> Sheet {
        let black = gpui::black();
        if self.dark {
            Sheet {
                ink: white().opacity(0.95),
                paper: hsla(0.0, 0.0, 0.16, 0.97),
                edge: white().opacity(0.12),
                shade: black.opacity(0.45),
            }
        } else {
            Sheet {
                ink: black.opacity(0.88),
                paper: hsla(0.0, 0.0, 0.985, 0.97),
                edge: black.opacity(0.1),
                shade: black.opacity(0.22),
            }
        }
    }

    /// 关闭按钮指着时的底色，和 Windows 标题栏上的一样红。
    pub fn danger(&self) -> Hsla {
        hsla(5.0 / 360.0, 0.75, 0.44, 1.0)
    }

    /// 请求注意的底色，和 Windows 任务栏一样用橙色。
    pub fn alert(&self) -> Hsla {
        if self.dark {
            hsla(27.0 / 360.0, 1.0, 0.56, 0.72)
        } else {
            hsla(27.0 / 360.0, 1.0, 0.52, 0.72)
        }
    }
}

/// 提示气泡、右键菜单和窗口预览：文字、底、细边和投影的颜色。
pub struct Sheet {
    pub ink: Hsla,
    pub paper: Hsla,
    pub edge: Hsla,
    pub shade: Hsla,
}

pub fn fill(bounds: Bounds<Pixels>, radius: f32, color: Hsla, window: &mut Window) {
    window.paint_quad(quad(
        bounds,
        px(radius),
        color,
        px(0.0),
        transparent_black(),
        BorderStyle::default(),
    ));
}

/// 边长 `side` 的大图标背后的底色块。比一格窄一点，相邻几个都亮着时才不会连成一片。
pub fn plate(center: Point<Pixels>, side: f32, zoom: f32, color: Hsla, window: &mut Window) {
    fill(
        square(center, side + 6.0 * zoom),
        side * 0.24,
        color,
        window,
    );
}

/// 中心在 `center`、边长 `side` 的正方形。
pub fn square(center: Point<Pixels>, side: f32) -> Bounds<Pixels> {
    Bounds::centered_at(center, size(px(side), px(side)))
}

/// 区与区之间的分隔线：一深一浅并排，像刻在玻璃上的槽，背后是什么颜色都看得见。
pub fn divider(
    x: f32,
    middle: f32,
    zoom: f32,
    strength: f32,
    palette: Palette,
    window: &mut Window,
) {
    let height = 26.0 * zoom;
    for (offset, color) in [
        (0.0, palette.ink.opacity(0.2)),
        (1.0, palette.halo.opacity(0.8)),
    ] {
        let origin = point(px(x - 1.0 + offset), px(middle - height * 0.5));
        let line = Bounds::new(origin, size(px(1.0), px(height)));
        fill(line, 0.0, color.opacity(strength), window);
    }
}

/// 图标下方的指示条，`active` 为 1 是前台，0 是后台。
pub fn indicator(
    center: Point<Pixels>,
    active: f32,
    zoom: f32,
    palette: Palette,
    window: &mut Window,
) {
    let size = size(px((5.0 + 11.0 * active) * zoom), px(3.0 * zoom));
    let bar = Bounds::centered_at(center, size);
    let radius = 1.5 * zoom;
    fill(bar.dilate(px(1.0)), radius + 1.0, palette.halo, window);
    let color = palette.ink.opacity(0.45 + 0.45 * active);
    fill(bar, radius, color, window);
}

/// 角标，压在图标 `icon` 的右下角，大小随图标一起变。
pub fn badge(
    badge: &Badge,
    icon: Bounds<Pixels>,
    zoom: f32,
    palette: Palette,
    window: &mut Window,
    cx: &mut App,
) {
    let presence = badge.presence();
    if presence <= 0.0 {
        return;
    }
    let side = f32::from(icon.size.width) * 0.45;
    let center = icon.bottom_right() - point(px(side * 0.36), px(side * 0.36));
    let side = side * (0.6 + 0.4 * presence);
    // 垫一块不透明的圆底：角标压在图标上，颜色一样时靠它分开
    let paper = if palette.dark { 0.13 } else { 1.0 };
    let paper = gpui::opaque_grey(paper, presence.min(1.0));
    let plate = square(center, side + 3.0 * zoom);
    fill(plate, f32::from(plate.size.width) * 0.5, paper, window);
    for (image, alpha) in badge.images() {
        let alpha = alpha * presence.min(1.0);
        picture(Some(image), square(center, side), alpha, window, cx);
    }
}

/// 把贴图画满 `bounds`。没有图时画一个灰块占位。
pub fn picture(
    image: Option<&Arc<RenderImage>>,
    bounds: Bounds<Pixels>,
    alpha: f32,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(image) = image else {
        let inset = bounds.size.width * 0.1;
        let grey = gpui::opaque_grey(0.5, 0.6 * alpha);
        fill(bounds.dilate(-inset), f32::from(inset) * 2.0, grey, window);
        return;
    };
    // gpui 会把贴图的边吸附到整数像素，慢速移动时一格一格地跳。只画完整覆盖的像素，
    // 让它去裁贴图，位移就有半个像素的精度
    let visible = inner_pixels(bounds, window.scale_factor());
    fade(alpha, window, cx, |window| {
        let painted = window.paint_image(visible, bounds, 0.0.into(), image.clone(), 0, false);
        if let Err(error) = painted {
            log::error!("画图标失败：{error}");
        }
    });
}

/// 让 `paint` 画的东西整体淡化。贴图自己没有不透明度，只能借元素的。
fn fade(alpha: f32, window: &mut Window, cx: &mut App, paint: impl FnOnce(&mut Window)) {
    if alpha >= 1.0 {
        return paint(window);
    }
    let mut element = Interactivity::new();
    element.base_style.opacity = Some(alpha.max(0.0));
    let bounds = Bounds::default();
    element.paint(None, None, bounds, None, window, cx, |_, window, _| {
        paint(window);
    });
}

/// 一行文字。
pub struct Text<'a> {
    pub text: &'a str,
    pub size: f32,
    pub weight: FontWeight,
}

/// 界面字体。数字等宽，时间和音量变化时才不会左右晃。
pub fn font(weight: FontWeight) -> Font {
    Font {
        features: FontFeatures(Arc::new(vec![("tnum".into(), 1)])),
        weight,
        ..Font::default()
    }
}

impl Text<'_> {
    fn shape(&self, color: Hsla, window: &Window) -> ShapedLine {
        let run = TextRun {
            len: self.text.len(),
            font: font(self.weight),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let text = SharedString::from(self.text.to_owned());
        let system = window.text_system();
        system.shape_line(text, px(self.size), &[run], None)
    }

    pub fn width(&self, window: &Window) -> f32 {
        f32::from(self.shape(gpui::black(), window).width())
    }

    /// 以 `center` 为中心画，四周带一圈反色的描边。
    pub fn paint(
        &self,
        center: Point<Pixels>,
        color: Hsla,
        halo: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let system = window.text_system();
        let cap = system.cap_height(system.resolve_font(&font(self.weight)), px(self.size));
        // 描边分两圈，外圈更淡，看起来是一层柔边而不是一道硬线
        let ring = |radius: f32, alpha: f32| {
            (0..8).map(move |step| {
                let (y, x) = (step as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
                ((x * radius, y * radius), halo.opacity(alpha))
            })
        };
        let passes = ring(2.0, 0.3).chain(ring(1.0, 0.6));
        for ((x, y), color) in passes.chain([((0.0, 0.0), color)]) {
            let line = self.shape(color, window);
            let height = line.ascent + line.descent;
            // 按大写字母的高度居中：数字也这么高，上下看着才一样宽
            let origin = point(
                center.x - line.width() * 0.5 + px(x),
                center.y + cap * 0.5 - line.ascent + px(y),
            );
            let painted = line.paint(origin, height, TextAlign::Left, None, window, cx);
            if let Err(error) = painted {
                log::error!("画文字失败：{error}");
            }
        }
    }
}

/// 完全落在 `bounds` 里的设备像素组成的矩形。
fn inner_pixels(bounds: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
    // 容差吸收浮点误差，让本来就对齐的边保持原样
    let inward = |v: Pixels| px((f32::from(v) * scale - 0.01).ceil() / scale);
    let outward = |v: Pixels| px((f32::from(v) * scale + 0.01).floor() / scale);
    Bounds::from_corners(
        point(inward(bounds.left()), inward(bounds.top())),
        point(outward(bounds.right()), outward(bounds.bottom())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 对齐的边不被裁掉() {
        let bounds = Bounds::new(point(px(8.0), px(4.0)), size(px(40.0), px(40.0)));
        assert_eq!(inner_pixels(bounds, 1.0), bounds);
        assert_eq!(inner_pixels(bounds, 1.25), bounds);
    }

    #[test]
    fn 不对齐的边向内收() {
        let bounds = Bounds::new(point(px(8.3), px(4.6)), size(px(40.0), px(40.0)));
        let inner = inner_pixels(bounds, 1.0);
        assert_eq!(inner.left(), px(9.0));
        assert_eq!(inner.right(), px(48.0));
        assert_eq!(inner.top(), px(5.0));
        assert_eq!(inner.bottom(), px(44.0));
    }
}
