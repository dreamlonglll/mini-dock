//! 纯几何：从任务栏上各个按钮的位置，算出要留下哪几段小岛。
//!
//! 单位都是物理像素，横坐标以任务栏左边为原点。

/// 两个按钮隔得比这更远，就分到两段小岛里（逻辑像素）。插件的格子也一样
const GAP: f32 = 24.0;
/// 小岛比里面的按钮左右各宽出多少
const PAD: f32 = 6.0;
/// 插件那一段离左右邻居多远
const SPACE: f32 = 8.0;
/// 装插件的小岛比里面的格子左右各宽出多少
pub const EDGE: f32 = 4.0;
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
    Plugins,
    /// 不分段，整条一个
    Whole,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Island {
    pub kind: Kind,
    pub left: f32,
    pub right: f32,
}

/// 插件的一格。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cell {
    pub width: f32,
    /// 用户想把它的中心放在哪里。空的就排进托盘旁边那一组
    pub at: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// 从左到右。空的多半是读不到按钮，调用方要让任务栏保持原样，不能把它裁没了
    pub islands: Vec<Island>,
    /// 各格的左边，和传进来的次序一致。哪里都放不下的为空
    pub cells: Vec<Option<f32>>,
}

/// 给插件找好位置，再算出要留下哪几段。整条模式下插件直接写在条上，不单独成段。
pub fn plan(buttons: &[Button], width: i32, scale: f32, split: bool, cells: &[Cell]) -> Plan {
    let edge = EDGE * scale;
    let mut taken = islands(buttons, width, scale, true);
    let mut lefts = vec![None; cells.len()];

    let docked = || {
        cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.at.is_none())
    };
    let need: f32 = docked().map(|(_, cell)| cell.width).sum();
    if let Some((left, right)) = slot(&taken, width, scale, need) {
        let mut x = left + edge;
        for (index, cell) in docked() {
            lefts[index] = Some(x);
            x += cell.width;
        }
        insert(&mut taken, left, right);
    }

    let gaps = gaps(&taken, width, scale);
    let mut rooms: Vec<(f32, Vec<Wish>)> = Vec::new();
    rooms.extend(
        gaps.iter()
            .map(|gap| (gap.1 - gap.0 - edge * 2.0, Vec::new())),
    );
    let mut wishes: Vec<Wish> = Vec::new();
    for (index, cell) in cells.iter().enumerate() {
        wishes.extend(cell.at.map(|center| Wish {
            index,
            width: cell.width,
            center,
        }));
    }
    wishes.sort_by(|a, b| a.center.total_cmp(&b.center));
    for wish in wishes {
        // 离想要的位置最近的空当
        let away = |gap: usize| {
            let half = wish.width * 0.5 + edge;
            let (from, to) = (gaps[gap].0 + half, gaps[gap].1 - half);
            (from - wish.center).max(wish.center - to).max(0.0)
        };
        let fits = (0..gaps.len()).filter(|gap| rooms[*gap].0 >= wish.width);
        if let Some(gap) = fits.min_by(|a, b| away(*a).total_cmp(&away(*b))) {
            rooms[gap].0 -= wish.width;
            rooms[gap].1.push(wish);
        }
    }
    for (gap, (_, wishes)) in gaps.iter().zip(rooms) {
        for run in settle(wishes, gap.0 + edge, gap.1 - edge, GAP * scale) {
            let mut x = run.left;
            for wish in &run.wishes {
                lefts[wish.index] = Some(x);
                x += wish.width;
            }
            insert(&mut taken, run.left - edge, x + edge);
        }
    }
    Plan {
        islands: if split {
            taken
        } else {
            islands(buttons, width, scale, false)
        },
        cells: lefts,
    }
}

/// 正在拖的一格会落到哪里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landing {
    /// 托盘旁边那一组的第几个
    Dock(usize),
    /// 就在鼠标那里，或者离那里最近的空位
    Float,
}

/// `docked` 是托盘旁边那一组里其他各格的宽度，`own` 是正在拖的这一格的，它的中心在 `center`。
pub fn land(
    buttons: &[Button],
    width: i32,
    scale: f32,
    docked: &[f32],
    own: f32,
    center: f32,
) -> Landing {
    let need = docked.iter().sum::<f32>() + own;
    let native = islands(buttons, width, scale, true);
    let Some((left, _)) = slot(&native, width, scale, need) else {
        return Landing::Float;
    };
    // 插在第几个，中心就会在哪里。选最近的，拿起来不动时正好是原来那个
    let mut centers = vec![left + EDGE * scale + own * 0.5];
    for width in docked {
        centers.push(centers[centers.len() - 1] + width);
    }
    let near = |a: &usize, b: &usize| {
        let away = |index: usize| (centers[index] - center).abs();
        away(*a).total_cmp(&away(*b))
    };
    let index = (0..centers.len()).min_by(near).unwrap_or(0);
    let beyond = ((centers[index] - center).abs() - GAP * scale).max(0.0);
    let inside = (centers[0]..=centers[centers.len() - 1]).contains(&center);

    let mut cells: Vec<Cell> = Vec::new();
    cells.extend(docked.iter().map(|&width| Cell { width, at: None }));
    cells.push(Cell {
        width: own,
        at: Some(center),
    });
    let float = plan(buttons, width, scale, true, &cells).cells[docked.len()];
    match float.map(|left| (left + own * 0.5 - center).abs()) {
        Some(away) if !inside && away < beyond => Landing::Float,
        _ => Landing::Dock(index),
    }
}

