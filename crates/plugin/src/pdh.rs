//! 系统性能计数器。任务管理器显示的 CPU 和显卡使用率也是从这里来的。

use windows::{Win32::System::Performance::*, core::HSTRING};

/// 一个计数器，路径里可以有 `*`。
pub struct Counter {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Counter {
    /// `path` 用英文名，在哪种语言的系统上都一样。
    pub fn open(path: &str) -> Option<Self> {
        let mut this = Self {
            query: PDH_HQUERY::default(),
            counter: PDH_HCOUNTER::default(),
        };
        // SAFETY: 只往自己的字段里写；失败时 Drop 会关掉已经打开的
        unsafe {
            if PdhOpenQueryW(None, 0, &mut this.query) != 0 {
                return None;
            }
            let path = HSTRING::from(path);
            if PdhAddEnglishCounterW(this.query, &path, 0, &mut this.counter) != 0 {
                return None;
            }
            // 使用率要和上一次比才算得出来，先取一次垫底
            PdhCollectQueryData(this.query);
        }
        Some(this)
    }

    /// 每个实例的名字和数值。
    pub fn read(&mut self) -> Vec<(String, f64)> {
        const TRIES: u32 = 3;
        let mut found = Vec::new();
        // SAFETY: 缓冲区按系统给的字节数分配并对齐；名字指向缓冲区里面，用完之前不释放
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return found;
            }
            // 两次调用之间进程可能又多了，不够就再来
            for _ in 0..TRIES {
                let (mut size, mut count) = (0, 0);
                let more = PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut size,
                    &mut count,
                    None,
                );
                if more != PDH_MORE_DATA {
                    return found;
                }
                const UNIT: usize = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
                let mut items: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> =
                    vec![Default::default(); (size as usize).div_ceil(UNIT)];
                let done = PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut size,
                    &mut count,
                    Some(items.as_mut_ptr()),
                );
                if done == PDH_MORE_DATA {
                    continue;
                }
                if done == 0 {
                    for item in &items[..(count as usize).min(items.len())] {
                        // 刚出现的实例还没有上一次可比，没有数值
                        if item.FmtValue.CStatus == PDH_CSTATUS_VALID_DATA
                            || item.FmtValue.CStatus == PDH_CSTATUS_NEW_DATA
                        {
                            let name = item.szName.to_string().unwrap_or_default();
                            found.push((name, item.FmtValue.Anonymous.doubleValue));
                        }
                    }
                }
                return found;
            }
        }
        found
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        // SAFETY: 只关一次，没打开过的会返回错误
        unsafe { PdhCloseQuery(self.query) };
    }
}
