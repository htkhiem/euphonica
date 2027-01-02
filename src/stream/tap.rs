use snapcast_proto::{SampleFormat, Timeval};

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
    time: TimeProvider,
    changed: bool,
}

impl Tap {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::default()))
    }

    pub fn reinit_to_format(&mut self, format: Option<SampleFormat>, lead_ms: Option<i64>) -> bool {
        if let Some(format) = format {
            let changed =
                self.buffer.is_none() || self.buffer.as_ref().is_some_and(|b| b.format() == format);
            if changed {
                let mut buffer = SyncBuffer::new(format);

                if let Some(ms) = lead_ms {
                    buffer.set_buffer_ms(ms);
                }
                self.buffer = Some(buffer);
            }
            self.changed = changed;
            changed
        } else {
            // Given no format to signal playback stoppage n stuff, yank buffer
            self.buffer = None;
            false // going from anything to "no buffer" does not cause a reinit as we'll continue to fill silence
        }
    }

    /// Returns mutable references to the internal syncbuffer and timeprovider, as well as whether
    /// the new buffer's audio format has changed since the last current() call.
    pub fn current(&mut self) -> (Option<&mut SyncBuffer>, &mut TimeProvider, bool) {
        let changed = self.changed;
        self.changed = false;
        (self.buffer.as_mut(), &mut self.time, changed)
    }

    /// No-op if not currently holding a SyncBuffer
    pub fn push_back(&mut self, ts: i64, data: Arc<Vec<u8>>) {
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.push_back(ts, data);
        }
    }

    /// No-op if not currently holding a SyncBuffer
    pub fn set_buffer_ms(&mut self, ms: i64) {
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.set_buffer_ms(ms);
        }
    }
    pub fn buffer_age_ms(&self) -> Option<i64> {
        self.buffer.as_ref().map(|b| b.buffer_age_ms())
    }
    pub fn diff_to_server_usec(&self) -> i64 {
        self.time.diff_to_server_usec()
    }
    pub fn calculate_diff(&mut self, c2s: &Timeval, s2c: &Timeval) {
        self.time.calculate_diff(c2s, s2c);
    }
    pub fn format(&self) -> Option<SampleFormat> {
        self.buffer.as_ref().map(|b| b.format())
    }
    pub fn get_player_chunk_or_silence(
        &mut self,
        at_server_usec: i64,
        output_buffer_dac_time_usec: i64,
        output: &mut [u8],
        frames: u32,
    ) -> bool {
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.get_player_chunk_or_silence(
                at_server_usec,
                output_buffer_dac_time_usec,
                output,
                frames,
            )
        } else {
            // Outermost silence filler: no buffer to begin with
            output.fill(0);
            false
        }
    }
}
