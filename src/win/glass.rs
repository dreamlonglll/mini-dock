//! dock 底板的玻璃材质，用系统合成器（Windows.UI.Composition）画在一个普通窗口上。
//!
//! 系统自带的亚克力染色重、饱和度低，圆角固定 8 像素。这里自己搭：取窗口背后的画面，加大模糊，
//! 提高饱和度后薄薄染一层色，裁成大圆角，再描一圈上亮下暗的高光。全程在 DWM 里合成，不占 UI 线程。

use std::cell::{Cell, OnceCell};

use windows::{
    Foundation::{IPropertyValue, PropertyValue},
    Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
    },
    System::DispatcherQueueController,
    UI::{
        Color,
        Composition::{
            CompositionEffectSourceParameter, CompositionRoundedRectangleGeometry, Compositor,
            ContainerVisual, Desktop::DesktopWindowTarget, RectangleClip, ShapeVisual,
            SpriteVisual,
        },
        ViewManagement::UISettings,
    },
    Win32::{
        Foundation::{E_BOUNDS, E_NOTIMPL, HWND},
        Graphics::Direct2D::{CLSID_D2D1ColorMatrix, CLSID_D2D1GaussianBlur},
        System::WinRT::{
            Composition::ICompositorDesktopInterop,
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
            Graphics::Direct2D::{
                GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop,
                IGraphicsEffectD2D1Interop_Impl,
            },
        },
    },
    core::{GUID, HSTRING, Interface as _, PCWSTR, Result, h},
};
use windows_core::implement;
use windows_numerics::Vector2;

use crate::config::Backdrop;

/// 一种明暗下的玻璃配方。颜色分量都是 0~1。
struct Recipe {
    /// 背景的饱和度倍数，鲜艳的底色透上来才像玻璃
    saturation: f32,
    /// 染色的灰度和占比
    tint: f32,
    tint_amount: f32,
    /// 最外圈的暗线，在浅色背景上也能看出边界
    outline: f32,
    /// 内侧高光在上沿和下沿的不透明度
    highlight: (f32, f32),
    /// 纯色模式的灰度
    solid: f32,
}

const LIGHT: Recipe = Recipe {
    saturation: 1.8,
    tint: 1.0,
    tint_amount: 0.32,
    outline: 0.14,
    highlight: (0.75, 0.25),
    solid: 0.95,
};
const DARK: Recipe = Recipe {
    saturation: 1.7,
    tint: 0.08,
    tint_amount: 0.42,
    outline: 0.45,
    highlight: (0.32, 0.08),
    solid: 0.17,
};

/// 在系统取来的背景（本身已模糊过）上再加的模糊半径，逻辑像素
const BLUR: f32 = 14.0;

pub struct Glass {
    compositor: Compositor,
    target: DesktopWindowTarget,
    fill: SpriteVisual,
    clip: RectangleClip,
    edges: ShapeVisual,
    outline: CompositionRoundedRectangleGeometry,
    highlight: CompositionRoundedRectangleGeometry,
    scale: f32,
    size: Cell<Option<(i32, i32, i32)>>,
}

impl Glass {
    /// `window` 必须带 `WS_EX_NOREDIRECTIONBITMAP`，并开启 `DWMWA_USE_HOSTBACKDROPBRUSH`。
    pub fn new(window: HWND, scale: f32) -> Result<Self> {
        let compositor = compositor()?;
        let interop: ICompositorDesktopInterop = compositor.cast()?;
        // SAFETY: window 是本线程的窗口，Glass 先于它释放
        let target = unsafe { interop.CreateDesktopWindowTarget(window, false) }?;

        let root: ContainerVisual = compositor.CreateContainerVisual()?;
        let fill = compositor.CreateSpriteVisual()?;
        let edges = compositor.CreateShapeVisual()?;
        let whole = Vector2 { X: 1.0, Y: 1.0 };
        root.SetRelativeSizeAdjustment(whole)?;
        fill.SetRelativeSizeAdjustment(whole)?;
        edges.SetRelativeSizeAdjustment(whole)?;
        let clip = compositor.CreateRectangleClip()?;
        root.SetClip(&clip)?;
        let children = root.Children()?;
        children.InsertAtTop(&fill)?;
        children.InsertAtTop(&edges)?;
        target.SetRoot(&root)?;

        Ok(Self {
            outline: compositor.CreateRoundedRectangleGeometry()?,
            highlight: compositor.CreateRoundedRectangleGeometry()?,
            compositor,
            target,
            fill,
            clip,
            edges,
            scale,
            size: Cell::new(None),
        })
    }

