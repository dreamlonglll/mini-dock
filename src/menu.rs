//! 托盘图标和它的右键菜单，设置都在这里改。

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject,
        },
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
                NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

use crate::config::{Base, Config, Corner};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("mini-dock");

/// 菜单里选了什么。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Choice {
    Config(Config),
    Startup,
    Quit,
}

pub struct TrayIcon {
    window: HWND,
    message: u32,
    icon: HICON,
}

impl TrayIcon {
    /// 图标上的鼠标操作会以 `message` 发给 `window`。
    pub fn new(window: HWND, message: u32) -> Result<Self> {
        let tray = Self {
            window,
            message,
            icon: draw_icon()?,
        };
        tray.show();
        Ok(tray)
    }

    /// 资源管理器重启后要重新登记一次。
    pub fn show(&self) {
        let mut data = self.data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = self.message;
        data.hIcon = self.icon;
        for (to, from) in data
            .szTip
            .iter_mut()
            .zip("mini-dock 任务栏美化".encode_utf16())
        {
            *to = from;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: data.cbSize 已设好
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool()
                || !Shell_NotifyIconW(NIM_SETVERSION, &data).as_bool()
            {
                crate::log(format_args!("登记托盘图标失败"));
            }
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            ..Default::default()
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        // SAFETY: 图标由自己登记和创建
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            let _ = DestroyIcon(self.icon);
        }
    }
}

/// 两段胶囊，蓝到紫。
fn draw_icon() -> Result<HICON> {
    const SIDE: i32 = 32;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIDE,
            biHeight: -SIDE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: bits 指向 SIDE×SIDE 个 32 位像素，位图删除之前有效；图标自己会复制一份
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIDE * SIDE) as usize);
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let (x, y) = (
                (index as i32 % SIDE) as f32 + 0.5,
                (index as i32 / SIDE) as f32 + 0.5,
            );
            let pill = |left: f32, right: f32| {
                let nearest = x.clamp(left + 6.0, right - 6.0);
                6.5 - ((x - nearest).powi(2) + (y - 16.0).powi(2)).sqrt()
            };
            let cover = pill(1.0, 19.0).max(pill(20.0, 32.0)).clamp(0.0, 1.0);
            let mix = x / SIDE as f32;
            let tone = |from: f32, to: f32| ((from + (to - from) * mix) * cover) as u32;
            let alpha = (255.0 * cover) as u32;
            *pixel =
                alpha << 24 | tone(60.0, 160.0) << 16 | tone(140.0, 90.0) << 8 | tone(255.0, 250.0);
        }
        let mask = CreateBitmap(SIDE, SIDE, 1, 1, None);
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

/// 在鼠标那里弹出菜单，等用户选完。
pub fn ask(window: HWND, config: Config) -> Result<Option<Choice>> {
    let with = |change: fn(&mut Config)| {
        let mut config = config;
        change(&mut config);
        Choice::Config(config)
    };
    let corner = |corner| Choice::Config(Config { corner, ..config });
    let base = |base| Choice::Config(Config { base, ..config });
    type Item = Option<(&'static str, bool, Choice)>;
    let corners: [Item; 3] = [
        Some((
            "小圆角",
            config.corner == Corner::Small,
            corner(Corner::Small),
        )),
        Some((
            "中圆角",
            config.corner == Corner::Medium,
            corner(Corner::Medium),
        )),
        Some(("胶囊", config.corner == Corner::Full, corner(Corner::Full))),
    ];
    let bases: [Item; 5] = [
        Some(("系统原色", config.base == Base::Plain, base(Base::Plain))),
        Some(("强调色", config.base == Base::Accent, base(Base::Accent))),
        Some(("极光", config.base == Base::Aurora, base(Base::Aurora))),
        Some(("日落", config.base == Base::Sunset, base(Base::Sunset))),
        Some(("海洋", config.base == Base::Ocean, base(Base::Ocean))),
    ];
    let tail: [Item; 6] = [
        Some(("描边高光", config.rim, with(|c| c.rim = !c.rim))),
        Some(("投影", config.shadow, with(|c| c.shadow = !c.shadow))),
        None,
        Some(("开机自动启动", starts_with_windows(), Choice::Startup)),
        None,
        Some(("退出并恢复任务栏", false, Choice::Quit)),
    ];
    let styles: [Item; 3] = [
        Some(("分段小岛", config.split, with(|c| c.split = true))),
        Some(("整条悬浮", !config.split, with(|c| c.split = false))),
        None,
    ];

    let mut choices = Vec::new();
    // SAFETY: 菜单都由自己创建；子菜单挂上之后随主菜单一起销毁
    unsafe {
        let mut fill = |menu: HMENU, items: &[Item]| -> Result<()> {
            for item in items {
                let Some((text, checked, choice)) = item else {
                    AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
                    continue;
                };
                choices.push(*choice);
                let flags = if *checked { MF_CHECKED } else { MF_UNCHECKED };
                AppendMenuW(
                    menu,
                    MF_STRING | flags,
                    choices.len(),
                    &HSTRING::from(*text),
                )?;
            }
            Ok(())
        };
        let menu = CreatePopupMenu()?;
        let picked = (|| {
            fill(menu, &styles)?;
            for (text, items) in [(w!("圆角"), &corners[..]), (w!("底色"), &bases[..])] {
                let child = CreatePopupMenu()?;
                AppendMenuW(menu, MF_POPUP, child.0 as usize, text)?;
                fill(child, items)?;
            }
            fill(menu, &tail)?;
            let mut at = POINT::default();
            GetCursorPos(&mut at)?;
            // 不先到前台的话，点别处菜单关不掉
            let _ = SetForegroundWindow(window);
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
            let picked = TrackPopupMenuEx(menu, flags.0, at.x, at.y, window, None);
            let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
            Ok::<_, windows::core::Error>(picked.0 as usize)
        })();
        let _ = DestroyMenu(menu);
        Ok(picked?
            .checked_sub(1)
            .and_then(|index| choices.get(index).copied()))
    }
}

fn starts_with_windows() -> bool {
    // SAFETY: 只问有没有，不取内容
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            NAME,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    }
    .is_ok()
}

pub fn toggle_startup() -> Result<()> {
    // SAFETY: 字符串以零结尾，长度按字节算，含结尾的零
    unsafe {
        if starts_with_windows() {
            return RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME).ok();
        }
        let Ok(exe) = std::env::current_exe() else {
            return Ok(());
        };
        let mut command: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().collect();
        command.push(0);
        let size = (command.len() * 2) as u32;
        let data = Some(command.as_ptr().cast());
        RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, data, size).ok()
    }
}
