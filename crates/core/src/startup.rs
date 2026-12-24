//! 开机自动启动。

use std::path::Path;

use windows::{
    Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    },
    core::{PCWSTR, Result, w},
};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("mini-dock");

pub fn is_on() -> bool {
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

/// 开机时启动 `exe`，或者不再启动。
pub fn set(on: bool, exe: &Path) -> Result<()> {
    // SAFETY: 字符串以零结尾，长度按字节算，含结尾的零
    unsafe {
        if !on {
            return RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME).ok();
        }
        let mut command: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().collect();
        command.push(0);
        let size = (command.len() * 2) as u32;
        let data = Some(command.as_ptr().cast());
        RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, data, size).ok()
    }
}
