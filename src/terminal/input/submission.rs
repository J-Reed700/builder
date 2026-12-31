//! Prompt submission finalization: `@file` expansion, clipboard temp image
//! cleanup, and submitted preview output.

use super::{Composer, buffer, file_picker, layout, screen::Screen};
use crate::terminal::ui::{safe, theme};
use std::io;

impl Composer {
    pub(super) fn finalize_submission(&mut self, mut screen: Screen) -> io::Result<String> {
        let text = self.buffer.content();
        self.cleanup_unsubmitted_clipboard_images(&text);
        let attached_files = self.buffer.attached_files();
        let workspace = self.workspace_dir();
        let expanded = file_picker::expand_attached_files(&workspace, &attached_files);
        screen.clear()?;
        let preview_width = screen.content_width;
        let shown = self.print_submitted_preview(&text, &expanded, preview_width);
        self.remember();
        self.buffer.restore(self.palette.take().unwrap_or_default());
        let text = format!("{text}{}", expanded.appendix);
        self.submitted = Some((text.clone(), shown));
        Ok(text)
    }

    /// How the composer showed `text` if it was the last line sent: a paste or
    /// an attachment as its label, not its contents.
    pub fn shown(&self, text: &str) -> Option<&str> {
        self.submitted
            .as_ref()
            .filter(|(sent, _)| sent == text)
            .map(|(_, shown)| shown.as_str())
    }

    /// Delete any clipboard temp PNGs that were removed from the draft before
    /// submission; submitted ones are handed off to `interactive::images::load`,
    /// which reads and deletes them.
    pub(super) fn cleanup_unsubmitted_clipboard_images(&mut self, submitted_text: &str) {
        for path in self.pending_clipboard_images.drain(..) {
            let needle = path.to_string_lossy();
            if !submitted_text.contains(needle.as_ref()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub(super) fn print_submitted_preview(
        &self,
        text: &str,
        expanded: &file_picker::ExpandedFiles,
        preview_width: usize,
    ) -> String {
        let mut meta = Vec::new();
        if self.buffer.pastes() > 0 {
            meta.push(format!(
                "{} · {} paste {}",
                buffer::size(text.len()),
                self.buffer.pastes(),
                if self.buffer.pastes() == 1 {
                    "block"
                } else {
                    "blocks"
                }
            ));
        }
        if !expanded.attached.is_empty() {
            meta.push(format!(
                "{} {} attached",
                expanded.attached.len(),
                if expanded.attached.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ));
        }
        if self.buffer.images() > 0 {
            meta.push(format!(
                "{} {}",
                self.buffer.images(),
                if self.buffer.images() == 1 {
                    "image"
                } else {
                    "images"
                }
            ));
        }
        let label = meta.join(" · ");
        let visible = self
            .buffer
            .draft
            .atoms
            .iter()
            .map(|atom| atom.display())
            .collect::<String>();
        if crate::terminal::tui::is_active() {
            // User message cards are pushed by the authoritative submission
            // path after image validation, lifecycle hooks, and journal commit
            // so rejected prompts never leave orphan cards in the transcript.
            for warning in &expanded.warnings {
                crate::terminal::tui::out::warning(safe(warning));
            }
            return if label.is_empty() {
                visible
            } else {
                format!("{visible}\n[{label}]")
            };
        }
        let preview = layout::wrap(&visible, preview_width);
        println!(
            "\n  {} {}",
            theme::accent("›"),
            theme::title(&if label.is_empty() {
                "You".into()
            } else {
                format!("You · {label}")
            })
        );
        for line in preview.iter().take(6) {
            println!("    {}", safe(line));
        }
        if preview.len() > 6 {
            println!(
                "    {}",
                theme::muted(&format!(
                    "… {} more lines · full prompt saved",
                    preview.len() - 6
                ))
            );
        }
        for warning in &expanded.warnings {
            eprintln!("    {}", theme::warning(&safe(warning)));
        }
        visible
    }
}