    pub fn set_theme(&self, backdrop: Backdrop, dark: bool) -> Result<()> {
        let recipe = if dark { &DARK } else { &LIGHT };
        // 系统关掉“透明效果”（包括省电模式）后取不到窗口背后的画面
        let glass = backdrop == Backdrop::Acrylic && UISettings::new()?.AdvancedEffectsEnabled()?;
        if glass {
            let source = CompositionEffectSourceParameter::Create(h!("backdrop"))?;
            let effect = color_effect(recipe, &blur_effect(BLUR * self.scale, &source.cast()?)?)?;
            let brush = self
                .compositor
                .CreateEffectFactory(&effect)?
                .CreateBrush()?;
            brush
                .SetSourceParameter(h!("backdrop"), &self.compositor.CreateHostBackdropBrush()?)?;
            self.fill.SetBrush(&brush)?;
        } else {
            let color = gray(recipe.solid, 1.0);
            self.fill
                .SetBrush(&self.compositor.CreateColorBrushWithColor(color)?)?;
        }

        let shapes = self.edges.Shapes()?;
        shapes.Clear()?;
        let outline = self
            .compositor
            .CreateSpriteShapeWithGeometry(&self.outline)?;
        let ink = self
            .compositor
            .CreateColorBrushWithColor(gray(0.0, recipe.outline))?;
        outline.SetStrokeBrush(&ink)?;
        outline.SetStrokeThickness(self.hairline())?;
        shapes.Append(&outline)?;

        let highlight = self
            .compositor
            .CreateSpriteShapeWithGeometry(&self.highlight)?;
        let gradient = self.compositor.CreateLinearGradientBrush()?;
        gradient.SetEndPoint(Vector2 { X: 0.0, Y: 1.0 })?;
        let stops = gradient.ColorStops()?;
        for (offset, alpha) in [(0.0, recipe.highlight.0), (1.0, recipe.highlight.1)] {
            let color = gray(1.0, alpha);
            stops.Append(
                &self
                    .compositor
                    .CreateColorGradientStopWithOffsetAndColor(offset, color)?,
            )?;
        }
        highlight.SetStrokeBrush(&gradient)?;
        highlight.SetStrokeThickness(self.hairline())?;
        shapes.Append(&highlight)?;
        Ok(())
    }

    /// 跟随窗口大小，单位是物理像素。
    pub fn resize(&self, width: i32, height: i32, radius: i32) -> Result<()> {
        let size = Some((width, height, radius));
        if self.size.replace(size) == size {
            return Ok(());
        }
        let (width, height, radius) = (width as f32, height as f32, radius as f32);
        let corner = square(radius);
        self.clip.SetRight(width)?;
        self.clip.SetBottom(height)?;
        self.clip.SetTopLeftRadius(corner)?;
        self.clip.SetTopRightRadius(corner)?;
        self.clip.SetBottomLeftRadius(corner)?;
        self.clip.SetBottomRightRadius(corner)?;
        // 描边以几何线为中心，内缩半个线宽才会正好落在像素上
        for (geometry, inset) in [(&self.outline, 0.5), (&self.highlight, 1.5)] {
            let inset = inset * self.hairline();
            geometry.SetOffset(square(inset))?;
            geometry.SetSize(Vector2 {
                X: (width - inset * 2.0).max(0.0),
                Y: (height - inset * 2.0).max(0.0),
            })?;
            geometry.SetCornerRadius(square((radius - inset).max(0.0)))?;
        }
        Ok(())
    }

    fn hairline(&self) -> f32 {
        self.scale.floor().max(1.0)
    }
}

impl Drop for Glass {
    fn drop(&mut self) {
        if let Err(error) = self.target.Close() {
            log::warn!("释放玻璃底板失败：{error}");
        }
    }
}

/// 本线程共用的合成器。它要求线程上有 DispatcherQueue，gpui 没建，这里补上。
fn compositor() -> Result<Compositor> {
    thread_local! {
        static SHARED: OnceCell<(Compositor, DispatcherQueueController)> =
            const { OnceCell::new() };
    }
    SHARED.with(|shared| {
        if let Some((compositor, _)) = shared.get() {
            return Ok(compositor.clone());
        }
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        // SAFETY: options 已填好；本线程的消息循环由 gpui 运行
        let queue = unsafe { CreateDispatcherQueueController(options) }?;
        let compositor = Compositor::new()?;
        let _ = shared.set((compositor.clone(), queue));
        Ok(compositor)
    })
}

