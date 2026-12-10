use std::sync::Arc;

/// One display slot across disposable real-time media epochs. Keep only the
/// last successfully painted picture, not an old frame still waiting to draw.
pub(super) struct Presentation<T> {
    pub generation: u64,
    pub shown: Option<Arc<T>>,
    pending: Option<Arc<T>>,
    first_queued: bool,
    pub live: bool,
}

impl<T> Default for Presentation<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            shown: None,
            pending: None,
            first_queued: false,
            live: false,
        }
    }
}

impl<T> Presentation<T> {
    pub fn restart(&mut self) {
        self.generation += 1;
        self.pending = None;
        self.first_queued = false;
        self.live = false;
    }

    pub fn queue(&mut self, generation: u64, picture: T) -> bool {
        // Never replace an unpainted initial keyframe with a delta picture.
        if generation != self.generation || (self.first_queued && !self.live) {
            return false;
        }
        self.first_queued = true;
        self.pending = Some(Arc::new(picture));
        true
    }

    pub fn image(&self, generation: u64) -> Option<Arc<T>> {
        (generation == self.generation)
            .then_some(self.pending.as_ref())
            .flatten()
            .or(self.shown.as_ref())
            .cloned()
    }

    pub fn accepts_input(&self, generation: u64) -> bool {
        generation == self.generation && self.live
    }

    pub fn painted(&mut self, generation: u64, picture: Arc<T>) -> bool {
        if generation != self.generation
            || self
                .shown
                .as_ref()
                .is_some_and(|shown| Arc::ptr_eq(shown, &picture))
        {
            return false;
        }
        // The decoder may have queued a newer picture during the blit. Keep
        // it pending and acknowledge only the picture GDI actually drew.
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &picture))
        {
            self.pending = None;
        }
        self.shown = Some(picture);
        self.live = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_stream_retains_only_the_painted_image_and_fences_old_input_epochs() {
        let mut slot = Presentation::default();
        for previous in [None, Some(13), Some(23)] {
            slot.restart();
            let generation = slot.generation;
            assert_eq!(slot.image(generation).as_deref(), previous.as_ref());
            assert!(!slot.accepts_input(generation));
            assert!(!slot.queue(generation - 1, 100));
            let base = generation * 10;
            assert!(slot.queue(generation, base));
            assert!(
                !slot.queue(generation, base + 1),
                "first picture must paint"
            );
            assert_eq!(slot.image(generation - 1).as_deref(), previous.as_ref());
            let first = slot.image(generation).unwrap();
            assert!(!slot.painted(generation - 1, first.clone()));
            assert!(!slot.live);
            assert!(slot.painted(generation, first));
            assert_eq!(slot.shown.as_deref(), Some(&base));
            assert!(slot.live);
            assert!(slot.queue(generation, base + 2));
            let drawing = slot.image(generation).unwrap();
            assert!(slot.queue(generation, base + 3));
            assert!(slot.painted(generation, drawing));
            assert_eq!(slot.shown.as_deref(), Some(&(base + 2)));
            let next = slot.image(generation).unwrap();
            assert_eq!(*next, base + 3);
            assert!(slot.painted(generation, next));
            assert!(slot.queue(generation, base + 4)); // Never painted.
        }
    }
}
