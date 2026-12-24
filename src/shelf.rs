//! 一条任务栏上的插件格子：各自在哪里，以及用鼠标拖动它们。
//!
//! 只管位置，不管小岛怎么裁。横坐标以任务栏左边为原点，单位是物理像素。

use mini_dock_core::config::{Places, WHOLE};
use windows::{
    UI::Composition::{Compositor, VisualCollection},
    core::Result,
};

use crate::{
    layout::{self, Button, Cell, Landing, MARGIN},
    motion::Spring,
    plugins::Shown,
    tiles::{Painter, Strip},
};

/// 按住之后挪过这么远才算拖动（逻辑像素），免得手一抖就挪了位置
const SLOP: f32 = 4.0;
/// 弹簧按像素判断停没停，透明度要放大了用
const SOLID: f32 = 100.0;

/// 任务栏现在的样子。
pub struct View {
    pub buttons: Vec<Button>,
    pub width: i32,
    pub height: f32,
    pub scale: f32,
    pub split: bool,
    pub dark: bool,
}

#[derive(Default)]
pub struct Shelf {
    pub places: Places,
    /// 次序和插件给的一致
    tiles: Vec<Tile>,
    /// 托盘旁边那一组现在的次序
    docked: Vec<String>,
    drag: Option<Drag>,
}

struct Tile {
    id: String,
    strip: Strip,
    /// 上面画的是什么
    painted: Option<(Shown, bool)>,
    left: Spring,
    fade: Spring,
    /// 应该在哪里，放不下时为空
    slot: Option<f32>,
    /// 插件关掉了，正在淡出
    gone: bool,
}

struct Drag {
    id: String,
    /// 按下时鼠标和格子的中心各在哪里。要在按下那一刻记，等挪过一段再算就会一直差着那一段
    from: f32,
    start: f32,
    center: f32,
    /// 挪得够远，真的在拖了
    moving: bool,
}

impl Tile {
    fn width(&self) -> f32 {
        self.strip.size.0
    }
}

