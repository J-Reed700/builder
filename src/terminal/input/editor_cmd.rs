//! External `$EDITOR` drafting (`Ctrl+G`), direct clipboard paste (`Ctrl+V`),
//! and inline image preview caching for [`Composer`].

use super::{Composer, ComposerPoll, buffer, clipboard, is_plain_terminal, screen::Screen};
use crate::terminal::ui::image_render::{ImageCapabilities, ImagePreview};
use crossterm::event::Event;
use std::{
    fs::OpenOptions,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

impl Composer {
    pub(super) fn cache_image_preview(&mut self, path: &Path) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > builder_core::domain::image::MAX_IMAGE_BYTES {
            return;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let name = path.file_name().map_or_else(
            || "image.png".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        let caps = ImageCapabilities::detect(io::stdout().is_terminal(), is_plain_terminal(false));
        if let Ok(preview) = ImagePreview::from_bytes(&name, &bytes, caps) {
            if self.image_previews.len() >= 4 {
                self.image_previews.remove(0);
            }
            self.image_previews.push(preview);
        }
    }

    pub(super) fn read_clipboard_into_draft(
        &mut self,
        screen: &mut Screen,
        status: &str,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<()> {
        self.note = "Reading clipboard directly…".into();
        self.draw_frame(screen, status, poll.has_pending_completion())?;
        match clipboard::read(buffer::MAX_INPUT_BYTES - self.buffer.draft.bytes) {
            Ok(text) if text.is_empty() => match clipboard::read_image_clipboard() {
                Ok(Some(img)) => {
                    self.completion = 0;
                    self.menu_dismissed = false;
                    let temp_path = img.path;
                    self.note =
                        match self
                            .buffer
                            .insert_image(img.raw_token, img.width, img.height, true)
                        {
                            Ok(label) => {
                                self.cache_image_preview(&temp_path);
                                self.pending_clipboard_images.push(temp_path);
                                format!("{label} pasted · enter to send · ^Z undo")
                            }
                            Err(error) => {
                                let _ = std::fs::remove_file(temp_path);
                                error.into()
                            }
                        };
                }
                Ok(None) => {
                    self.note = "Clipboard is empty or contains no text".into();
                }
                Err(error) => self.note = error.to_string(),
            },
            Ok(text) => {
                self.handle_with(Event::Paste(text), screen.content_width, poll);
            }
            Err(error) => self.note = error.to_string(),
        }
        self.draw_frame(screen, status, poll.has_pending_completion())
    }

    pub(super) fn open_external_editor(
        &mut self,
        mut screen: Screen,
        status: &str,
        poll: &mut dyn ComposerPoll,
    ) -> io::Result<Screen> {
        let original = self.buffer.content();
        let edited = {
            let _ext = crate::terminal::tui::suspend_for_external();
            run_external_editor(&original)
        };
        match edited {
            Ok(Some(updated)) => {
                if let Err(err) = self.buffer.replace_all(&updated, updated.len() > 16 * 1024) {
                    self.note = err.into();
                } else {
                    self.history_index = None;
                    self.note = "Draft updated from external editor · ^Z undo".into();
                }
            }
            Ok(None) => {
                self.note = "Draft unchanged".into();
            }
            Err(err) => {
                self.note = format!("External editor failed: {err}");
            }
        }
        self.draw_frame(&mut screen, status, poll.has_pending_completion())?;
        Ok(screen)
    }
}

struct TempDraftFile {
    path: PathBuf,
}

impl Drop for TempDraftFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn resolve_editor_command() -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".to_owned()
            } else {
                "vi".to_owned()
            }
        });
    shell_words::split(&raw).unwrap_or_else(|_| vec![raw])
}

fn run_external_editor(initial: &str) -> io::Result<Option<String>> {
    let parts = resolve_editor_command();
    let Some((program, args)) = parts.split_first() else {
        return Err(io::Error::other("No external editor configured"));
    };
    let path = std::env::temp_dir().join(format!("builder-draft-{}.md", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options.open(&path)?;
        file.write_all(initial.as_bytes())?;
        file.flush()?;
    }
    let _guard = TempDraftFile { path: path.clone() };

    let status = Command::new(program).args(args).arg(&path).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "editor exited with status {status}"
        )));
    }
    let mut edited = String::new();
    std::fs::File::open(&path)?
        .take(buffer::MAX_INPUT_BYTES as u64 + 1)
        .read_to_string(&mut edited)?;
    if edited.len() > buffer::MAX_INPUT_BYTES {
        return Err(io::Error::other("Edited draft exceeds the 4 MiB limit"));
    }
    // Strip a single trailing newline editors append when the original lacked one.
    if !initial.ends_with('\n') && edited.ends_with('\n') {
        edited.pop();
        if edited.ends_with('\r') {
            edited.pop();
        }
    }
    if edited == initial {
        Ok(None)
    } else {
        Ok(Some(edited))
    }
}
