//! 取图标：应用的从 Shell 拿，托盘图标和角标从别的程序给的句柄转。

use std::{ffi::c_void, sync::Arc};

use gpui::RenderImage;
use image::{
    Frame, RgbaImage,
    imageops::{self, FilterType},
};
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
            GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
        },
        UI::{
            Shell::{
                IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
                SIIGBF_RESIZETOFIT,
            },
            WindowsAndMessaging::{GetIconInfo, GetSystemMetrics, HICON, ICONINFO, SM_CXSMICON},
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
        let pixels = read(bitmap, px, px);
        let _ = DeleteObject(bitmap.into());
        let mut pixels = pixels.ok_or_else(windows::core::Error::from_thread)?;
        // gpui 的图集要直通 alpha
        unpremultiply(&mut pixels);
        Ok(RgbaImage::from_raw(px, px, pixels).expect("像素数和尺寸一致"))
    }
}

/// 把别的程序给的图标句柄转成图。对方随时可能销毁它，要当场转完。
pub fn from_handle(icon: HICON) -> Option<RgbaImage> {
    let mut info = ICONINFO::default();
    // SAFETY: 句柄无效时返回错误；两张位图是给我们的副本，用完释放
    let (image, limit) = unsafe {
        GetIconInfo(icon, &mut info).ok()?;
        let image = read_icon(&info);
        let _ = DeleteObject(info.hbmMask.into());
        let _ = DeleteObject(info.hbmColor.into());
        (image?, GetSystemMetrics(SM_CXSMICON) * 2)
    };
    Some(shrink(image, limit as u32))
}

fn read_icon(icon: &ICONINFO) -> Option<RgbaImage> {
    /// 再大就不是正经图标了
    const LARGEST: u32 = 1024;
    let mut mask = BITMAP::default();
    // SAFETY: 写入的是一个 BITMAP；失败时尺寸留在 0，下面会挡住
    unsafe {
        GetObjectW(
            icon.hbmMask.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut mask).cast()),
        )
    };
    // 黑白图标没有颜色位图，掩码有两倍高，下半截才是颜色
    let monochrome = icon.hbmColor.is_invalid();
    let width = u32::try_from(mask.bmWidth).ok()?;
    let height = u32::try_from(mask.bmHeight).ok()? / if monochrome { 2 } else { 1 };
    if !(1..=LARGEST).contains(&width) || !(1..=LARGEST).contains(&height) {
        return None;
    }
    let (mask, mut color) = if monochrome {
        let mut both = read(icon.hbmMask, width, height * 2)?;
        let color = both.split_off(both.len() / 2);
        (both, color)
    } else {
        let mask = read(icon.hbmMask, width, height)?;
        (mask, read(icon.hbmColor, width, height)?)
    };
    apply_mask(&mut color, &mask);
    RgbaImage::from_raw(width, height, color)
}

/// 老图标没有 alpha，由掩码决定哪里透明：白的透明，黑的不透明。有 alpha 的图标以 alpha 为准。
fn apply_mask(color: &mut [u8], mask: &[u8]) {
    let (pixels, _) = color.as_chunks_mut::<4>();
    let (mask, _) = mask.as_chunks::<4>();
    if pixels.iter().all(|[.., alpha]| *alpha == 0) {
        for ([.., alpha], [masked, ..]) in pixels.iter_mut().zip(mask) {
            *alpha = 255 - masked;
        }
    }
}

/// 有的程序拿整张大图当托盘图标，界面上却只有十几二十个点大，一次缩小太多会起毛刺，先缩到差不多大。
fn shrink(mut image: RgbaImage, limit: u32) -> RgbaImage {
    let (width, height) = image.dimensions();
    let largest = width.max(height);
    if largest <= limit {
        return image;
    }
    // 预乘之后再混合，透明处的颜色才不会渗到边上
    for [b, g, r, a] in image.as_chunks_mut::<4>().0 {
        for c in [b, g, r] {
            *c = ((*c as u32 * *a as u32 + 127) / 255) as u8;
        }
    }
    let scaled = |size: u32| (size * limit / largest).max(1);
    let mut small = imageops::resize(&image, scaled(width), scaled(height), FilterType::Triangle);
    unpremultiply(&mut small);
    small
}