/// 想放在 `center` 的一格。
#[derive(Debug, Clone, Copy)]
struct Wish {
    index: usize,
    width: f32,
    center: f32,
}

/// 连在一起的几格。
struct Run {
    wishes: Vec<Wish>,
    left: f32,
    width: f32,
    /// 各格都希望这一串从哪里开始，加起来的和
    sum: f32,
}

/// 在 `from` 到 `to` 之间把各格摆开，挨得比 `snap` 还近的连成一串。`wishes` 已按位置排好，放得下。
fn settle(wishes: Vec<Wish>, from: f32, to: f32, snap: f32) -> Vec<Run> {
    let fit = |left: f32, width: f32| left.min(to - width).max(from);
    let mut runs: Vec<Run> = Vec::new();
    for wish in wishes {
        let left = wish.center - wish.width * 0.5;
        let mut run = Run {
            wishes: vec![wish],
            left: fit(left, wish.width),
            width: wish.width,
            sum: left,
        };
        while let Some(last) = runs.pop_if(|last| last.left + last.width + snap > run.left) {
            let sum = last.sum + run.sum - last.width * run.wishes.len() as f32;
            let wishes = [last.wishes, run.wishes].concat();
            let width = last.width + run.width;
            // 折中，谁也不用挪太远
            let left = fit(sum / wishes.len() as f32, width);
            run = Run {
                wishes,
                left,
                width,
                sum,
            };
        }
        runs.push(run);
    }
    runs
}

fn insert(taken: &mut Vec<Island>, left: f32, right: f32) {
    let after = taken.partition_point(|island| island.left < left);
    let kind = Kind::Plugins;
    taken.insert(after, Island { kind, left, right });
}

/// 各段之间和两头的空当，从左到右。
fn gaps(islands: &[Island], width: i32, scale: f32) -> Vec<(f32, f32)> {
    if islands.is_empty() {
        return Vec::new();
    }
    let (near, far) = (MARGIN * scale, width as f32 - MARGIN * scale);
    let space = SPACE * scale;
    let starts = std::iter::once(near).chain(islands.iter().map(|i| i.right + space));
    let ends = islands.iter().map(|i| i.left - space);
    starts.zip(ends.chain(std::iter::once(far))).collect()
}

/// 托盘旁边那一组放在哪里：从右往左第一个放得下的空当，靠右放。`need` 是各格一共多宽。
fn slot(islands: &[Island], width: i32, scale: f32, need: f32) -> Option<(f32, f32)> {
    if need <= 0.0 {
        return None;
    }
    let need = need + EDGE * scale * 2.0;
    let gaps = gaps(islands, width, scale);
    let fits = |gap: &&(f32, f32)| gap.1 - gap.0 >= need;
    let (_, right) = gaps.iter().rev().find(fits)?;
    Some((right - need, *right))
}

/// 现有的各段分别变成新的哪一段，没了的为空。插件可能有好几段，重叠最多的先配对。
pub fn pair(old: &[Island], new: &[Island]) -> Vec<Option<usize>> {
    let mut all: Vec<(f32, usize, usize)> = Vec::new();
    for (i, a) in old.iter().enumerate() {
        let same = new.iter().enumerate().filter(|(_, b)| a.kind == b.kind);
        all.extend(same.map(|(j, b)| (a.right.min(b.right) - a.left.max(b.left), i, j)));
    }
    all.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut pairs = vec![None; old.len()];
    for (_, i, j) in all {
        if pairs[i].is_none() && !pairs.contains(&Some(j)) {
            pairs[i] = Some(j);
        }
    }
    pairs
}

