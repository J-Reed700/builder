//! Rendered transcript blocks kept in a bounded LRU cache between frames,
//! paired with an `O(log N)` Fenwick-tree (`HeightIndex`) line-offset index so
//! scrolling and streaming jump straight to visible rows without `O(N)` scans.

use crate::terminal::tui::markdown_lines::StyledLine;
use crate::terminal::ui::theme::Theme;
use std::collections::HashMap;
use std::sync::Arc;

pub type Block = Arc<Vec<StyledLine>>;

/// Maximum blocks retained per cache map before evicting the least-recently
/// used entries. Generous enough to keep large active transcripts O(1) hot
/// while capping memory in 10k+ turn sessions.
pub const MAX_CACHED_BLOCKS: usize = 2048;

/// What every block's look depends on besides its own content.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    width: usize,
    theme: Theme,
    styled: bool,
    split_diff: bool,
    heatmap_rev: u64,
}

#[derive(Default)]
pub struct RenderCache {
    look: Option<Look>,
    /// User messages and system cards, keyed by monotonic `(entry_id, revision)`.
    pub entries: Blocks<u64>,
    /// Parts of an assistant turn, keyed by monotonic `((entry_id, segment_id), revision)`.
    pub segments: Blocks<(u64, u64)>,
}

impl RenderCache {
    /// Drop every block when the width, theme, styling, diff layout, or review
    /// heatmap revision differs from last time.
    pub fn prepare(
        &mut self,
        width: usize,
        theme: Theme,
        styled: bool,
        split_diff: bool,
        heatmap_rev: u64,
    ) {
        let look = Look {
            width,
            theme,
            styled,
            split_diff,
            heatmap_rev,
        };
        if self.look != Some(look) {
            *self = Self {
                look: Some(look),
                ..Self::default()
            };
        }
    }
}

struct CachedEntry {
    revision: u64,
    last_used: u64,
    block: Block,
}

/// Bounded LRU block cache keyed by a stable monotonic ID and revision counter
/// so cache hits require only an `O(1)` integer comparison and never clone or
/// deep-compare transcript payloads.
pub struct Blocks<K> {
    map: HashMap<K, CachedEntry>,
    clock: u64,
    capacity: usize,
}

impl<K> Default for Blocks<K> {
    fn default() -> Self {
        Self::with_capacity(MAX_CACHED_BLOCKS)
    }
}

impl<K> Blocks<K> {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            clock: 0,
            capacity: capacity.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl<K: Eq + std::hash::Hash + Clone> Blocks<K> {
    pub fn get(
        &mut self,
        id: K,
        revision: u64,
        render: impl FnOnce(&mut Vec<StyledLine>),
    ) -> Block {
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        if let Some(entry) = self.map.get_mut(&id)
            && entry.revision == revision
        {
            entry.last_used = stamp;
            return Arc::clone(&entry.block);
        }
        let mut lines = Vec::new();
        render(&mut lines);
        let block = Arc::new(lines);
        if self.map.len() >= self.capacity && !self.map.contains_key(&id) {
            self.evict_lru();
        }
        self.map.insert(
            id,
            CachedEntry {
                revision,
                last_used: stamp,
                block: Arc::clone(&block),
            },
        );
        block
    }

    fn evict_lru(&mut self) {
        // Evict the oldest 1/8th batch (at least 1) so eviction is amortized O(1).
        let to_evict = (self.capacity / 8).max(1).min(self.map.len());
        if to_evict == 1 {
            if let Some(oldest_key) = self
                .map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                self.map.remove(&oldest_key);
            }
            return;
        }
        let mut stamps: Vec<u64> = self.map.values().map(|e| e.last_used).collect();
        let (_, nth, _) = stamps.select_nth_unstable(to_evict - 1);
        let cutoff = *nth;
        let mut removed = 0;
        self.map.retain(|_, entry| {
            if entry.last_used <= cutoff && removed < to_evict {
                removed += 1;
                false
            } else {
                true
            }
        });
    }
}

/// Fenwick tree (Binary Indexed Tree) storing block heights for `O(log N)`
/// prefix-sum queries and `O(log N)` line-to-block binary lifting.
#[derive(Clone, Debug, Default)]
pub struct HeightIndex {
    heights: Vec<usize>,
    /// 1-indexed Binary Indexed Tree of block heights.
    bit: Vec<usize>,
    total: usize,
}

impl HeightIndex {
    /// Build a Fenwick height index over `heights` in `O(N)` time.
    pub fn from_heights(heights: Vec<usize>) -> Self {
        let n = heights.len();
        let mut bit = vec![0usize; n + 1];
        let mut total = 0usize;
        for (i, &h) in heights.iter().enumerate() {
            total += h;
            let idx = i + 1;
            bit[idx] += h;
            let parent = idx + (idx & idx.wrapping_neg());
            if parent <= n {
                bit[parent] += bit[idx];
            }
        }
        Self {
            heights,
            bit,
            total,
        }
    }

    pub fn len(&self) -> usize {
        self.heights.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }

    /// Total line count across all blocks in `O(1)`.
    pub fn total(&self) -> usize {
        self.total
    }

