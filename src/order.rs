//! 图标从左到右的顺序。用户拖动过图标才有记录，存在配置目录的 `order.txt`，一行一个应用。
//!
//! 有记录的应用关掉再打开会回到原来的位置；没记录的按打开的先后排在最后。

use std::path::PathBuf;

use crate::{config, win::shell::App};

pub struct Order {
    path: PathBuf,
    ids: Vec<String>,
}

impl Order {
    pub fn load(path: PathBuf) -> Self {
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            // 没拖动过就没有这个文件
            if error.kind() != std::io::ErrorKind::NotFound {
                log::error!("读取 {} 失败：{error}", path.display());
            }
            String::new()
        });
        let ids = text.lines().filter(|line| !line.is_empty());
        Self {
            ids: ids.map(str::to_owned).collect(),
            path,
        }
    }

    pub fn arrange(&self, apps: &mut [App]) {
        let place = |app: &App| self.ids.iter().position(|id| *id == app.id);
        apps.sort_by_key(|app| place(app).unwrap_or(usize::MAX));
    }

    /// 记下一次拖动：`shown` 是拖完之后 dock 上从左到右的应用，`moved` 是被拖的那个。
    pub fn record(&mut self, shown: &[String], moved: &str) {
        place(&mut self.ids, shown, moved);
        if let Err(error) = config::write(&self.path, &self.ids.join("\n")) {
            log::error!("{error:#}");
        }
    }
}

/// 把 `moved` 挪到它现在的左邻居后面。没开着的应用不在 `shown` 里，它们在 `ids` 里的位置不动。
fn place(ids: &mut Vec<String>, shown: &[String], moved: &str) {
    let Some(index) = shown.iter().position(|id| id == moved) else {
        return;
    };
    for id in shown {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    ids.retain(|id| id != moved);
    let find = |id: &String| ids.iter().position(|other| other == id);
    let at = match index.checked_sub(1) {
        Some(left) => find(&shown[left]).map(|left| left + 1),
        None => shown.get(1).and_then(find),
    };
    ids.insert(at.unwrap_or(ids.len()), moved.to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn placed(ids: &str, shown: &str, moved: &str) -> String {
        let mut ids = list(ids);
        place(&mut ids, &list(shown), moved);
        ids.join(" ")
    }

    #[test]
    fn 第一次拖动记下全部() {
        assert_eq!(placed("", "b a c", "b"), "b a c");
        assert_eq!(placed("", "a", "a"), "a");
    }

    #[test]
    fn 没开着的应用不动() {
        // x、y 没开着
        assert_eq!(placed("a x b y c", "a c b", "c"), "a c x b y");
        assert_eq!(placed("x a b", "b a", "b"), "x b a");
        assert_eq!(placed("a b x", "b a", "a"), "b a x");
    }

    #[test]
    fn 新应用排在后面也能往前拖() {
        assert_eq!(placed("a b", "a n b m", "n"), "a n b m");
        assert_eq!(placed("a b", "b n a", "a"), "b n a");
    }

    #[test]
    fn 任意拖动后记录都和看到的一致() {
        let mut ids = list("a x b c y d");
        let mut shown = list("a b c d e f");
        // 固定的伪随机序列，够覆盖各种起点和终点
        for step in 0..500usize {
            let from = step * 7 % shown.len();
            let to = (step * step + 3) % shown.len();
            let moved = shown.remove(from);
            shown.insert(to, moved.clone());
            place(&mut ids, &shown, &moved);
            let visible: Vec<String> = ids
                .iter()
                .filter(|id| shown.contains(id))
                .cloned()
                .collect();
            assert_eq!(visible, shown);
            assert_eq!(ids.len(), 8);
        }
    }
}
