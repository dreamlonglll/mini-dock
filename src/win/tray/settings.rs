//! 图标要不要一直显示、按什么顺序排。用户在“设置 > 个性化 > 任务栏 > 其他系统托盘图标”里的选择，由 Explorer
//! 记在注册表里，每个图标一个子键。这里只读。

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE},
        System::{
            Com::CoTaskMemFree,
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET,
                REG_NOTIFY_CHANGE_NAME, REG_ROUTINE_FLAGS, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD,
                RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegNotifyChangeKeyValue,
                RegOpenKeyExW,
            },
            Threading::CreateEventW,
        },
        UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::{GUID, HSTRING, PCWSTR, PWSTR, w},
};

use super::wire::Name;

/// 所有图标的设置，按它们在任务栏上从左到右的顺序排好。
#[derive(Default)]
pub struct Settings(Vec<Entry>);

#[derive(Debug)]
struct Entry {
    exe: String,
    uid: Option<u32>,
    guid: Option<GUID>,
    pinned: bool,
}

impl Settings {
    /// 图标排第几、要不要一直显示。Explorer 还没记下它时返回 `None`。
    pub fn find(&self, name: &Name, exe: &str) -> Option<(usize, bool)> {
        let matching = self.0.iter().enumerate().filter(|(_, entry)| {
            if name.guid.is_some() {
                entry.guid == name.guid
            } else {
                entry.guid.is_none() && entry.uid == Some(name.uid)
            }
        });
        // 同一个程序可能留着两条只差大小写的记录，一模一样的优先
        let exact = matching.clone().find(|(_, entry)| entry.exe == exe);
        let exe = exe.to_lowercase();
        let similar = || {
            matching
                .clone()
                .find(|(_, entry)| entry.exe.to_lowercase() == exe)
        };
        // GUID 本来就是唯一的，程序换了位置也还是它
        let by_guid = || matching.clone().find(|_| name.guid.is_some());
        let (rank, entry) = exact.or_else(similar).or_else(by_guid)?;
        Some((rank, entry.pinned))
    }
}

/// 存着这些设置的注册表键。
pub struct Store {
    key: HKEY,
    changed: HANDLE,
}

impl Store {
    pub fn open() -> windows::core::Result<Self> {
        let mut key = HKEY::default();
        // SAFETY: 句柄由 Drop 关闭
        unsafe {
            let path = w!("Control Panel\\NotifyIconSettings");
            RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut key).ok()?;
            let changed = CreateEventW(None, false, false, None).inspect_err(|_| {
                let _ = RegCloseKey(key);
            })?;
            Ok(Self { key, changed })
        }
    }

    /// [`read`](Self::read) 之后设置又有变化，它就会触发一次。
    pub fn changed(&self) -> HANDLE {
        self.changed
    }

    pub fn read(&self) -> Settings {
        let filter = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
        // 先登记通知再读，读的过程中又变了也不会漏
        // SAFETY: 两个句柄在 self 存活期间有效
        let watching =
            unsafe { RegNotifyChangeKeyValue(self.key, true, filter, Some(self.changed), true) };
        if watching != ERROR_SUCCESS {
            log::warn!("盯不住托盘图标的设置：{watching:?}");
        }
        let order = self.value(None, w!("UIOrderList"), RRF_RT_REG_BINARY);
        let order = order.unwrap_or_default();
        let position = |id: &str| {
            let id = id.parse::<u64>().ok()?.to_le_bytes();
            order.as_chunks().0.iter().position(|other| *other == id)
        };
        let mut entries: Vec<_> = (0..)
            .map_while(|index| self.subkey(index))
            .filter_map(|id| Some((position(&id).unwrap_or(usize::MAX), self.entry(&id)?)))
            .collect();
        entries.sort_by_key(|(position, _)| *position);
        Settings(entries.into_iter().map(|(_, entry)| entry).collect())
    }

    fn subkey(&self, index: u32) -> Option<String> {
        let mut name = [0u16; 256];
        let mut length = name.len() as u32;
        // SAFETY: 缓冲区大小随参数带过去
        unsafe {
            RegEnumKeyExW(
                self.key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
            .ok()
            .ok()?;
        }
        Some(String::from_utf16_lossy(&name[..length as usize]))
    }

    fn entry(&self, id: &str) -> Option<Entry> {
        let id = HSTRING::from(id);
        let text = |name| Some(decode(&self.value(Some(&id), name, RRF_RT_REG_SZ)?));
        let number = |name| {
            let bytes = self.value(Some(&id), name, RRF_RT_REG_DWORD)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        };
        Some(Entry {
            exe: expand(text(w!("ExecutablePath"))?),
            uid: number(w!("UID")),
            guid: text(w!("IconGuid")).and_then(|guid| parse_guid(&guid)),
            pinned: number(w!("IsPromoted")) == Some(1),
        })
    }

    fn value(
        &self,
        id: Option<&HSTRING>,
        name: PCWSTR,
        kind: REG_ROUTINE_FLAGS,
    ) -> Option<Vec<u8>> {
        let id = id.map_or(PCWSTR::null(), |id| PCWSTR(id.as_ptr()));
        let mut size = 0;
        // SAFETY: 先问大小再取，缓冲区大小随参数带过去；两次之间变长了会返回错误
        unsafe {
            let query = |data: Option<*mut _>, size: &mut u32| {
                RegGetValueW(self.key, id, name, kind, None, data, Some(size)).ok()
            };
            query(None, &mut size).ok()?;
            let mut data = vec![0u8; size as usize];
            query(Some(data.as_mut_ptr().cast()), &mut size).ok()?;
            data.truncate(size as usize);
            Some(data)
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: 句柄是自己打开的，之后不再用
        unsafe {
            let _ = RegCloseKey(self.key);
            let _ = CloseHandle(self.changed);
        }
    }
}

fn decode(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit));
    let text: Vec<u16> = units.take_while(|&unit| unit != 0).collect();
    String::from_utf16_lossy(&text)
}