fn islands(buttons: &[Button], width: i32, scale: f32, split: bool) -> Vec<Island> {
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

    fn docked(width: f32) -> Cell {
        Cell { width, at: None }
    }

    fn floating(width: f32, at: f32) -> Cell {
        let at = Some(at);
        Cell { width, at }
    }

    fn ranges(plan: &Plan, kind: Kind) -> Vec<(f32, f32)> {
        let same = plan.islands.iter().filter(|island| island.kind == kind);
        same.map(|island| (island.left, island.right)).collect()
    }

    // 主屏图标占 1164 到 1397，托盘从 2079 开始

    #[test]
    fn 没挪过的挨着托盘_放不下就换地方() {
        let got = plan(&primary(), 2560, 1.0, true, &[docked(100.0), docked(192.0)]);
        assert_eq!(ranges(&got, Kind::Plugins), [(1771.0, 2071.0)]);
        assert_eq!(got.cells, [Some(1775.0), Some(1875.0)]);

        // 右边放不下就去左边，哪里都放不下就不显示
        let wide = plan(&primary(), 2560, 1.0, true, &[docked(692.0)]);
        assert_eq!(ranges(&wide, Kind::Plugins), [(456.0, 1156.0)]);
        let none = plan(&primary(), 2560, 1.0, true, &[docked(1200.0)]);
        assert_eq!((none.cells, none.islands.len()), (vec![None], 2));
    }

    #[test]
    fn 拖到哪里就在哪里_被图标占了就让开() {
        let at = |center| {
            let got = plan(&primary(), 2560, 1.0, true, &[floating(100.0, center)]);
            ranges(&got, Kind::Plugins)[0]
        };
        assert_eq!(at(600.0), (546.0, 654.0));
        assert_eq!(at(0.0), (6.0, 114.0));
        // 图标的左半边和右半边
        assert_eq!(at(1200.0), (1048.0, 1156.0));
        assert_eq!(at(1390.0), (1405.0, 1513.0));
        // 托盘上面
        assert_eq!(at(2300.0), (1963.0, 2071.0));
    }

    #[test]
    fn 挨得近的连成一段_互不重叠() {
        let far = [floating(100.0, 300.0), floating(100.0, 425.0)];
        assert_eq!(
            ranges(&plan(&primary(), 2560, 1.0, true, &far), Kind::Plugins).len(),
            2
        );
        let near = [floating(100.0, 420.0), floating(100.0, 300.0)];
        let got = plan(&primary(), 2560, 1.0, true, &near);
        assert_eq!(got.cells, [Some(360.0), Some(260.0)]);
        assert_eq!(ranges(&got, Kind::Plugins), [(256.0, 464.0)]);

        // 照算出来的位置再算一遍不会变，松手之后才不会再挪
        let again = [floating(100.0, 410.0), floating(100.0, 310.0)];
        assert_eq!(plan(&primary(), 2560, 1.0, true, &again).cells, got.cells);

        // 挤在边上也不重叠、不出界
        let crowd = [5.0, 5.0, 6.0].map(|at| floating(100.0, at));
        let got = plan(&primary(), 2560, 1.0, true, &crowd);
        assert_eq!(got.cells, [Some(10.0), Some(110.0), Some(210.0)]);
    }

    #[test]
    fn 整条模式下插件不单独成段() {
        let cells = [docked(100.0), floating(100.0, 600.0)];
        let got = plan(&primary(), 2560, 1.0, false, &cells);
        assert_eq!(got.cells, [Some(1967.0), Some(550.0)]);
        assert_eq!(got.islands.len(), 1);
        let unread = plan(&[], 2560, 1.0, true, &cells);
        assert_eq!((unread.islands.len(), unread.cells), (0, vec![None, None]));
    }

    #[test]
    fn 拖动时知道会落到哪里() {
        // 三格 80、100、120 挨着托盘，从左到右中心是 1807、1897、2007
        let all = [80.0, 100.0, 120.0];
        let cells = all.map(docked);
        let lefts = plan(&primary(), 2560, 1.0, true, &cells).cells;
        for (index, own) in all.into_iter().enumerate() {
            let mut rest = all.to_vec();
            rest.remove(index);
            let to = |center| land(&primary(), 2560, 1.0, &rest, own, center);
            let center = lefts[index].unwrap() + own * 0.5;
            // 拿起来还没动，次序不能变
            assert_eq!(to(center), Landing::Dock(index));
            // 拖到托盘上面还是排在最后，拖开了就是单独放
            assert_eq!(to(2400.0), Landing::Dock(2));
            assert_eq!(to(1600.0), Landing::Float);
            assert_eq!(to(1200.0), Landing::Float);
        }
        let to = |center| land(&primary(), 2560, 1.0, &[100.0, 120.0], 80.0, center);
        assert_eq!(
            (to(1900.0), to(2020.0)),
            (Landing::Dock(1), Landing::Dock(2))
        );
        // 那一组空着时，拖回托盘旁边会吸过去
        let alone = |center| land(&primary(), 2560, 1.0, &[], 80.0, center);
        assert_eq!(
            (alone(2010.0), alone(1990.0)),
            (Landing::Dock(0), Landing::Float)
        );
    }

    #[test]
    fn 小岛按重叠配对() {
        let island = |kind, left, right| Island { kind, left, right };
        let old = [
            island(Kind::Main, 0.0, 100.0),
            island(Kind::Plugins, 200.0, 500.0),
        ];
        // 从一组里拖出去一格：大的还是原来那段
        let new = [
            island(Kind::Plugins, 120.0, 220.0),
            island(Kind::Plugins, 300.0, 500.0),
            island(Kind::Main, 0.0, 110.0),
        ];
        assert_eq!(pair(&old, &new), [Some(2), Some(1)]);
        assert_eq!(pair(&new, &old), [None, Some(1), Some(0)]);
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
