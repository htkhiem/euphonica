/* buffer.rs
 *
 * Copyright 2026 htkhiem2000
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

// Timestamped PCM receive buffer with pull-with-silence semantics. Sorry no DSD.

// Chunks are stamped with server monotonic time; the cpal callback pulls the
// window `[playhead, playhead + frames)` and gaps are zfilled. We mirror
// the snapcast-rs crate's `get_player_chunk_or_silence` here so we can switch
// to it in the future when needed, but for now we'll roll our own minimal version.

// Drift handling is very simple:
// when the chunk being read sits more than `REANCHOR_THRESHOLD_USEC` behind the
// target playhead, skip forward to the schedule (dropping or seeking past the
// stale stretch). Small clock drift is absorbed by the buffer lead (~1s).

use std::collections::VecDeque;

use snapcast_proto::SampleFormat;

/// Re-anchor when the chunk being read is this far behind the target playhead.
const REANCHOR_THRESHOLD_USEC: i64 = 500_000;

/// A decoded PCM chunk stamped with server monotonic time.
struct Chunk {
    /// when this chunk starts, in server-side time
    start_usec: i64,
    data: Vec<u8>,
    read_pos: usize,
}

impl Chunk {
    fn duration_usec(&self, format: &SampleFormat) -> i64 {
        let frame_size = format.frame_size() as i64;
        if frame_size == 0 || format.rate() == 0 {
            return 0;
        }
        self.data.len() as i64 / frame_size * 1_000_000 / format.rate() as i64
    }

    /// Read up to `frames` frames into `output`, returning the number read.
    fn read_frames(&mut self, output: &mut [u8], frames: u32, frame_size: usize) -> u32 {
        if frame_size == 0 {
            // Read nothing
            return 0;
        }
        let available_frames = (self.data.len() - self.read_pos) / frame_size;
        let to_read = (frames as usize)
            .min(available_frames)
            .min(output.len() / frame_size);
        let bytes = to_read * frame_size;
        output[..bytes].copy_from_slice(&self.data[self.read_pos..self.read_pos + bytes]);
        self.read_pos += bytes;
        to_read as u32
    }

    fn has_ended(&self) -> bool {
        self.read_pos >= self.data.len()
    }

    /// Skip forward by `frames` frames, clamped to the chunk end.
    fn seek(&mut self, frames: u32, frame_size: usize) {
        self.read_pos = ((frames as usize) * frame_size).min(self.data.len());
    }

    /// Age relative to server playhead.
    /// Negative age = sent ahead, good but don't play yet
    /// Positive age = behind server playhead. If over 500ms behind, consider hard syncing
    pub fn age(
        &self,
        server_now_usec: i64,
        buffer_ms: i64,
        output_buffer_dac_time_usec: i64,
    ) -> i64 {
        server_now_usec - (self.start_usec + buffer_ms * 1_000 - output_buffer_dac_time_usec)
    }
}

/// Receive buffer: server-stamped PCM chunks in, device-format-agnostic frames
/// out (zero-filled where the schedule is not yet covered).
pub struct SyncBuffer {
    format: SampleFormat,
    chunks: VecDeque<Chunk>,
    buffer_ms: i64,
    last_age_ms: i64,
    hard_sync: bool,
}

impl SyncBuffer {
    pub fn new(format: SampleFormat) -> Self {
        Self {
            format,
            chunks: VecDeque::new(),
            buffer_ms: 1000, // MPD hardcoded this
            last_age_ms: 0,
            hard_sync: true,
        }
    }

    pub fn set_buffer_ms(&mut self, ms: i64) {
        self.buffer_ms = ms;
    }

    pub fn buffer_age_ms(&self) -> i64 {
        self.last_age_ms
    }

    pub fn format(&self) -> SampleFormat {
        self.format
    }

    /// Enqueue a PCM chunk stamped with server monotonic time.
    pub fn push_back(&mut self, start_usec: i64, data: Vec<u8>) {
        // self.received += 1;
        self.chunks.push_back(Chunk {
            start_usec,
            data,
            read_pos: 0,
        });
    }

    /// Pull `frames` frames covering the schedule at `server_now_usec`.
    /// If there are gaps, or we don't have a chunk at buffered locally
    /// that covers `server_now_usec`, write zeros.
    /// This is where we copy snapcast-rs' signature for easy swapping later.
    pub fn get_player_chunk_or_silence(
        &mut self,
        at_server_usec: i64,
        output_buffer_dac_time_usec: i64,
        output: &mut [u8],
        frames: u32,
    ) -> bool {
        if !self.get_player_chunk(at_server_usec, output_buffer_dac_time_usec, output, frames) {
            // buffer got nothing for that server usec => *cricket noise*
            let bytes_to_zfill = (frames as usize)
                .saturating_mul(self.format.frame_size() as usize)
                .min(output.len());
            output[..bytes_to_zfill].fill(0);
            false
        } else {
            true
        }
    }

    fn get_player_chunk(
        &mut self,
        at_server_usec: i64,
        output_buffer_dac_time_usec: i64,
        output: &mut [u8],
        frames: u32,
    ) -> bool {
        let frame_size = self.format.frame_size() as usize;

        // Pop front if already used up
        let _ = self.chunks.pop_front_if(|c| c.has_ended());

        // Simple hard sync: skip all chunks that are wholly in the past,
        // then seek the one straddling the server playhead.
        // Hard-sync occurs when we're over 500ms behind the server, or
        // when the hard_sync flag is set.
        let should_hard_sync: bool;
        if let Some(current) = self.chunks.front() {
            should_hard_sync = self.hard_sync
                || current.age(at_server_usec, self.buffer_ms, output_buffer_dac_time_usec)
                    > REANCHOR_THRESHOLD_USEC;
        } else {
            // No chunk left :( => exit early
            return false;
        }

        if should_hard_sync {
            loop {
                if let Some(c) = self.chunks.front_mut() {
                    let age = c.age(at_server_usec, self.buffer_ms, output_buffer_dac_time_usec);
                    if age >= c.duration_usec(&self.format) {
                        // Chunk is wholly in the past (age > own duration) => drop
                        let _ = self.chunks.pop_front();
                    } else if age <= 0 {
                        // Wholly in the future => leave it :)
                        break;
                    } else {
                        // Straddling => seek to playhead
                        let skip = (self.format.rate() as f64 * age as f64 / 1_000_000.0) as u32;
                        c.seek(skip, frame_size);
                        break;
                    }
                } else {
                    // Entire buffer is behind :(
                    return false;
                }
            }
        }

        let Some(mut curr) = self.chunks.front_mut() else {
            return false;
        };

        // If chunk is ahead of playhead, insert silent frames until then.
        // Don't play ahead of the server playhead as we'd needlessly consume our local buffer that way.
        let last_age = curr.age(at_server_usec, self.buffer_ms, output_buffer_dac_time_usec);
        self.last_age_ms = last_age;
        let silent_frames =
            (((-last_age) as f64
                * self.format.rate() as f64
                / 1_000_000.0) as u32)
                .min(frames);
        let silent_bytes = (silent_frames as usize)
            .saturating_mul(frame_size)
            .min(output.len());
        if silent_bytes > 0 {
            output[..silent_bytes].fill(0);
        }

        // After those silent bytes, do we still need to read anything?
        // (might have completely filled the output buffer with zeros)
        // Note that the below can read _many chunks sequentially_.
        let frames_to_read = frames - silent_frames;
        if frames_to_read > 0 {
            let write_area: &mut [u8] = &mut output[silent_bytes..];
            let mut got = 0u32;
            while got < frames_to_read {
                let offset = (got as usize).saturating_mul(frame_size);
                let n =
                    curr.read_frames(&mut write_area[offset..], frames_to_read - got, frame_size);
                got += n;
                if got < frames_to_read && curr.has_ended() {
                    let _ = self.chunks.pop_front();
                    match self.chunks.front_mut() {
                        Some(next) => curr = next,
                        None => break,
                    }
                }
            }
            // Underrun: zero-fill whatever the server has not delivered yet.
            let got = (got as usize).saturating_mul(frame_size);
            if silent_bytes + got < output.len() {
                output[silent_bytes + got..].fill(0);
            }
        }
        if silent_frames < frames {
            self.hard_sync = false;
        }
        true
    }
}
