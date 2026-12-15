//! 从 Shell 取应用图标。

use std::{ffi::c_void, sync::Arc};

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
            HBITMAP, ReleaseDC,
        },
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
            SIIGBF_RESIZETOFIT,
        },
    },
    core::HSTRING,
};

/// 依次尝试各个 Shell 解析名（`shell:AppsFolder\…` 或 exe 路径），取第一个能用的图标。
/// 调用线程必须已初始化 COM。
pub fn load(sources: &[String], px: u32) -> Option<Arc<RenderImage>> {
    sources
        .iter()
        .find_map(|source| match extract_unframed(source, px) {
            Ok(image) => Some(Arc::new(RenderImage::new([Frame::new(image)]))),
            Err(error) => {
                log::debug!("取不到 {source} 的图标：{error}");
                None
            }
        })
}

/// 老程序没有大图标时，Shell 会把小图标居中再画一圈边框。这时改取它真有的尺寸，由 gpui 放大。
fn extract_unframed(source: &str, px: u32) -> windows::core::Result<RgbaImage> {
    const LARGEST_UNFRAMED: u32 = 48;
    let image = extract(source, px)?;
    if px > LARGEST_UNFRAMED && is_framed(&image) {
        return extract(source, LARGEST_UNFRAMED);
    }
    Ok(image)
}

/// 边框宽两像素，与里面的图标隔着空白：最外圈有颜色，往里第三圈全透明。
fn is_framed(image: &RgbaImage) -> bool {
    let ring = |inset: u32| {
        let last = image.width() - 1 - inset;
        (inset..=last)
            .flat_map(move |i| [(i, inset), (i, last), (inset, i), (last, i)])
            .map(|(x, y)| image.get_pixel(x, y).0[3])
    };
    ring(0).any(|alpha| alpha != 0) && ring(2).all(|alpha| alpha == 0)
}

fn extract(source: &str, px: u32) -> windows::core::Result<RgbaImage> {
    // SAFETY: 标准的 COM 调用；GetImage 返回的位图由我们释放
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(source), None)?;
        let size = SIZE {
            cx: px as i32,
            cy: px as i32,
        };
        let bitmap = factory.GetImage(size, SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT)?;
        let image = read(bitmap, px);
        let _ = DeleteObject(bitmap.into());
        image.ok_or_else(windows::core::Error::from_thread)
    }
}

/// 读出 BGRA 像素并去掉预乘：gpui 的图集要直通 alpha。
fn read(bitmap: HBITMAP, px: u32) -> Option<RgbaImage> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: px as i32,
            // 负数表示自上而下
            biHeight: -(px as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (px * px * 4) as usize];
    // SAFETY: pixels 的大小正好是 px 行 × 每行 px 个 32 位像素
    let lines = unsafe {
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            px,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        lines
    };
    if lines as u32 != px {
        return None;
    }
    unpremultiply(&mut pixels);
    RgbaImage::from_raw(px, px, pixels)
}

fn unpremultiply(pixels: &mut [u8]) {
    let (pixels, _) = pixels.as_chunks_mut::<4>();
    // 颜色分量大于 alpha 说明本来就是直通的，再除一次会过曝
    if pixels.iter().any(|[b, g, r, a]| b.max(g).max(r) > a) {
        return;
    }
    for [b, g, r, a] in pixels {
        if *a != 0 && *a != 255 {
            for c in [b, g, r] {
                *c = ((*c as u32 * 255 + *a as u32 / 2) / *a as u32) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 去预乘() {
        let mut pixels = [0, 64, 128, 128, 10, 20, 30, 255, 0, 0, 0, 0];
        unpremultiply(&mut pixels);
        assert_eq!(pixels, [0, 128, 255, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn 识别边框() {
        let solid = image::Rgba([90, 90, 90, 50]);
        let plain = RgbaImage::from_pixel(80, 80, solid);
        assert!(!is_framed(&plain));
        assert!(!is_framed(&RgbaImage::new(80, 80)));
        let framed = RgbaImage::from_fn(80, 80, |x, y| {
            let edge = x.min(y).min(79 - x).min(79 - y);
            if !(2..=20).contains(&edge) {
                solid
            } else {
                image::Rgba([0; 4])
            }
        });
        assert!(is_framed(&framed));
    }

    #[test]
    fn 已是直通的不动() {
        let mut pixels = [200, 100, 50, 128];
        unpremultiply(&mut pixels);
        assert_eq!(pixels, [200, 100, 50, 128]);
    }
}
