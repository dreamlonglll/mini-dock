//! 自己画的图标：开始徽标、展开箭头、播放按钮，以及网络、音量、电量。

use gpui::{
    App, Hsla, LineCap, LineJoin, PathBuilder, PathStyle, Pixels, Point, SharedString,
    StrokeOptions, TransformationMatrix, Window, hsla, linear_color_stop, linear_gradient, point,
    px,
};

use super::paint::{Palette, square};
use crate::win::{
    media::Control,
    system::{Battery, Network, Volume},
};

/// 四格徽标，`side` 是它所在的图标格子的边长。
pub fn logo(center: Point<Pixels>, side: f32, palette: Palette, window: &mut Window) {
    // 别的图标四周多少留着点空，实心方块画满了会显得比它们大
    let (near, far) = (side * 0.026, side * 0.39);
    let mut path = PathBuilder::fill();
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        let corners = [(near, near), (far, near), (far, far), (near, far)];
        let corners = corners.map(|(dx, dy)| center + point(px(x * dx), px(y * dy)));
        path.add_polygon(&corners, true);
    }
    // 四格合起来是一整块渐变，左上亮、右下深。浅色界面压深一些，衬在白色上才看得清
    let (light, deep) = if palette.dark {
        (hsla(0.556, 1.0, 0.72, 1.0), hsla(0.581, 0.92, 0.5, 1.0))
    } else {
        (hsla(0.564, 0.95, 0.54, 1.0), hsla(0.589, 0.95, 0.4, 1.0))
    };
    let color = linear_gradient(
        135.0,
        linear_color_stop(light, 0.0),
        linear_color_stop(deep, 1.0),
    );
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("画开始徽标失败：{error}"),
    }
}

/// 展开箭头：收起时朝右，图标会从那边出来；展开后朝左，途中像书页一样折过去。
pub fn chevron(
    center: Point<Pixels>,
    unit: f32,
    open: f32,
    alpha: f32,
    palette: Palette,
    window: &mut Window,
) {
    let tip = 2.4 * (1.0 - open * 2.0);
    let at = |x: f32, y: f32| center + point(px(x * unit), px(y * unit));
    for (width, color) in [(3.6, palette.halo), (1.5, palette.ink.opacity(0.85))] {
        let style = PathStyle::Stroke(StrokeOptions {
            line_width: width * unit,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..StrokeOptions::default()
        });
        let mut path = PathBuilder::default().with_style(style);
        path.move_to(at(-tip, -4.6));
        path.line_to(at(tip, 0.0));
        path.line_to(at(-tip, 4.6));
        match path.build() {
            Ok(path) => window.paint_path(path, color.opacity(alpha)),
            Err(error) => log::error!("画展开箭头失败：{error}"),
        }
    }
}

/// 关闭按钮上的叉，`reach` 是从中心到四个角的横向距离。
pub fn cross(center: Point<Pixels>, reach: f32, color: Hsla, window: &mut Window) {
    let style = PathStyle::Stroke(StrokeOptions {
        line_width: reach * 0.26,
        line_cap: LineCap::Round,
        ..StrokeOptions::default()
    });
    let mut path = PathBuilder::default().with_style(style);
    for (x, y) in [(reach, reach), (reach, -reach)] {
        path.move_to(center - point(px(x), px(y)));
        path.line_to(center + point(px(x), px(y)));
    }
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("画关闭按钮失败：{error}"),
    }
}

/// 上一首、播放或暂停、下一首，约占边长 10 个 `unit` 的方格。
pub fn playback(
    center: Point<Pixels>,
    unit: f32,
    control: Control,
    playing: bool,
    color: Hsla,
    window: &mut Window,
) {
    let bar = |left: f32, right: f32| vec![(left, -4.8), (right, -4.8), (right, 4.8), (left, 4.8)];
    // 三角的重心偏左，往右挪一点看着才居中
    let shapes = match control {
        Control::Toggle if playing => vec![bar(-4.2, -1.4), bar(1.4, 4.2)],
        Control::Toggle => vec![vec![(-3.4, -5.2), (5.2, 0.0), (-3.4, 5.2)]],
        Control::Previous | Control::Next => {
            vec![vec![(-5.0, -4.8), (2.8, 0.0), (-5.0, 4.8)], bar(3.2, 5.0)]
        }
    };
    let side = if control == Control::Previous {
        -1.0
    } else {
        1.0
    };
    let mut path = PathBuilder::fill();
    for shape in shapes {
        let corners = shape.iter();
        let corners = corners.map(|(x, y)| center + point(px(x * side * unit), px(y * unit)));
        path.add_polygon(&corners.collect::<Vec<_>>(), true);
    }
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("画播放按钮失败：{error}"),
    }
}

