//! Message file & image attachment reading under [`Policy`].

use super::policy::{FileError, Policy, show};
use crate::remote::{
    Shared,
    catalog::{resolve_chat_folder, scoped_session},
    error::ApiError,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use builder_core::domain::image::ImageRef;
use serde::Deserialize;
use std::{io::Cursor, sync::Arc};

/// All attachments of one message together.
pub(crate) const ATTACHMENT_LIMIT: usize = 256 * 1024;
const ATTACHMENT_COUNT: usize = 16;

/// Files a user attached to one message, as read under the policy.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Attachments {
    files: Vec<(String, String)>,
    /// Workspace files that are pictures: name and bytes.
    images: Vec<(String, Vec<u8>)>,
}

impl Attachments {
    #[cfg(test)]
    pub(super) fn from_files_for_test(files: Vec<(String, String)>) -> Self {
        Self {
            files,
            images: Vec::new(),
        }
    }

    /// Attach each picture and return its reference, for the user message.
    pub(crate) fn attach_images(&self) -> anyhow::Result<Vec<ImageRef>> {
        self.images
            .iter()
            .map(|(name, bytes)| ImageRef::attach(name, bytes).map_err(anyhow::Error::msg))
            .collect()
    }

    /// The text the model is sent with the turn, never stored as the prompt:
    /// every file under its path, in a code fence longer than any run of
    /// backticks inside it, so the content cannot close its own fence.
    pub(crate) fn context(&self) -> Option<String> {
        if self.files.is_empty() {
            return None;
        }
        let mut blocks = vec!["Files the user attached to their latest message:".to_owned()];
        for (path, content) in &self.files {
            let fence = "`".repeat(longest_backtick_run(content).max(2) + 1);
            blocks.push(format!(
                "[Attached file: {path}]\n{fence}\n{content}\n{fence}"
            ));
        }
        Some(blocks.join("\n\n"))
    }
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

fn too_many_bytes() -> FileError {
    FileError::TooLarge(format!(
        "Attachments may total at most {} KiB",
        ATTACHMENT_LIMIT / 1024
    ))
}

impl Policy {
    /// The files the run is sent with, read under this policy. Nothing is
    /// truncated: a message that would carry more than [`ATTACHMENT_LIMIT`]
    /// bytes in all is refused whole. The cap counts the bytes read from the
    /// disk, before redaction, and the redacted text sent to the model is held
    /// to it as well, because redaction can make text longer.
    pub(super) fn attach(&self, paths: &[String]) -> Result<Attachments, FileError> {
        if paths.len() > ATTACHMENT_COUNT {
            return Err(FileError::Invalid(format!(
                "At most {ATTACHMENT_COUNT} files may be attached to a message"
            )));
        }
        let mut files: Vec<(String, String)> = Vec::new();
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        let (mut raw, mut sent) = (0usize, 0usize);
        for path in paths {
            // Resolve once per path so we never double-resolve before opening.
            let (resolved, inside) = self.resolve(path)?;
            let name = show(&inside);
            // A file named twice is attached, and counted, once.
            if files.iter().any(|(seen, _)| *seen == name)
                || images.iter().any(|(seen, _)| *seen == name)
            {
                continue;
            }
            // The file is opened once: its first bytes say whether it is a
            // picture (by content, not name), and a text file goes on from
            // there.
            let (mut file, inside, size) = self.open_resolved(&resolved, inside)?;
            let head = builder_core::domain::image::sniff(&mut file)?;
            if builder_core::domain::image::media_type(&head).is_some() {
                // A picture goes to the model as a picture, under its own caps.
                builder_core::domain::image::check_size(&name, size)
                    .map_err(FileError::TooLarge)?;
                let bytes = builder_core::domain::image::read_image(&name, &head, file)
                    .map_err(FileError::Invalid)?;
                images.push((name, bytes));
                builder_core::domain::image::check_total(
                    images.iter().map(|(_, b)| b.len() as u64),
                )
                .map_err(FileError::TooLarge)?;
                continue;
            }
            // `read` stops one byte past what is left of the allowance, so a
            // file that does not fit reports itself truncated.
            let left = ATTACHMENT_LIMIT
                .checked_sub(raw)
                .filter(|left| *left > 0)
                .ok_or_else(too_many_bytes)?;
            let read = Self::read_open(file, &inside, size, &head, left)?;
            if read.truncated {
                return Err(too_many_bytes());
            }
            raw = raw.checked_add(read.raw_len).ok_or_else(too_many_bytes)?;
            sent = sent
                .checked_add(read.text.len())
                .ok_or_else(too_many_bytes)?;
            if raw > ATTACHMENT_LIMIT || sent > ATTACHMENT_LIMIT {
                return Err(too_many_bytes());
            }
            files.push((read.path, read.text));
        }
        Ok(Attachments { files, images })
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InlineImage {
    pub(crate) name: String,
    pub(crate) data: String,
}

fn decode_inline_image(image: &InlineImage) -> Result<(String, Vec<u8>), ApiError> {
    let trimmed_name = image.name.trim();
    if trimmed_name.len() > 256 {
        return Err(ApiError::bad_request(
            "Inline image name may have at most 256 bytes",
        ));
    }
    let name = if trimmed_name.is_empty() {
        "image.png".to_owned()
    } else {
        trimmed_name.to_owned()
    };
    let raw = image.data.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request("Inline image data cannot be empty"));
    }
    let b64 = match raw.split_once(',') {
        Some((header, payload))
            if header
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("data:") =>
        {
            if !header.to_ascii_lowercase().contains(";base64") {
                return Err(ApiError::bad_request(
                    "Inline image data URL must be base64-encoded",
                ));
            }
            payload.trim()
        }
        _ => raw,
    };
    let clean: std::borrow::Cow<'_, str> = if b64.bytes().any(|b| b.is_ascii_whitespace()) {
        std::borrow::Cow::Owned(b64.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    } else {
        std::borrow::Cow::Borrowed(b64)
    };
    let decoded = STANDARD
        .decode(clean.as_bytes())
        .or_else(|_| STANDARD_NO_PAD.decode(clean.as_bytes()))
        .map_err(|_| ApiError::bad_request(format!("'{name}' is not valid base64 data")))?;
    let total_len = decoded.len() as u64;
    let mut cursor = Cursor::new(decoded.as_slice());
    let head = builder_core::domain::image::sniff(&mut cursor)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    if builder_core::domain::image::media_type(&head).is_none() {
        return Err(ApiError::bad_request(format!(
            "{name} is not a PNG, JPEG, GIF or WebP image (judged by its content)"
        )));
    }
    builder_core::domain::image::check_size(&name, total_len).map_err(ApiError::too_large)?;
    let bytes = builder_core::domain::image::read_image(&name, &head, cursor)
        .map_err(ApiError::bad_request)?;
    Ok((name, bytes))
}

/// Read the files and inline images a run request attaches. Workspace files
/// belong to the chat's folder: the saved chat's own, or the requested folder
/// for a new one.
pub(crate) async fn load_attachments(
    shared: &Arc<Shared>,
    is_message: bool,
    session: Option<&str>,
    workspace: Option<&str>,
    paths: &[String],
    inline_images: &[InlineImage],
) -> Result<Attachments, ApiError> {
    if paths.is_empty() && inline_images.is_empty() {
        return Ok(Attachments::default());
    }
    if !is_message {
        return Err(ApiError::bad_request(
            "Only a message can carry attachments",
        ));
    }
    let (session, workspace, paths, inline_images) = (
        session.map(str::to_owned),
        workspace.map(str::to_owned),
        paths.to_vec(),
        inline_images.to_vec(),
    );
    shared
        .with_store(move |shared, store| {
            let mut attachments = if paths.is_empty() {
                Attachments::default()
            } else {
                let options = &shared.options;
                let folder = match &session {
                    Some(id) => scoped_session(store, options, id)?.workspace,
                    None => resolve_chat_folder(store, options, workspace.as_deref())?,
                };
                Policy::new(options, &folder)?.attach(&paths)?
            };
            for inline in &inline_images {
                let (name, bytes) = decode_inline_image(inline)?;
                // Validate decoding/fitting immediately so corrupt or bomb images
                // fail before a session is created or locked.
                ImageRef::attach(&name, &bytes).map_err(ApiError::bad_request)?;
                attachments.images.push((name, bytes));
                builder_core::domain::image::check_total(
                    attachments.images.iter().map(|(_, b)| b.len() as u64),
                )
                .map_err(ApiError::too_large)?;
            }
            Ok(attachments)
        })
        .await
}
