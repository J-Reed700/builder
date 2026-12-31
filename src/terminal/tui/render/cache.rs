//! Rendered transcript blocks kept between frames, so scrolling and streaming
//! render only what changed instead of the whole conversation.

use crate::terminal::ui::theme::Theme;
use ratatui::text::Line;
use std::collections::HashMap;
use std::sync::Arc;

pub type Block = Arc<Vec<Line<'static>>>;

/// What every block's look depends on besides its own content.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    width: usize,
    theme: Theme,
    styled: bool,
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
    /// Drop every block when the width, theme or styling differs from last time.
    pub fn prepare(&mut self, width: usize, theme: Theme, styled: bool) {
        let look = Look {
            width,
            theme,
            styled,
        };
        if self.look != Some(look) {
            *self = Self {
                look: Some(look),
                ..Self::default()
            };
        }
    }
}

/// Blocks keyed by a stable monotonic ID and revision counter so cache hits
/// require only an O(1) integer comparison and never clone or deep-compare
/// transcript payloads.
pub struct Blocks<K>(HashMap<K, (u64, Block)>);

impl<K> Default for Blocks<K> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + std::hash::Hash> Blocks<K> {
    pub fn get(
        &mut self,
        id: K,
        revision: u64,
        render: impl FnOnce(&mut Vec<Line<'static>>),
    ) -> Block {
        if let Some((cached_rev, block)) = self.0.get(&id)
            && *cached_rev == revision
        {
            return Arc::clone(block);
        }
        let mut lines = Vec::new();
        render(&mut lines);
        let block = Arc::new(lines);
        self.0.insert(id, (revision, Arc::clone(&block)));
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ui::theme;

    #[test]
    fn a_block_is_rendered_again_only_when_its_revision_or_look_changes() {
        let mut cache = RenderCache::default();
        let mut renders = 0;
        let mut show = |cache: &mut RenderCache, id: u64, rev: u64, text: &str, width| {
            cache.prepare(width, theme::current(), true);
            cache.entries.get(id, rev, |out| {
                renders += 1;
                out.push(Line::from(text.to_owned()));
            });
            renders
        };
        assert_eq!(show(&mut cache, 1, 0, "one", 80), 1);
        assert_eq!(show(&mut cache, 1, 0, "one", 80), 1);
        assert_eq!(show(&mut cache, 1, 1, "two", 80), 2);
        assert_eq!(show(&mut cache, 1, 1, "two", 90), 3);
        assert_eq!(show(&mut cache, 2, 0, "three", 90), 4);
    }
}