/// 一个内置的 Direct2D 效果。系统只认 COM 接口，所以要包一层。
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct Effect {
    id: GUID,
    /// 顺序与 Direct2D 文档里的属性编号一致
    properties: Vec<IPropertyValue>,
    source: IGraphicsEffectSource,
}

impl IGraphicsEffectSource_Impl for Effect_Impl {}

impl IGraphicsEffect_Impl for Effect_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(HSTRING::new())
    }

    fn SetName(&self, _: &HSTRING) -> Result<()> {
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for Effect_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(self.id)
    }

    /// 只有要按名字做属性动画时才用得到。
    fn GetNamedPropertyMapping(
        &self,
        _: &PCWSTR,
        _: *mut u32,
        _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(self.properties.len() as u32)
    }

    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        let property = self.properties.get(index as usize);
        property.cloned().ok_or_else(|| E_BOUNDS.into())
    }

    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(E_BOUNDS.into())
        }
    }

    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

fn blur_effect(radius: f32, source: &IGraphicsEffectSource) -> Result<IGraphicsEffect> {
    const BALANCED: u32 = 1;
    // 边缘按最外圈像素延伸，否则靠边会发暗
    const HARD_BORDER: u32 = 1;
    let effect = Effect {
        id: CLSID_D2D1GaussianBlur,
        properties: vec![
            PropertyValue::CreateSingle(radius)?.cast()?,
            PropertyValue::CreateUInt32(BALANCED)?.cast()?,
            PropertyValue::CreateUInt32(HARD_BORDER)?.cast()?,
        ],
        source: source.clone(),
    };
    Ok(effect.into())
}

fn color_effect(recipe: &Recipe, source: &IGraphicsEffect) -> Result<IGraphicsEffect> {
    const PREMULTIPLIED: u32 = 1;
    let effect = Effect {
        id: CLSID_D2D1ColorMatrix,
        properties: vec![
            PropertyValue::CreateSingleArray(&color_matrix(recipe))?.cast()?,
            PropertyValue::CreateUInt32(PREMULTIPLIED)?.cast()?,
            // 提高饱和度后会超出 0~1
            PropertyValue::CreateBoolean(true)?.cast()?,
        ],
        source: source.cast()?,
    };
    Ok(effect.into())
}

/// 先调饱和度，再按比例混入染色，合成一个 5×4 矩阵。行是输入 R、G、B、A、1，列是输出 R、G、B、A；
/// 输出固定为不透明。
fn color_matrix(recipe: &Recipe) -> [f32; 20] {
    const LUMINANCE: [f32; 3] = [0.2126, 0.7152, 0.0722];
    let keep = 1.0 - recipe.tint_amount;
    let mut matrix = [0.0; 20];
    for (input, weight) in LUMINANCE.into_iter().enumerate() {
        for output in 0..3 {
            let own = if input == output {
                recipe.saturation
            } else {
                0.0
            };
            matrix[input * 4 + output] = keep * (weight * (1.0 - recipe.saturation) + own);
        }
    }
    matrix[16..19].fill(recipe.tint * recipe.tint_amount);
    matrix[19] = 1.0;
    matrix
}

fn gray(level: f32, alpha: f32) -> Color {
    let byte = |v: f32| (v * 255.0).round() as u8;
    Color {
        A: byte(alpha),
        R: byte(level),
        G: byte(level),
        B: byte(level),
    }
}

fn square(value: f32) -> Vector2 {
    Vector2 { X: value, Y: value }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(recipe: &Recipe, rgb: [f32; 3]) -> [f32; 4] {
        let input = [rgb[0], rgb[1], rgb[2], 1.0, 1.0];
        let matrix = color_matrix(recipe);
        std::array::from_fn(|out| (0..5).map(|i| input[i] * matrix[i * 4 + out]).sum())
    }

    #[test]
    fn 灰色只受染色影响() {
        for recipe in [&LIGHT, &DARK] {
            let [r, g, b, a] = apply(recipe, [0.5; 3]);
            let expected = 0.5 * (1.0 - recipe.tint_amount) + recipe.tint * recipe.tint_amount;
            assert!((r - expected).abs() < 1e-5 && (g - r).abs() < 1e-5 && (b - r).abs() < 1e-5);
            assert_eq!(a, 1.0);
        }
    }

    #[test]
    fn 彩色更鲜艳() {
        let [r, _, b, _] = apply(&LIGHT, [0.6, 0.4, 0.3]);
        // 染色会按比例压低反差，除回去之后应当大于原来的 0.3
        assert!((r - b) / (1.0 - LIGHT.tint_amount) > 0.3 * 1.5);
    }
}
