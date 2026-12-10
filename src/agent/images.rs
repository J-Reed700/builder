//! Pictures on user messages: loaded into a request, or replaced by a text
//! marker once the model's server has refused them.
use super::{Agent, AgentEvent};
use anyhow::Result;
use builder_core::domain::image::ImageRepository;
use builder_core::{
    domain::image::{MAX_REQUEST_IMAGE_BYTES, MAX_REQUEST_IMAGES, RequestBudget},
    domain::protocol::Message,
    store::Store,
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

/// The (server, model) pairs that refused images this session. Per agent, so
/// a refusal by one model never silences another, and it is gone with the
/// agent.
#[derive(Debug, Default)]
pub struct ImageRefusals {
    refused: Mutex<HashSet<(String, String)>>,
}

/// What `request_notes::Shown` remembers of the two notices a request can
/// carry about its pictures.
const LOST_NOTICE: &str = "images lost";
const OMITTED_NOTICE: &str = "images omitted";

impl<P> Agent<P> {
    fn image_key(&self) -> (String, String) {
        (self.profile.endpoint_key(), self.profile.model.clone())
    }

    /// Whether this server and model has refused images.
    pub fn images_refused(&self) -> bool {
        self.image_refusals
            .refused
            .lock()
            .expect("image refusal set poisoned")
            .contains(&self.image_key())
    }

    /// Remember a refusal; `true` the first time, when the user is told.
    pub(super) fn refuse_images(&self) -> bool {
        self.image_refusals
            .refused
            .lock()
            .expect("image refusal set poisoned")
            .insert(self.image_key())
    }

    /// Once images are refused, a message sends each as its marker instead.
    fn mark_refused_images(&self, messages: &mut [Message]) {
        if self.images_refused() {
            for message in messages.iter_mut().filter(|m| !m.images.is_empty()) {
                *message = message.without_images();
            }
        }
    }
}

impl<P> Agent<P> {
    /// Read the bytes behind the image references of a request about to be
    /// sent, once the server has not refused images: after a refusal each is
    /// its marker. At most [`MAX_REQUEST_IMAGES`] images and
    /// [`MAX_REQUEST_IMAGE_BYTES`] go, newest first; an older one is sent as
    /// `[earlier image omitted: NAME]`. A blob that is missing, or whose
    /// SHA-256 no longer matches, is sent as `[image no longer stored: NAME]`: one
    /// lost picture never fails a request. Each of the two is said once per
    /// server and model.
    pub(super) fn load_images(
        &self,
        store: &Store,
        messages: &mut [Message],
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<()> {
        self.mark_refused_images(messages);
        let mut budget = RequestBudget::default();
        let (mut lost, mut omitted) = (0usize, 0usize);
        for message in messages.iter_mut().rev().filter(|m| !m.images.is_empty()) {
            let mut markers = Vec::new();
            let mut kept = Vec::new();
            for mut image in std::mem::take(&mut message.images).into_iter().rev() {
                if !budget.fits(&image) {
                    markers.push(image.omitted_marker());
                    omitted += 1;
                } else if let Some(data) = store.image_data(&image)? {
                    // Only a picture that is really sent uses up the budget.
                    budget.spend(&image);
                    image.data = Some(Arc::new(data));
                    kept.push(image);
                } else {
                    markers.push(image.unavailable_marker());
                    lost += 1;
                }
            }
            kept.reverse();
            markers.reverse();
            message.images = kept;
            if !markers.is_empty() {
                markers.extend(message.content.take());
                message.content = Some(markers.join("\n"));
            }
        }
        let key = self.image_key();
        if lost > 0 && self.notes_shown.first_time(&key, LOST_NOTICE) {
            emit(AgentEvent::MemoryNotice(format!(
                "{lost} attached image(s) are missing from the session store or damaged; sending [image no longer stored: NAME] in their place"
            )));
        }
        if omitted > 0 && self.notes_shown.first_time(&key, OMITTED_NOTICE) {
            emit(AgentEvent::MemoryNotice(format!(
                "A request carries at most {MAX_REQUEST_IMAGES} images and {} MiB of them; {omitted} earlier image(s) are sent as [earlier image omitted: NAME]",
                MAX_REQUEST_IMAGE_BYTES / (1024 * 1024)
            )));
        }
        Ok(())
    }
}

pub(super) fn refusal_notice(model: &str) -> AgentEvent {
    let model: String = model.chars().filter(|c| !c.is_control()).collect();
    AgentEvent::MemoryNotice(format!(
        "{model} does not accept images; sending them as text markers for the rest of this session"
    ))
}
