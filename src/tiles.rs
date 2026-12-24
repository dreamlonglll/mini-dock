//! 把各个插件的格子画成一长条，贴在任务栏上面。
//!
//! 单位是逻辑像素，画的时候整体放大。每格的宽度按插件声明的最宽文字留好，数字怎么变都不晃。

use windows::{
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::Composition::{
        CompositionDrawingSurface, CompositionGraphicsDevice, Compositor, InsetClip, SpriteVisual,
    },
    Win32::{
        Foundation::{HMODULE, POINT},
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::*,
            DirectWrite::*,
            Dxgi::IDXGIDevice,
        },
        System::WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorInterop},
    },
    core::{Interface as _, Result, w},
};
use windows_numerics::{Matrix3x2, Vector2, Vector3};

use crate::plugins::{SAMPLES, Shown};

/// 两头留白
const PAD: f32 = 12.0;
/// 格子之间
const GAP: f32 = 16.0;
const CHART: (f32, f32) = (30.0, 22.0);
/// 曲线离底板边缘
const INNER: f32 = 3.0;
/// 曲线和文字之间
const NEAR: f32 = 7.0;

/// 一条画好的格子。
pub struct Strip {
    pub sprite: SpriteVisual,
    clip: InsetClip,
    surface: CompositionDrawingSurface,
    pub size: (f32, f32),
}

impl Strip {
    /// 放到 `left` 和 `right` 正中。空间不够宽时两头裁掉，同时变淡，跟着小岛一起展开和收拢。
    pub fn place(&self, left: f32, right: f32, top: f32) -> Result<()> {
        let (width, room) = (self.size.0, (right - left).max(0.0));
        let hidden = ((width - room) * 0.5).max(0.0);
        self.clip.SetLeftInset(hidden)?;
        self.clip.SetRightInset(hidden)?;
        self.sprite.SetOpacity((room / width).min(1.0).powi(2))?;
        self.sprite.SetOffset(Vector3 {
            X: ((left + right - width) * 0.5).round(),
            Y: top,
            Z: 0.0,
        })
    }
}

pub struct Painter {
    graphics: CompositionGraphicsDevice,
    writer: IDWriteFactory,
    caption: IDWriteTextFormat,
    value: IDWriteTextFormat,
    pair: IDWriteTextFormat,
}