    /// Update block `idx`'s height in `O(log N)`.
    pub fn update(&mut self, idx: usize, new_height: usize) {
        let Some(slot) = self.heights.get_mut(idx) else {
            return;
        };
        let old = *slot;
        if old == new_height {
            return;
        }
        *slot = new_height;
        self.total = self.total - old + new_height;
        let mut i = idx + 1;
        let n = self.heights.len();
        while i <= n {
            self.bit[i] = self.bit[i] - old + new_height;
            i += i & i.wrapping_neg();
        }
    }

    /// Sum of heights of blocks `0..count` in `O(log N)`.
    pub fn prefix_sum(&self, count: usize) -> usize {
        let mut i = count.min(self.heights.len());
        let mut sum = 0;
        while i > 0 {
            sum += self.bit[i];
            i -= i & i.wrapping_neg();
        }
        sum
    }

    /// Locate which block owns global 0-based `line_index` and the offset
    /// within that block in `O(log N)` using Fenwick binary lifting.
    ///
    /// Returns `None` when `line_index >= self.total()`.
    pub fn find_line(&self, line_index: usize) -> Option<(usize, usize)> {
        if line_index >= self.total || self.heights.is_empty() {
            return None;
        }
        let n = self.heights.len();
        let mut pos = 0usize;
        let mut acc = 0usize;
        // Highest power of 2 <= n.
        let mut step = 1usize << (usize::BITS - 1 - n.leading_zeros());
        while step > 0 {
            let next = pos + step;
            if next <= n && acc + self.bit[next] <= line_index {
                pos = next;
                acc += self.bit[next];
            }
            step >>= 1;
        }
        // `pos` is the 0-based index of the first block whose cumulative sum > line_index.
        // Skip any zero-height blocks just in case.
        while pos < n && self.heights[pos] == 0 {
            pos += 1;
        }
        (pos < n).then_some((pos, line_index - acc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ui::theme;
    use ratatui::text::Line;

    #[test]
    fn a_block_is_rendered_again_only_when_its_revision_or_look_changes() {
        let mut cache = RenderCache::default();
        let mut renders = 0;
        let mut show = |cache: &mut RenderCache, id: u64, rev: u64, text: &str, width| {
            cache.prepare(width, theme::current(), true, false, 0);
            cache.entries.get(id, rev, |out| {
                renders += 1;
                out.push(StyledLine::plain(Line::from(text.to_owned())));
            });
            renders
        };
        assert_eq!(show(&mut cache, 1, 0, "one", 80), 1);
        assert_eq!(show(&mut cache, 1, 0, "one", 80), 1);
        assert_eq!(show(&mut cache, 1, 1, "two", 80), 2);
        assert_eq!(show(&mut cache, 1, 1, "two", 90), 3);
        assert_eq!(show(&mut cache, 2, 0, "three", 90), 4);
    }

    #[test]
    fn lru_eviction_caps_cache_size_and_keeps_hot_blocks() {
        let mut blocks: Blocks<u64> = Blocks::with_capacity(4);
        let mut builds = 0;
        for id in 0..4 {
            blocks.get(id, 0, |out| {
                builds += 1;
                out.push(StyledLine::plain(Line::from(format!("b{id}"))));
            });
        }
        // Touch id=0 so id=1 becomes the least recently used.
        blocks.get(0, 0, |_| builds += 1);
        assert_eq!(builds, 4);
        // Insert id=4 -> evicts id=1, keeping id=0 hot.
        blocks.get(4, 0, |out| {
            builds += 1;
            out.push(StyledLine::plain(Line::from("b4")));
        });
        assert_eq!(blocks.len(), 4);
        blocks.get(0, 0, |_| builds += 1);
        assert_eq!(builds, 5, "hot block id=0 should still be cached");
    }

    #[test]
    fn fenwick_height_index_matches_linear_lookup_across_thousands_of_blocks() {
        let heights: Vec<usize> = (0..2500).map(|i| (i * 7) % 13).collect();
        let mut idx = HeightIndex::from_heights(heights.clone());
        let mut expected_total: usize = heights.iter().sum();
        assert_eq!(idx.total(), expected_total);

        // Mutate a few heights dynamically and verify O(log N) update parity.
        let mut expected_heights = heights;
        for (slot, new_h) in [(0, 5), (42, 0), (1234, 19), (2499, 3)] {
            expected_total = expected_total - expected_heights[slot] + new_h;
            expected_heights[slot] = new_h;
            idx.update(slot, new_h);
        }
        assert_eq!(idx.total(), expected_total);

        // Verify every line offset maps to the exact same (block, offset) as linear scan.
        let mut cursor = 0usize;
        for (block_idx, &h) in expected_heights.iter().enumerate() {
            assert_eq!(idx.prefix_sum(block_idx), cursor);
            for off in 0..h {
                assert_eq!(
                    idx.find_line(cursor + off),
                    Some((block_idx, off)),
                    "mismatch at global line {}",
                    cursor + off
                );
            }
            cursor += h;
        }
        assert_eq!(idx.find_line(expected_total), None);
    }
}