/// 形如 `{7820ae73-23e3-4229-82c1-e41cb67d5b9c}`。
fn parse_guid(text: &str) -> Option<GUID> {
    let digits = text.strip_prefix('{')?.strip_suffix('}')?;
    GUID::try_from(digits).ok()
}

/// 路径开头的系统目录会写成 `{目录的 GUID}\`，换回真实路径才好比较。
pub fn expand(path: String) -> String {
    let real = || {
        let end = path.find('}')? + 1;
        let folder = parse_guid(&path[..end])?;
        // SAFETY: 返回的字符串由我们释放
        let folder = unsafe {
            let text = SHGetKnownFolderPath(&folder, KF_FLAG_DEFAULT, None).ok()?;
            let folder = text.to_string();
            CoTaskMemFree(Some(text.0.cast()));
            folder.ok()?
        };
        Some(folder + &path[end..])
    };
    real().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::HWND;

    use super::*;

    const ID: GUID = GUID::from_u128(0x11111111_2222_3333_4444_555555555555);

    fn entry(exe: &str, uid: Option<u32>, guid: Option<GUID>, pinned: bool) -> Entry {
        Entry {
            exe: exe.into(),
            uid,
            guid,
            pinned,
        }
    }

    fn name(uid: u32, guid: Option<GUID>) -> Name {
        Name {
            owner: HWND::default(),
            uid,
            guid,
        }
    }

    #[test]
    fn 按路径和编号找() {
        let settings = Settings(vec![
            entry("C:\\a.exe", Some(1), None, false),
            entry("C:\\a.exe", Some(2), None, true),
            entry("C:\\b.exe", Some(1), None, true),
            entry("C:\\c.exe", None, Some(ID), true),
        ]);
        assert_eq!(settings.find(&name(1, None), "C:\\a.exe"), Some((0, false)));
        assert_eq!(settings.find(&name(2, None), "C:\\A.EXE"), Some((1, true)));
        assert_eq!(settings.find(&name(1, None), "C:\\b.exe"), Some((2, true)));
        assert_eq!(settings.find(&name(3, None), "C:\\a.exe"), None);
        // 编号 0 也是编号，不能和没有编号的混起来
        assert_eq!(settings.find(&name(0, None), "C:\\c.exe"), None);
    }

    #[test]
    fn 只差大小写时取一模一样的() {
        let settings = Settings(vec![
            entry("C:\\App\\A.exe", Some(1), None, false),
            entry("C:\\app\\a.exe", Some(1), None, true),
        ]);
        assert_eq!(
            settings.find(&name(1, None), "C:\\app\\a.exe"),
            Some((1, true))
        );
        assert_eq!(
            settings.find(&name(1, None), "C:\\APP\\A.EXE"),
            Some((0, false))
        );
    }

    #[test]
    fn 按标识找不看路径() {
        let settings = Settings(vec![
            entry("C:\\1.0\\a.exe", None, Some(ID), true),
            entry("C:\\2.0\\a.exe", None, Some(ID), false),
        ]);
        let icon = name(7, Some(ID));
        assert_eq!(settings.find(&icon, "C:\\2.0\\a.exe"), Some((1, false)));
        assert_eq!(settings.find(&icon, "C:\\3.0\\a.exe"), Some((0, true)));
        let other = name(7, Some(GUID::from_u128(1)));
        assert_eq!(settings.find(&other, "C:\\1.0\\a.exe"), None);
    }

    #[test]
    fn 展开系统目录() {
        // Windows 目录，每台机器都有
        let path = expand("{F38BF404-1D43-42F2-9305-67DE0B28FC23}\\explorer.exe".into());
        assert!(
            path.to_lowercase().ends_with(":\\windows\\explorer.exe"),
            "{path}"
        );
        for path in [
            "C:\\a.exe",
            "",
            "{",
            "{不是标识}\\a.exe",
            "{00000000-0000-0000-0000-000000000001}\\a.exe",
        ] {
            assert_eq!(expand(path.into()), path);
        }
    }
}