impl Painter {
    pub fn new(compositor: &Compositor) -> Result<Self> {
        // SAFETY: 参数都有效，输出都检查过
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut create = |kind| {
                let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
                let (none, version) = (HMODULE::default(), D3D11_SDK_VERSION);
                let out = Some(&raw mut device);
                D3D11CreateDevice(None, kind, none, flags, None, version, out, None, None)
            };
            create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
            let device: IDXGIDevice = device.expect("创建成功就有").cast()?;
            let device = D2D1CreateDevice(&device, None)?;
            let interop: ICompositorInterop = compositor.cast()?;
            let writer: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = |size: f32, weight| {
                let format = writer.CreateTextFormat(
                    w!("Segoe UI Variable Text"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("zh-cn"),
                )?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                // 中英文字体的行高不同，写死了才能对齐：基线就在往下 size 的地方
                let method = DWRITE_LINE_SPACING_METHOD_UNIFORM;
                format.SetLineSpacing(method, size * 1.3, size)?;
                Ok::<_, windows::core::Error>(format)
            };
            Ok(Self {
                graphics: interop.CreateGraphicsDevice(&device)?,
                caption: format(10.0, DWRITE_FONT_WEIGHT_NORMAL)?,
                value: format(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?,
                pair: format(11.0, DWRITE_FONT_WEIGHT_NORMAL)?,
                writer,
            })
        }
    }

    /// 这些格子一共要多宽（物理像素），一格都没有时为 0。
    pub fn measure(&self, tiles: &[Shown], scale: f32) -> Result<f32> {
        let mut width = PAD * 2.0 + GAP * tiles.len().saturating_sub(1) as f32;
        for shown in tiles {
            width += chart(shown) + self.text_width(shown)?;
        }
        Ok(if tiles.is_empty() {
            0.0
        } else {
            (width * scale).ceil()
        })
    }

    fn text_width(&self, shown: &Shown) -> Result<f32> {
        let widest = if shown.widest.is_empty() {
            "100%"
        } else {
            &shown.widest
        };
        let width = |text: &str, format: &IDWriteTextFormat| {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: 只写入 metrics
            unsafe { self.layout(text, format)?.GetMetrics(&mut metrics)? };
            Ok::<_, windows::core::Error>(metrics.width)
        };
        let text = if shown.tile.pair {
            width(widest, &self.pair)?
        } else {
            width(widest, &self.value)?.max(width(&shown.tile.top, &self.caption)?)
        };
        Ok(text.ceil())
    }

    fn layout(&self, text: &str, format: &IDWriteTextFormat) -> Result<IDWriteTextLayout> {
        let text: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: 文字会被复制
        unsafe { self.writer.CreateTextLayout(&text, format, 1000.0, 100.0) }
    }

    /// `size` 是物理像素。
    pub fn strip(&self, compositor: &Compositor, size: (f32, f32)) -> Result<Strip> {
        let surface = self.graphics.CreateDrawingSurface(
            windows::Foundation::Size {
                Width: size.0,
                Height: size.1,
            },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        let (sprite, clip) = (
            compositor.CreateSpriteVisual()?,
            compositor.CreateInsetClip()?,
        );
        sprite.SetSize(Vector2 {
            X: size.0,
            Y: size.1,
        })?;
        sprite.SetBrush(&compositor.CreateSurfaceBrushWithSurface(&surface)?)?;
        sprite.SetClip(&clip)?;
        Ok(Strip {
            sprite,
            clip,
            surface,
            size,
        })
    }

    pub fn paint(&self, strip: &Strip, tiles: &[Shown], scale: f32, dark: bool) -> Result<()> {
        let interop: ICompositionDrawingSurfaceInterop = strip.surface.cast()?;
        // SAFETY: BeginDraw 和 EndDraw 成对；画布只在两者之间用
        unsafe {
            let mut corner = POINT::default();
            let canvas: ID2D1DeviceContext = interop.BeginDraw(None, &mut corner)?;
            canvas.SetDpi(96.0, 96.0);
            canvas.SetTransform(&Matrix3x2 {
                M11: scale,
                M12: 0.0,
                M21: 0.0,
                M22: scale,
                M31: corner.x as f32,
                M32: corner.y as f32,
            });
            canvas.Clear(Some(&D2D1_COLOR_F::default()));
            canvas.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let middle = strip.size.1 / scale * 0.5;
            let done = self.tiles(&canvas, tiles, middle, dark);
            interop.EndDraw()?;
            done
        }
    }

    fn tiles(
        &self,
        canvas: &ID2D1DeviceContext,
        tiles: &[Shown],
        middle: f32,
        dark: bool,
    ) -> Result<()> {
        let tone = if dark { 0xFFFFFF } else { 0x000000 };
        // SAFETY: 都是本次创建的对象
        unsafe {
            let brush = |rgb, alpha| canvas.CreateSolidColorBrush(&color(rgb, alpha), None);
            let (strong, soft) = (brush(tone, 0.9)?, brush(tone, 0.62)?);
            let write = |text: &str, format: &IDWriteTextFormat, x, baseline: f32, brush| {
                let layout = self.layout(text, format)?;
                let at = Vector2 {
                    X: x,
                    Y: middle + baseline - format.GetFontSize(),
                };
                canvas.DrawTextLayout(
                    at,
                    &layout,
                    brush as &ID2D1SolidColorBrush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                Ok::<_, windows::core::Error>(())
            };
            let mut x = PAD;
            for shown in tiles {
                let (tile, width) = (&shown.tile, chart(shown) + self.text_width(shown)?);
                if tile.level.is_some() {
                    let rgb = parse(&shown.color);
                    let (back, line) = (brush(rgb, 0.16)?, brush(rgb, 1.0)?);
                    let (left, top) = (x, middle - CHART.1 * 0.5);
                    let plate = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left,
                            top,
                            right: left + CHART.0,
                            bottom: top + CHART.1,
                        },
                        radiusX: 5.0,
                        radiusY: 5.0,
                    };
                    canvas.FillRoundedRectangle(&plate, &back);
                    if let Some((area, curve)) = curve(canvas, &shown.history, left, top)? {
                        canvas.FillGeometry(&area, &brush(rgb, 0.3)?, None);
                        canvas.DrawGeometry(&curve, &line, 1.3, None);
                    }
                }
                let at = x + chart(shown);
                // 字太长也不能写到隔壁去
                let own = D2D_RECT_F {
                    left: at,
                    top: 0.0,
                    right: x + width + GAP * 0.5,
                    bottom: middle * 2.0,
                };
                canvas.PushAxisAlignedClip(&own, D2D1_ANTIALIAS_MODE_ALIASED);
                let done = if tile.pair {
                    write(&tile.top, &self.pair, at, -3.5, &strong)
                        .and_then(|()| write(&tile.bottom, &self.pair, at, 11.0, &strong))
                } else {
                    write(&tile.top, &self.caption, at, -4.0, &soft)
                        .and_then(|()| write(&tile.bottom, &self.value, at, 11.0, &strong))
                };
                canvas.PopAxisAlignedClip();
                done?;
                x += width + GAP;
            }
        }
        Ok(())
    }
}

/// 曲线连同右边的间隔占多宽，没有曲线时为 0。
fn chart(shown: &Shown) -> f32 {
    let has = shown.tile.level.is_some();
    if has { CHART.0 + NEAR } else { 0.0 }
}

/// 曲线下面的一片，和曲线本身。最新的在最右边，攒够两个点才画。
fn curve(
    canvas: &ID2D1DeviceContext,
    history: &[f32],
    left: f32,
    top: f32,
) -> Result<Option<(ID2D1PathGeometry, ID2D1PathGeometry)>> {
    if history.len() < 2 {
        return Ok(None);
    }
    let (right, bottom) = (left + CHART.0 - INNER, top + CHART.1 - INNER);
    let step = (CHART.0 - INNER * 2.0) / (SAMPLES - 1) as f32;
    let points = history
        .iter()
        .rev()
        .enumerate()
        .map(|(index, level)| Vector2 {
            X: right - index as f32 * step,
            Y: bottom - level * (CHART.1 - INNER * 2.0),
        });
    let points: Vec<Vector2> = points.collect();
    let oldest = points[points.len() - 1].X;
    let floor = [oldest, right].map(|x| Vector2 { X: x, Y: bottom });
    // SAFETY: 每条路径只打开一次，画完就关
    unsafe {
        let factory = canvas.GetFactory()?;
        let path = |points: &[Vector2], end| {
            let path = factory.CreatePathGeometry()?;
            let sink = path.Open()?;
            sink.BeginFigure(points[0], D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&points[1..]);
            sink.EndFigure(end);
            sink.Close()?;
            Ok::<_, windows::core::Error>(path)
        };
        let area = path(&[&points[..], &floor].concat(), D2D1_FIGURE_END_CLOSED)?;
        Ok(Some((area, path(&points, D2D1_FIGURE_END_OPEN)?)))
    }
}

/// `#RRGGBB`，写错了用灰色。
fn parse(text: &str) -> u32 {
    let digits = text.strip_prefix('#').filter(|digits| digits.len() == 6);
    digits
        .and_then(|digits| u32::from_str_radix(digits, 16).ok())
        .unwrap_or(0x808080)
}

fn color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    let part = |shift: u32| (rgb >> shift & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F {
        r: part(16),
        g: part(8),
        b: part(0),
        a: alpha,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 颜色写错用灰色() {
        assert_eq!(parse("#3B82F6"), 0x3B82F6);
        for odd in ["", "3B82F6", "#FFF", "#GGGGGG", "#红红"] {
            assert_eq!(parse(odd), 0x808080, "{odd}");
        }
    }
}
