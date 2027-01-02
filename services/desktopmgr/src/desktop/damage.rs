use super::Desktop;
use alloc::vec::Vec;
use windward_protocol::window::Bounds;

#[derive(Default)]
pub(crate) struct Damage {
    pub(super) origin: i32,
    pub(super) top: i32,
    columns: usize,
    width: u32,
    height: u32,
    tiles: Vec<u64>,
    stack: Vec<(u64, Bounds)>,
    background: Option<usize>,
    notice: Option<u64>,
}

impl Damage {
    pub(super) fn reset(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.columns = width.div_ceil(64) as usize;
        self.tiles.resize(
            (self.columns * height.div_ceil(64) as usize).div_ceil(64),
            0,
        );
        self.tiles.fill(u64::MAX);
    }

    pub(crate) fn mark(&mut self, rect: Bounds) {
        let screen = Bounds {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        let Some(rect) = rect.intersection(screen) else {
            return;
        };
        let left = rect.x as usize / 64;
        let right = (rect.x as usize + rect.width as usize - 1) / 64;
        let bottom = (rect.y as usize + rect.height as usize - 1) / 64;
        for y in rect.y as usize / 64..=bottom {
            let first = y * self.columns + left;
            let last = y * self.columns + right;
            let words = &mut self.tiles[first / 64..=last / 64];
            for (index, bits) in words.iter_mut().enumerate() {
                let base = (first / 64 + index) * 64;
                let lo = first.saturating_sub(base);
                let hi = (last - base).min(63);
                *bits |= (u64::MAX << lo) & (u64::MAX >> (63 - hi));
            }
        }
    }

    pub(super) fn layout(&mut self, desktop: &Desktop) {
        let background = desktop
            .background
            .as_ref()
            .map(|b| b.pixels.as_ptr() as usize);
        let notice = desktop.notice.as_ref().map(|n| n.0);
        if self.background != background || self.notice != notice {
            self.tiles.fill(u64::MAX);
            self.background = background;
            self.notice = notice;
        }
        let next: Vec<_> = desktop
            .windows
            .iter()
            .filter(|w| !w.minimized && w.buffers.image().is_some())
            .map(|w| {
                (
                    w.id,
                    Bounds {
                        x: w.bounds.x.saturating_sub(self.origin),
                        y: w.bounds.y.saturating_sub(self.top),
                        ..w.bounds
                    },
                )
            })
            .collect();
        let old = core::mem::replace(&mut self.stack, next);
        for &(id, rect) in &old {
            if !self.stack.contains(&(id, rect)) {
                self.mark(rect);
            }
        }
        let mut previous = Vec::<usize>::with_capacity(self.stack.len());
        for i in 0..self.stack.len() {
            let entry = self.stack[i];
            let Some(index) = old.iter().position(|&p| p == entry) else {
                self.mark(entry.1);
                continue;
            };
            for &earlier in &previous {
                if earlier > index
                    && let Some(overlap) = entry.1.intersection(old[earlier].1)
                {
                    self.mark(overlap);
                }
            }
            previous.push(index);
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.tiles.iter().any(|bits| *bits != 0)
    }

    pub(super) fn draw(&mut self, mut compose: impl FnMut(Bounds)) {
        for (index, word) in self.tiles.iter_mut().enumerate() {
            while *word != 0 {
                let tile = index * 64 + word.trailing_zeros() as usize;
                let x = (tile % self.columns * 64) as u32;
                let y = (tile / self.columns * 64) as u32;
                if y < self.height {
                    compose(Bounds {
                        x: x as i32,
                        y: y as i32,
                        width: 64.min(self.width - x),
                        height: 64.min(self.height - y),
                    });
                }
                *word &= *word - 1;
            }
        }
    }
}
