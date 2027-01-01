use super::buffer::SyncBuffer;
use super::time_provider::TimeProvider;
use std::sync::{Arc, Mutex};

/// A small wrapper struct that's meant to be shared between threads.
/// Its lifetime is that of the AudioStream controller, e.g. it survives
/// across engine generations, connections, formats changes, whatevs.
/// It therefore serves as a stable handle to whatever syncbuffer is latest.
/// Originally this wasn't envisioned but then we wanted to add an FFT backend
/// reading straight from the stream instead of roundtripping via pipewire
/// so there are now multiple stream customers each wanting their own format
/// and living on their own threads, running at their own paces and so on.
#[derive(Default)]
pub struct Tap {
    buffer: Option<SyncBuffer>,
    time: Option<TimeProvider>,
    changed: bool,
}

impl Tap {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::default()))
    }

    pub fn set(&mut self, buffer: Option<SyncBuffer>, time: Option<TimeProvider>) {
        if self.buffer.is_some() != buffer.is_some() {
            self.changed = true;
        } else if let (Some(curr_fmt), Some(next_fmt)) = (
            self.buffer.as_ref().map(|b| b.format()),
            buffer.as_ref().map(|b| b.format()),
        ) {
            self.changed = curr_fmt != next_fmt;
        } else {
            self.changed = false;
        }
        self.buffer = buffer;
        self.time = time;
    }

    /// Returns mutable references to the internal syncbuffer and timeprovider, as well as whether
    /// the new buffer's audio format has changed since the last current() call.
    pub fn current(&mut self) -> (Option<&mut SyncBuffer>, Option<&mut TimeProvider>, bool) {
        let changed = self.changed;
        self.changed = false;
        (self.buffer.as_mut(), self.time.as_mut(), changed)
    }
}
