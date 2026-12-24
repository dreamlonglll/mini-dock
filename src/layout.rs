//! 纯几何：从任务栏上各个按钮的位置，算出要留下哪几段小岛。
//!
//! 单位都是物理像素，横坐标以任务栏左边为原点。

/// 两个按钮隔得比这更远，就分到两段小岛里（逻辑像素）
const GAP: f32 = 24.0;
/// 小岛比里面的按钮左右各宽出多少
const PAD: f32 = 6.0;
/// 离屏幕左右两边至少多远
pub const MARGIN: f32 = 6.0;
/// 离任务栏上下两边多远
pub const INSET: f32 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Start,
    /// 托盘图标、网络音量、时钟
    Tray,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Button {
    pub left: i32,
    pub right: i32,
    pub role: Role,
}

/// 是哪一段。位置变了以后靠它认出还是同一段，才能接着滑过去。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 开始按钮和应用图标
    Main,
    Tray,
    /// 小组件之类的，从左往右编号
    Side(u8),
    /// 不分段，整条一个
    Whole,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Island {
    pub kind: Kind,
    pub left: f32,
    pub right: f32,
}

/// 一个按钮都没有时返回空：多半是读不到，调用方要让任务栏保持原样，不能把它裁没了。
pub fn islands(buttons: &[Button], width: i32, scale: f32, split: bool) -> Vec<Island> {
    if buttons.is_empty() {
        return Vec::new();
    }
    let (near, far) = (MARGIN * scale, width as f32 - MARGIN * scale);
    if !split {
        return vec![Island {
            kind: Kind::Whole,
            left: near,
            right: far,
        }];
    }
    let mut sorted = buttons.to_vec();
    sorted.sort_by_key(|button| button.left);

    let mut groups: Vec<(i32, i32, Vec<Role>)> = Vec::new();
    for button in sorted {
        match groups.last_mut() {
            Some((_, right, roles)) if ((button.left - *right) as f32) < GAP * scale => {
                *right = button.right.max(*right);
                roles.push(button.role);
            }
            _ => groups.push((button.left, button.right, vec![button.role])),
        }
    }
    let mut side = 0;
    let place = |(left, right, roles): (i32, i32, Vec<Role>)| {
        let kind = if roles.contains(&Role::Start) {
            Kind::Main
        } else if roles.contains(&Role::Tray) {
            Kind::Tray
        } else {
            side += 1;
            Kind::Side(side)
        };
        Island {
            kind,
            left: (left as f32 - PAD * scale).max(near),
            right: (right as f32 + PAD * scale).min(far),
        }
    };
    groups.into_iter().map(place).collect()
}

/// 把整条任务栏从各段之间的正中切开，每段分到的左右边。刚启动时从这里收拢，退出时张开回到这里。
pub fn slices(islands: &[Island], width: i32) -> Vec<(f32, f32)> {
    let middle = |i: usize| (islands[i].right + islands[i + 1].left) * 0.5;
    let last = islands.len().saturating_sub(1);
    (0..islands.len())
        .map(|i| {
            let left = if i == 0 { 0.0 } else { middle(i - 1) };
            let right = if i == last { width as f32 } else { middle(i) };
            (left, right)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(left: i32, right: i32, role: Role) -> Button {
        Button { left, right, role }
    }

    /// 实测的主屏任务栏：2560 宽，100% 缩放
    fn primary() -> Vec<Button> {
        let mut all = vec![button(1170, 1215, Role::Start)];
        all.extend([1215, 1259, 1303, 1347].map(|x| button(x, x + 44, Role::Other)));
        all.extend([2085, 2117, 2149, 2181].map(|x| button(x, x + 32, Role::Tray)));
        all.extend(
            [(2213, 2353), (2357, 2467), (2475, 2544), (2548, 2560)]
                .map(|(l, r)| button(l, r, Role::Tray)),
        );
        all
    }

    #[test]
    fn 图标和托盘各成一段() {
        let got = islands(&primary(), 2560, 1.0, true);
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].kind, got[0].left, got[0].right),
            (Kind::Main, 1164.0, 1397.0)
        );
        // 右边要离开屏幕边缘
        assert_eq!(
            (got[1].kind, got[1].left, got[1].right),
            (Kind::Tray, 2079.0, 2554.0)
        );
    }

    #[test]
    fn 间距按缩放算且次序无关() {
        let mut buttons = vec![
            button(2464, 2550, Role::Tray),
            button(1142, 1198, Role::Start),
            button(1198, 1253, Role::Other),
        ];
        let got = islands(&buttons, 2560, 1.25, true);
        assert_eq!(
            got.iter().map(|i| i.kind).collect::<Vec<_>>(),
            [Kind::Main, Kind::Tray]
        );
        // 28 像素在 100% 时分开，在 125% 时不到 24 逻辑像素，算一段
        buttons = vec![button(100, 200, Role::Start), button(228, 300, Role::Other)];
        assert_eq!(islands(&buttons, 2560, 1.0, true).len(), 2);
        assert_eq!(islands(&buttons, 2560, 1.25, true).len(), 1);
    }

    #[test]
    fn 应用太多挤到托盘时并成一段() {
        let buttons = [button(8, 2070, Role::Start), button(2085, 2560, Role::Tray)];
        let got = islands(&buttons, 2560, 1.0, true);
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].kind, got[0].left, got[0].right),
            (Kind::Main, 6.0, 2554.0)
        );
    }

    #[test]
    fn 小组件单独成段_整条模式只有一段() {
        let mut buttons = primary();
        buttons.push(button(8, 150, Role::Other));
        let got = islands(&buttons, 2560, 1.0, true);
        assert_eq!(got[0].kind, Kind::Side(1));
        assert_eq!(got.len(), 3);
        let whole = islands(&buttons, 2560, 1.0, false);
        assert_eq!(
            whole,
            [Island {
                kind: Kind::Whole,
                left: 6.0,
                right: 2554.0
            }]
        );
    }

    #[test]
    fn 读不到按钮就不裁() {
        assert!(islands(&[], 2560, 1.0, true).is_empty());
        assert!(islands(&[], 2560, 1.0, false).is_empty());
    }

    #[test]
    fn 切片首尾相接铺满整条() {
        let got = islands(&primary(), 2560, 1.0, true);
        let cut = slices(&got, 2560);
        assert_eq!((cut[0].0, cut[1].1), (0.0, 2560.0));
        assert_eq!(cut[0].1, cut[1].0);
        assert!(slices(&[], 2560).is_empty());
    }
}
