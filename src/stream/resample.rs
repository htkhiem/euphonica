/* resample.rs
 *
 * Copyright 2026 htkhiemd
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

// Client-side sample-rate conversion for the snapcast sink.
//
// We use a fixed ratio: the stream/device rates are
// constant for the sink's lifetime, and server-side drift is handled by
// SyncBuffer's re-anchoring, not by ratio adjustment here.
//
// Workflow: ask ResamplerWrapper how many stream frames it will
// consume at once (input_frames_needed) -> tell cpal sink to pull
// exactly that many from SyncBuffer -> cpal sink callback sends
// to us here -> we de-interleave to per-channel f32 -> resample ->
// interleave again -> we return the resampled frames to cpal sink.
// TODO: configurable resampling.
//
// Why exact-count pull: with FixedAsync::Output, rubato consumes
// `input_frames_next()` frames per call — converging to
// device_frames·stream_rate/device_rate, with the fractional carry-over kept
// inside the resampler (`last_index`). The SyncBuffer always returns exactly
// the requested frame count (zero-filling whatever the server hasn't
// delivered yet), so arrival is never bursty and pull == consume is both
// possible and necessary. An earlier design pulled ceil(...)+1 "slack" per
// callback into a FIFO: the surplus (~1 frame/callback) accumulated until
// the FIFO overflowed, then dropped one sample per callback forever —
// continuous sample-drop distortion — while also draining the server-lead
// buffer ~0.2% faster than real time.

use rubato::audioadapter_buffers::direct::SequentialSliceOfVecs;
use rubato::{Fft, FixedAsync, Resampler, SincInterpolationParameters};

use super::sink::pcm_to_f32;

/// Convenience wrapper around a rubato resampler instance
/// Create a new one for every stream x output sample rate combo plz.
pub struct ResamplerWrapper {
    /// Built lazily on the first callback: the fixed output chunk size is
    /// the device frames per callback, only known once cpal calls us.
    resampler: Option<Fft<f32>>,
    /// Resampler construction failed (degrade to silence, don't retry+spam).
    construction_failed: bool,
    stream_rate: u32,
    device_rate: u32,
    channels: usize,
    // Scratch reused across callbacks (must not alloc per callback for efficiency)
    per_channel_in: Vec<Vec<f32>>, // deinterleaved stream block = resampler input
    per_channel_out: Vec<Vec<f32>>, // resampler output
}

impl ResamplerWrapper {
    pub fn new(stream_rate: u32, device_rate: u32, channels: usize) -> Self {
        Self {
            resampler: None,
            construction_failed: false,
            stream_rate,
            device_rate,
            channels,
            per_channel_in: (0..channels).map(|_| Vec::new()).collect(),
            per_channel_out: (0..channels).map(|_| Vec::new()).collect(),
        }
    }

    /// Number of stream frames the resampler will consume for one callback
    /// producing `device_frames` output frames. The sink must pull exactly
    /// this many frames from the SyncBuffer per callback.
    /// If the resampler hasn't been initialised yet, calling this will
    /// initialise it.
    pub fn input_frames_needed(&mut self, device_frames: usize) -> usize {
        if device_frames == 0 {
            return 0;
        }
        self.ensure_resampler(device_frames);
        match self.resampler.as_ref() {
            Some(r) => r.input_frames_next(),
            // Still pull some frames even if resampler construction failed to keep
            // advancing the SyncBuffer.
            None => {
                // reverse engineered
                ((device_frames as f64) * (self.stream_rate as f64) / (self.device_rate as f64))
                    .ceil() as usize
                    + 1
            }
        }
    }

    fn ensure_resampler(&mut self, device_frames: usize) {
        if self.resampler.is_some() || self.construction_failed {
            return;
        }
        // Use FFT with fixed output.
        // Why fixed output instead of input? We know beforehand how many frames the CPAL
        // device takes, so we'd like to specify it as chunk size.
        // If fixed input, chunk size will become the number of input frames instead, with
        // the number of output frames determined later, potentially mismatching what the
        // device already expects.
        // Might regret this later lol
        // Uses Blackman-Harris by default just like the manual FFT code in the visualiser
        self.resampler = Fft::new(
            self.stream_rate as usize,
            self.device_rate as usize,
            device_frames,
            self.channels,
            rubato::FixedSync::Output,
        )
        .ok();
        if self.resampler.is_none() {
            self.construction_failed = true;
            eprintln!("[snapcast] resampler construction failed, will return silence");
        }
    }

    /// Convert `pcm` (interleaved stream-format bytes, `frame_size` bytes
    /// per frame, exactly `input_frames_needed()` frames) into `out`
    /// (interleaved device f32, clamped to [-1, 1],
    /// `device_frames * channels` samples).
    pub fn process(
        &mut self,
        pcm: &[u8],
        frame_size: usize,
        bits: u16,
        device_frames: usize,
        out: &mut [f32],
    ) {
        if frame_size == 0 || self.channels == 0 || self.stream_rate == 0 || self.device_rate == 0 {
            out.fill(0.0);
            return;
        }

        self.ensure_resampler(device_frames);
        let Some(resampler) = self.resampler.as_mut() else {
            out.fill(0.0);
            return;
        };
        // Double check if we got the correct number of frames
        // Note to self 1 frame contains all channels
        let expected_n_in = resampler.input_frames_next();
        let in_frames = pcm.len() / frame_size;
        if in_frames != expected_n_in {
            eprintln!(
                "[WARNING] CPAL sink sent the wrong number of frames to resampler, expect audio glitches (expected {}, received {})",
                expected_n_in, in_frames
            );
        }
        // debug_assert_eq!(
        //     in_frames, expected_n_in,
        //     "sink must pull input_frames_needed() frames"
        // );
        let sample_size = frame_size / self.channels;
        for c in 0..self.channels {
            let dst = &mut self.per_channel_in[c];
            dst.clear();
            dst.reserve(expected_n_in);
            // Truncate if longer than expected (will glitch tf out)
            for f in 0..expected_n_in.min(in_frames) {
                let start = f * frame_size + c * sample_size;
                dst.push(pcm_to_f32(&pcm[start..start + sample_size], bits));
            }
            // Zero-fill the tail as a last resort (will glitch tf out)
            dst.resize(expected_n_in, 0.0);
        }

        // TODO: consider dropping resize calls
        for c in 0..self.channels {
            self.per_channel_out[c].resize(device_frames, 0.0);
        }
        let Ok(in_adapter) =
            SequentialSliceOfVecs::new(&self.per_channel_in, self.channels, expected_n_in)
        else {
            eprintln!("[snapcast] resampler input adapter failed");
            out.fill(0.0);
            return;
        };
        let Ok(mut out_adapter) =
            SequentialSliceOfVecs::new_mut(&mut self.per_channel_out, self.channels, device_frames)
        else {
            eprintln!("[snapcast] resampler output adapter failed");
            out.fill(0.0);
            return;
        };
        if let Err(e) = resampler
            .process_into_buffer(&in_adapter, &mut out_adapter, None)
        {
            eprintln!("[snapcast] resampler not resampling: {e}"); // brain not braining
            out.fill(0.0);
            return;
        }
        // Re-interleave to send back to sink
        // Note that the input is now in f32 instead of byte arr
        for f in 0..device_frames {
            for c in 0..self.channels {
                let idx = f * self.channels + c;
                if idx < out.len() {
                    out[idx] = self.per_channel_out[c]
                        .get(f)
                        .copied()
                        .unwrap_or(0.0)
                        .clamp(-1.0, 1.0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S16LE constant (DC) for testing
    fn dc_pcm(frames: usize, value: i16) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            pcm.extend_from_slice(&value.to_le_bytes());
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        pcm
    }

    /// S16LE sine wave
    fn sine_pcm(frames: usize, freq: f64, stream_rate: u32, amp: f64) -> Vec<u8> {
        let dphase = 2.0 * std::f64::consts::PI * freq / stream_rate as f64;
        let mut pcm = Vec::with_capacity(frames * 4);
        let mut phase = 0.0f64;

        for _ in 0..frames {
            let v = (phase.sin() * amp * i16::MAX as f64) as i16;
            phase += dphase;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        pcm
    }

    /// Simulate CPAL driving our resampler
    fn run_callback_pattern(
        conv: &mut ResamplerWrapper,
        channels: usize,
        pcm: &[u8],
        frame_size: usize,
        bits: u16,
        frames_per_cb: usize,
        total_out_frames: usize,
    ) -> Vec<f32> {
        let mut out: Vec<f32> = Vec::with_capacity(total_out_frames * channels);
        let mut pcm_pos = 0usize;
        let mut out_done = 0usize;
        let mut stage = vec![0.0; frames_per_cb * channels];

        while out_done < total_out_frames {
            let in_frames = conv.input_frames_needed(frames_per_cb);
            if (pcm.len() - pcm_pos) / frame_size < in_frames {
                break;
            }
            let chunk = &pcm[pcm_pos..pcm_pos + in_frames * frame_size];
            conv.process(chunk, frame_size, bits, frames_per_cb, &mut stage);
            out.extend_from_slice(&stage);
            pcm_pos += in_frames * frame_size;
            out_done += frames_per_cb;
        }
        out
    }

    /// DC in DC out within tolerance
    fn assert_dc_passthrough(stream_rate: u32, device_rate: u32) {
        let channels = 2;
        let mut conv = ResamplerWrapper::new(stream_rate, device_rate, channels);
        // ~10 ms of device frames per callback, ~1 s total.
        let frames_per_cb = (device_rate / 100) as usize;
        let total_out_frames = device_rate as usize;
        let expected = (i16::MAX / 2) as f32 / i16::MAX as f32;
        // Enough input for the whole run plus some slack for the lazy resampler init
        let in_frames_total =
            (total_out_frames as f64 * stream_rate as f64 / device_rate as f64) as usize + 4096;
        let pcm = dc_pcm(in_frames_total, i16::MAX / 2); // ≈ +0.5 full scale
        let all_out = run_callback_pattern(
            &mut conv,
            channels,
            &pcm,
            4,
            16,
            frames_per_cb,
            total_out_frames,
        );
        // Check the middle region only. The first & last 20% may have artefacts
        // (impulse stuff, go read audiosciencereview more)
        let lo = (all_out.len() / 5 / channels) * channels;
        let hi = lo + (all_out.len() * 3 / 5 / channels) * channels;
        for &s in &all_out[lo..hi] {
            assert!(s.is_finite(), "non-finite sample from resampler");
            assert!(
                (s - expected).abs() < 0.02,
                "{stream_rate}→{device_rate}: sample {s} far from DC {expected}"
            );
        }
    }

    #[test]
    fn converter_44100_to_48000() {
        assert_dc_passthrough(44100, 48000);
    }

    #[test]
    fn converter_48000_to_44100() {
        assert_dc_passthrough(48000, 44100);
    }

    #[test]
    fn converter_96000_to_48000() {
        assert_dc_passthrough(96000, 48000);
    }

    /// Off-by-one error check
    /// My first attempt had loud distortion at high freqs due to the sink
    /// pulling in the wrong number of frames (+1 extra).
    /// This test sends in 10 s of 1 kHz sine at half scale volume. In the
    /// last 5 s the output must still be a clean sine. We detect distortions
    /// as a slope exceeding the steepest possible sample-to-sample slope
    /// which is Ax2PIxf/fs_out ~= 0.065. Even 1 frame extra or lacking will
    /// distort the signal past that.
    #[test]
    fn converter_no_drop_artifacts_long_run() {
        let stream_rate = 44100u32;
        let device_rate = 48000u32;
        let channels = 2;
        let frames_per_cb = (device_rate / 100) as usize; // 10 ms
        let mut conv = ResamplerWrapper::new(stream_rate, device_rate, channels);
        // + slack for resampler init
        let in_frames_total = (stream_rate as usize) * 10 + 4096;
        let pcm = sine_pcm(in_frames_total, 1000.0, stream_rate, 0.5);
        let total_out_frames = (device_rate as usize) * 10;
        let out = run_callback_pattern(
            &mut conv,
            channels,
            &pcm,
            4,
            16,
            frames_per_cb,
            total_out_frames,
        );
        assert!(out.len() >= total_out_frames * channels, "short run");
        // Last 5 s, left ch
        let win = (device_rate as usize) * 5 * channels;
        let left: Vec<f32> = out[out.len() - win..]
            .iter()
            .step_by(channels)
            .copied()
            .collect();
        let max_slope = 0.5 * 2.0 * std::f64::consts::PI * 1000.0 / device_rate as f64;
        let mut max_delta = 0.0f32;
        let mut peak = 0.0f32;
        for w in left.windows(2) {
            max_delta = max_delta.max((w[1] - w[0]).abs());
        }
        for &s in &left {
            peak = peak.max(s.abs());
        }
        assert!(peak > 0.4, "signal collapsed (peak {peak})");
        assert!(
            max_delta < (max_slope as f32) * 1.5,
            "drop artifacts: max|delta| {max_delta:.4} exceeds max clean sine slope {max_slope:.4}"
        );
    }
}
