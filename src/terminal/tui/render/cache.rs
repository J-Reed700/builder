//! Rendered transcript blocks kept between frames, so scrolling and streaming
//! render only what changed instead of the whole conversation.

use crate::terminal::tui::state::{AssistantSegment, TranscriptEntry};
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
    /// User messages and system cards, by entry.
    pub entries: Blocks<usize, TranscriptEntry>,
    /// Parts of an assistant turn, by entry and segment.
    pub segments: Blocks<(usize, usize), AssistantSegment>,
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

/// Blocks kept with a copy of the content they were rendered from. Comparing
/// that copy means no edit to the transcript has to remember to invalidate.
pub struct Blocks<K, T>(HashMap<K, (T, Block)>);

impl<K, T> Default for Blocks<K, T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + std::hash::Hash, T: Clone + PartialEq> Blocks<K, T> {
    pub fn get(
        &mut self,
        key: K,
        source: &T,
        render: impl FnOnce(&mut Vec<Line<'static>>),
    ) -> Block {
        if let Some((rendered_from, block)) = self.0.get(&key)
            && rendered_from == source
        {
            return Arc::clone(block);
        }
        let mut lines = Vec::new();
        render(&mut lines);
        let block = Arc::new(lines);
        self.0.insert(key, (source.clone(), Arc::clone(&block)));
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ui::theme;

    #[test]
    fn a_block_is_rendered_again_only_when_its_content_or_look_changes() {
        let mut cache = RenderCache::default();
        let mut renders = 0;
        let mut show = |cache: &mut RenderCache, text: &str, width| {
            cache.prepare(width, theme::current(), true);
            let entry = TranscriptEntry::User { text: text.into() };
            cache.entries.get(0, &entry, |out| {
                renders += 1;
                out.push(Line::from(text.to_owned()));
            });
            renders
        };
        assert_eq!(show(&mut cache, "one", 80), 1);
        assert_eq!(show(&mut cache, "one", 80), 1);
        assert_eq!(show(&mut cache, "two", 80), 2);
        assert_eq!(show(&mut cache, "two", 90), 3);
    }
}