/// 读出自上而下的 32 位 BGRA 像素。
fn read(bitmap: HBITMAP, width: u32, height: u32) -> Option<Vec<u8>> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // 负数表示自上而下
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    // SAFETY: pixels 的大小正好是 height 行 × 每行 width 个 32 位像素
    let lines = unsafe {
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            height,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        lines
    };
    (lines as u32 == height).then_some(pixels)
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

    const WHITE: [u8; 4] = [255, 255, 255, 0];
    const BLACK: [u8; 4] = [0, 0, 0, 0];

    #[test]
    fn 没有透明度的图标看掩码() {
        let mut color = [[10, 20, 30, 0], [40, 50, 60, 0]].concat();
        apply_mask(&mut color, &[BLACK, WHITE].concat());
        assert_eq!(color, [10, 20, 30, 255, 40, 50, 60, 0]);
    }

    #[test]
    fn 有透明度的图标不看掩码() {
        let mut color = [[10, 20, 30, 0], [40, 50, 60, 7]].concat();
        apply_mask(&mut color, &[BLACK, WHITE].concat());
        assert_eq!(color, [10, 20, 30, 0, 40, 50, 60, 7]);
    }

    #[test]
    fn 大图缩小后颜色不串() {
        // 左半边是半透明的红，右半边全透明但底色是绿
        let image = RgbaImage::from_fn(256, 128, |x, _| {
            image::Rgba(if x < 128 {
                [0, 0, 200, 128]
            } else {
                [0, 255, 0, 0]
            })
        });
        let small = shrink(image.clone(), 32);
        assert_eq!(small.dimensions(), (32, 16));
        assert_eq!(small.get_pixel(0, 0).0, [0, 0, 199, 128]);
        assert_eq!(small.get_pixel(31, 15).0, [0; 4]);
        assert!(small.pixels().all(|pixel| pixel.0[1] == 0));
        assert_eq!(shrink(image.clone(), 256), image);
    }

    /// 用系统函数造一个图标再读回来。`color` 为空时是黑白图标，掩码要给两倍高。
    fn round_trip(size: i32, mask: &[u8], color: Option<&[u8]>) -> Option<RgbaImage> {
        use windows::Win32::{
            Graphics::Gdi::CreateBitmap,
            UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon},
        };
        let rows = if color.is_some() { size } else { size * 2 };
        // SAFETY: 位图大小和传入的像素一致，句柄用完都释放
        unsafe {
            let mask = CreateBitmap(size, rows, 1, 1, Some(mask.as_ptr().cast()));
            let color =
                color.map(|color| CreateBitmap(size, size, 1, 32, Some(color.as_ptr().cast())));
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: true.into(),
                hbmMask: mask,
                hbmColor: color.unwrap_or_default(),
                ..Default::default()
            })
            .unwrap();
            let image = from_handle(icon);
            let _ = DestroyIcon(icon);
            let _ = DeleteObject(mask.into());
            let _ = DeleteObject(color.unwrap_or_default().into());
            image
        }
    }

    #[test]
    fn 读带透明度的图标() {
        let color: Vec<u8> = (0..16 * 16).flat_map(|i| [i as u8, 2, 3, 128]).collect();
        let image = round_trip(16, &[0; 32], Some(&color)).unwrap();
        assert_eq!(image.as_raw(), &color);
    }

    #[test]
    fn 读黑白图标() {
        // 上半截是掩码，下半截是颜色，每行 16 点占 2 字节：左 8 点不透明的白，右 8 点透明
        let mask = [[0x00, 0xFF].repeat(16), [0xFF, 0x00].repeat(16)].concat();
        let image = round_trip(16, &mask, None).unwrap();
        assert_eq!(image.dimensions(), (16, 16));
        assert_eq!(image.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(image.get_pixel(15, 15).0, [0, 0, 0, 0]);
    }

    #[test]
    fn 无效的图标句柄() {
        assert_eq!(from_handle(HICON::default()), None);
        assert_eq!(from_handle(HICON(0x1234 as _)), None);
    }
}