/// 按信号强弱从里到外点亮，没亮的淡淡地留着，图标的轮廓始终一样。
pub fn network(network: Network) -> String {
    let wifi = |lit: u8| {
        let arcs = [
            "M5.67 10.07a3.3 3.3 0 0 1 4.66 0",
            "M3.33 7.73a6.6 6.6 0 0 1 9.34 0",
            "M1 5.4a9.9 9.9 0 0 1 14 0",
        ];
        let arcs = arcs
            .iter()
            .zip(1..)
            .map(|(arc, index)| path(arc, index <= lit));
        arcs.collect::<String>() + r#"<circle cx="8" cy="12.6" r=".5" fill="black"/>"#
    };
    match network {
        Network::Wifi(level) => wifi(level),
        Network::Offline => wifi(0) + &path("M2.5 2.5l11 11", true),
        Network::Wired => {
            path(
                "M2.5 2.8h11a1.3 1.3 0 0 1 1.3 1.3v5.6a1.3 1.3 0 0 1-1.3 1.3h-1.3l-1.9 1.9H5.7L3.8 11H2.5a1.3 1.3 0 0 1-1.3-1.3V4.1a1.3 1.3 0 0 1 1.3-1.3z",
                true,
            ) + &path("M5 5.6v1.6M8 5.6v1.6M11 5.6v1.6", true)
        }
    }
}

pub fn volume(volume: Volume) -> String {
    let body = path("M1.2 6.1v3.8h2.3l3.7 3.1V3L3.5 6.1z", true);
    if volume.muted {
        return body + &path("M10.3 6l4 4M14.3 6l-4 4", true);
    }
    body + &path("M9.9 6a2.9 2.9 0 0 1 0 4", volume.percent > 0)
        + &path("M12 3.9a5.9 5.9 0 0 1 0 8.2", volume.percent > 50)
}

pub fn battery(battery: Battery) -> String {
    let level = 9.4 * f32::from(battery.percent.min(100)) / 100.0;
    // 接着电源时把电量压淡，上面的闪电才看得清
    let opacity = if battery.plugged { 0.4 } else { 1.0 };
    let mut body = path("M15.3 7v2", true);
    body += r#"<rect x=".8" y="4.1" width="12.4" height="7.8" rx="2.2"/>"#;
    body += &format!(
        r#"<rect x="2.3" y="5.6" width="{level:.1}" height="4.8" rx="1" fill="black" fill-opacity="{opacity}" stroke="none"/>"#
    );
    if battery.plugged {
        body += &path("M8.2 3.2L5.2 8.4h3.6l-3 4.4", true);
    }
    body
}

/// 一笔线条。不亮的画得很淡。
fn path(data: &str, lit: bool) -> String {
    let opacity = if lit { 1.0 } else { 0.3 };
    format!(r#"<path d="{data}" stroke-opacity="{opacity}"/>"#)
}

/// 把上面几个函数给出的线条画在边长 16 个 `unit` 的方格里，四周带一圈反色的描边。
pub fn draw(
    body: &str,
    center: Point<Pixels>,
    unit: f32,
    palette: Palette,
    window: &mut Window,
    cx: &App,
) {
    let bounds = square(center, 16.0 * unit);
    let passes = [
        (5.4, palette.halo.opacity(0.6)),
        (3.4, palette.halo),
        (1.35, palette.ink.opacity(0.9)),
    ];
    for (width, color) in passes {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="black" stroke-width="{width}" stroke-linecap="round" stroke-linejoin="round">{body}</svg>"#
        );
        // 栅格化的结果按名字缓存，内容本身就是最可靠的名字
        let name = SharedString::from(svg.clone());
        let unit = TransformationMatrix::unit();
        let painted = window.paint_svg(bounds, name, Some(svg.as_bytes()), unit, color, cx);
        if let Err(error) = painted {
            log::error!("画状态图标失败：{error}");
        }
    }
}
