//! 主程序和设置窗口共用的部分：配置、插件在哪里，以及怎么通知对方。

pub mod config;
pub mod plugins;
pub mod startup;

pub use mini_dock_plugin as protocol;

use windows::{
    Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_APP},
    },
    core::{PCWSTR, w},
};

/// 主程序那个看不见的窗口
pub const HOST: PCWSTR = w!("MiniDockSkinHost");
/// 设置窗口的标题，靠它找到已经开着的
pub const SETTINGS_TITLE: &str = "mini-dock 设置";
/// 配置文件改了，请重新读
pub const RELOAD: u32 = WM_APP + 3;

/// 让正在运行的主程序重新读配置。没在运行就什么也不发生。
pub fn notify_host() {
    // SAFETY: 只是查找窗口和投递消息
    unsafe {
        if let Ok(window) = FindWindowW(HOST, None) {
            let _ = PostMessageW(Some(window), RELOAD, WPARAM(0), LPARAM(0));
        }
    }
}