impl Shelf {
    /// 重画有变化的格子。返回是不是要重新排位置。
    pub fn fill(
        &mut self,
        painter: Option<&Painter>,
        all: &[Shown],
        bar: &View,
        compositor: &Compositor,
        children: &VisualCollection,
    ) -> Result<bool> {
        let mut changed = false;
        for tile in &mut self.tiles {
            let gone = all.iter().all(|shown| shown.id != tile.id);
            changed |= gone != tile.gone;
            tile.gone = gone;
        }
        let Some(painter) = painter else {
            return Ok(changed);
        };
        for shown in all {
            let size = (painter.measure(shown, bar.scale)?, bar.height);
            let known = self.tiles.iter().position(|tile| tile.id == shown.id);
            let index = match known {
                Some(index) => index,
                None => {
                    let strip = painter.strip(compositor, size)?;
                    children.InsertAtTop(&strip.sprite)?;
                    self.tiles.push(Tile {
                        id: shown.id.clone(),
                        strip,
                        painted: None,
                        left: Spring::at(0.0),
                        fade: Spring::at(0.0),
                        slot: None,
                        gone: false,
                    });
                    changed = true;
                    self.tiles.len() - 1
                }
            };
            let tile = &mut self.tiles[index];
            if tile.strip.size != size {
                children.Remove(&tile.strip.sprite)?;
                tile.strip = painter.strip(compositor, size)?;
                children.InsertAtTop(&tile.strip.sprite)?;
                tile.painted = None;
                changed = true;
            }
            let want = Some((shown.clone(), bar.dark));
            if tile.painted != want {
                painter.paint(&tile.strip, shown, bar.scale, bar.dark)?;
                tile.painted = want;
            }
        }
        let order = |tile: &Tile| all.iter().position(|shown| shown.id == tile.id);
        self.tiles
            .sort_by_key(|tile| order(tile).unwrap_or(usize::MAX));
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| self.index(&drag.id).is_none())
        {
            self.drag = None;
        }
        Ok(changed)
    }

    /// 扔掉画好的格子。显卡重置之后，旧的不能再用了。
    pub fn forget(&mut self, children: &VisualCollection) {
        for tile in self.tiles.drain(..) {
            let _ = children.Remove(&tile.strip.sprite);
        }
        self.drag = None;
    }

    /// 还在的那一格。
    fn index(&self, id: &str) -> Option<usize> {
        self.tiles
            .iter()
            .position(|tile| tile.id == id && !tile.gone)
    }

    /// 重新排位置，返回要留下哪几段小岛。
    pub fn lay(&mut self, bar: &View) -> Vec<layout::Island> {
        let (width, scale) = (bar.width, bar.scale);
        let drag = self.drag.as_ref().filter(|drag| drag.moving);
        let dragged = drag.and_then(|drag| Some((self.index(&drag.id)?, drag.center)));

        let mut order: Vec<usize> = Vec::new();
        let mut floats: Vec<(usize, f32)> = Vec::new();
        for (index, tile) in self.tiles.iter().enumerate() {
            if tile.gone || dragged.is_some_and(|(own, _)| own == index) {
                continue;
            }
            match self.places.at.get(&tile.id) {
                Some(at) => floats.push((index, *at as f32 / WHOLE as f32 * width as f32)),
                None => order.push(index),
            }
        }
        let rank = |index: &usize| {
            let id = &self.tiles[*index].id;
            let place = self.places.dock.iter().position(|known| known == id);
            place.unwrap_or(usize::MAX)
        };
        order.sort_by_key(rank);
        if let Some((own, center)) = dragged {
            let widths: Vec<f32> = order.iter().map(|i| self.tiles[*i].width()).collect();
            let own_width = self.tiles[own].width();
            match layout::land(&bar.buttons, width, scale, &widths, own_width, center) {
                Landing::Dock(index) => order.insert(index, own),
                Landing::Float => floats.push((own, center)),
            }
        }

        let docked = order.iter().map(|index| (*index, None));
        let all: Vec<(usize, Option<f32>)> = docked
            .chain(floats.iter().map(|(index, at)| (*index, Some(*at))))
            .collect();
        let cell = |(index, at): &(usize, Option<f32>)| Cell {
            width: self.tiles[*index].width(),
            at: *at,
        };
        let cells: Vec<Cell> = all.iter().map(cell).collect();
        let plan = layout::plan(&bar.buttons, width, scale, bar.split, &cells);
        self.docked = order
            .iter()
            .map(|index| self.tiles[*index].id.clone())
            .collect();
        for tile in &mut self.tiles {
            tile.slot = None;
        }
        for ((index, _), left) in all.iter().zip(plan.cells) {
            let tile = &mut self.tiles[*index];
            tile.slot = left;
            if let Some(left) = left {
                tile.left.target = left;
                // 刚出来的直接出现在那里，不要从别处滑过来
                if tile.fade.value == 0.0 {
                    tile.left = Spring::at(left);
                }
            }
        }
        for tile in &mut self.tiles {
            tile.fade.target = if tile.slot.is_some() { SOLID } else { 0.0 };
        }
        if let Some((own, center)) = dragged {
            // 拿在手里的不归弹簧管，跟着鼠标走
            let tile = &mut self.tiles[own];
            tile.left = Spring::at(center - tile.width() * 0.5);
            tile.fade.target = SOLID;
        }
        plan.islands
    }

    /// 鼠标按下。返回按中了没有。
    pub fn press(&mut self, x: f32) -> bool {
        let hit = |tile: &&Tile| {
            let left = tile.left.value;
            tile.slot.is_some() && (left..left + tile.width()).contains(&x)
        };
        self.drag = self.tiles.iter().find(hit).map(|tile| {
            let center = tile.left.value + tile.width() * 0.5;
            Drag {
                id: tile.id.clone(),
                from: x,
                start: center,
                center,
                moving: false,
            }
        });
        self.drag.is_some()
    }

    /// 鼠标按着移动。返回位置要不要重新排。
    pub fn pull(&mut self, x: f32, bar: &View) -> bool {
        let Some(index) = self.drag.as_ref().and_then(|drag| self.index(&drag.id)) else {
            return false;
        };
        let half = self.tiles[index].width() * 0.5 + MARGIN * bar.scale;
        let Some(drag) = &mut self.drag else {
            return false;
        };
        drag.moving |= (x - drag.from).abs() > SLOP * bar.scale;
        let most = (bar.width as f32 - half).max(half);
        drag.center = (drag.start + x - drag.from).clamp(half, most);
        drag.moving
    }

    /// 松手，落到刚才排好的位置。放到了新地方就返回真，这时 `places` 已经改好。
    pub fn release(&mut self, bar: &View) -> bool {
        let Some(drag) = self.drag.take().filter(|drag| drag.moving) else {
            return false;
        };
        let Some(index) = self.index(&drag.id) else {
            return false;
        };
        let Some(left) = self.tiles[index].slot else {
            return false;
        };
        if self.docked.contains(&drag.id) {
            self.places.at.remove(&drag.id);
            // 关着的插件记着原来的次序，下次打开还排得回去
            let mut dock = self.docked.clone();
            let rest = std::mem::take(&mut self.places.dock);
            dock.extend(rest.into_iter().filter(|id| !self.docked.contains(id)));
            self.places.dock = dock;
            return true;
        }
        // 连成一段的几格会互相让一让，都按现在的位置记下来，下次才排得一样
        let mut range = (left, left + self.tiles[index].width());
        let mut run = vec![index];
        loop {
            let touching = self.tiles.iter().enumerate().find_map(|(index, tile)| {
                let (left, right) = (tile.slot?, tile.slot? + tile.width());
                let near = (right - range.0).abs() < 1.0 || (left - range.1).abs() < 1.0;
                let free = !self.docked.contains(&tile.id) && !run.contains(&index);
                (near && free).then_some((index, left, right))
            });
            let Some((index, left, right)) = touching else {
                break;
            };
            run.push(index);
            range = (range.0.min(left), range.1.max(right));
        }
        for index in run {
            let tile = &self.tiles[index];
            let center = tile.slot.unwrap_or_default() + tile.width() * 0.5;
            let at = (center / bar.width as f32 * WHOLE as f32).round();
            self.places.at.insert(tile.id.clone(), at as u32);
        }
        true
    }

    /// 不拖了，回到原来的地方。
    pub fn let_go(&mut self) -> bool {
        self.drag.take().is_some_and(|drag| drag.moving)
    }

    /// 正拿在手里的是哪一格。
    pub fn held(&self) -> Option<&str> {
        let drag = self.drag.as_ref().filter(|drag| drag.moving)?;
        Some(&drag.id)
    }

    /// 某一格现在画在哪里。
    pub fn range(&self, id: &str) -> Option<(&Strip, f32, f32)> {
        let tile = &self.tiles[self.index(id)?];
        Some((&tile.strip, tile.left.value, tile.left.value + tile.width()))
    }

    /// 鼠标能按住的地方。
    pub fn spots(&self) -> Vec<(i32, i32)> {
        let spot = |tile: &Tile| {
            let left = tile.slot?;
            Some((left.round() as i32, (left + tile.width()).round() as i32))
        };
        self.tiles.iter().filter_map(spot).collect()
    }

    /// 任务栏要恢复原样了，全部淡出。
    pub fn leave(&mut self) {
        self.drag = None;
        for tile in &mut self.tiles {
            tile.slot = None;
            tile.fade.target = 0.0;
        }
    }

    pub fn is_moving(&self) -> bool {
        let still = |s: &Spring| s.value == s.target;
        let busy = |tile: &Tile| {
            let finished = tile.gone && tile.fade.value == 0.0;
            finished || !still(&tile.left) || !still(&tile.fade)
        };
        self.tiles.iter().any(busy)
    }

    pub fn step(&mut self, dt: f32, children: &VisualCollection) {
        self.tiles.retain_mut(|tile| {
            tile.left.step(dt);
            let fading = tile.fade.step(dt);
            let keep = fading || !tile.gone;
            if !keep {
                let _ = children.Remove(&tile.strip.sprite);
            }
            keep
        });
    }

    pub fn draw(&self, top: f32) -> Result<()> {
        for tile in &self.tiles {
            // 淡得慢一点，等小岛先展开
            let fade = (tile.fade.value / SOLID).clamp(0.0, 1.0).powi(2);
            tile.strip.place(tile.left.value, top, fade)?;
        }
        Ok(())
    }
}
