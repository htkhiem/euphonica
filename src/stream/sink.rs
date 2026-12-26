/* sink.rs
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

// CPAL playback sink
//
// Wiring mirrors the reference `snapclient-rs` crate:
// - cpal callback pulls from `SyncBuffer` via `get_player_chunk_or_silence`,
//   with `server_now` estimated by adding the base diff between server time
//   and client time (both counting from their respective boots). Said base
//   diff is calculated during time syncs by TimeProvider.
// - Output selection: the sink plays through a user-selected system audio host
//   (as exposed by CPAL) on a user-selected device; an unresolvable/empty
//   selection falls back to defaults (we'll update config too the UI and underlying
//   playback won't show 2 different things).
// - Format negotiation: the device config must match the stream's channel
//   count; the stream rate is used as-is when the device supports it,
//   otherwise it's clamped into the device's range and resampled
//   client-side (`resample.rs`).
// The above estimated server time also allows us to hold off playing if
// the local playhead is ahead, preventing startup starve/underrun clustering.
// No client-side gain: rely on the MPD mixer instead.

use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use snapcast_proto::SampleFormat;

use super::buffer::SyncBuffer;
use super::resample::ResamplerWrapper;
use super::time_provider::TimeProvider;

/// A running playback sink. Dropping it stops the device stream.
pub struct StreamSink {
    output: Box<dyn StreamTrait>,
    format: SampleFormat,
    /// Device ID, which by itself contains host ID too (host:device:number).
    /// As such we just need to keep this one thing and will still be able to detect
    /// host changes.
    device_id: cpal::DeviceId,
    device_name: String,
}

impl Drop for StreamSink {
    fn drop(&mut self) {
        // Gracefully stop device before dropping the boxed stream
        let _ = self.output.pause();
    }
}

impl StreamSink {
    pub fn format(&self) -> SampleFormat {
        self.format
    }

    /// Human-readable device identification, for logs/stats
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// True when the given selection matches the one this sink was built for.
    pub fn selection_matches(&self, device_id: &cpal::DeviceId) -> bool {
        self.device_id == *device_id
    }
}

/// A candidate output config found while scanning a device's supported ranges.
struct ConfigCandidate {
    config: cpal::SupportedStreamConfig,
    format: cpal::SampleFormat,
    /// Rate to play at: the stream rate, or the clamped rate if resampling.
    play_rate: u32,
    /// Comparison key used to pick the best candidate: (resampled or not, smallest (highest) format rank, lowest rate delta).
    key: (u8, u8, u32),
}

/// Build and start a sink for the given stream format, playing through
/// the given CPAL device.
pub fn build(
    sync_buffer: Arc<Mutex<SyncBuffer>>,
    time_provider: Arc<Mutex<TimeProvider>>,
    format: SampleFormat,
    device: cpal::Device,
) -> Result<StreamSink, String> {
    let device_name = device.description().unwrap().name().to_owned();

    let rate = format.rate();
    let channels = format.channels();
    let bits = format.bits();
    if rate == 0 || channels == 0 {
        return Err(String::from("Stream format not yet initialised"));
    }

    // The below frame size calc is only valid for raw wave/PCM.
    // MPD's snapcast output hardcodes wave/PCM so we'll ONLY support that.
    let frame_size = format.frame_size() as usize;

    // Pick a supported config matching the stream's channel count. The rate
    // is used as-is when the device supports it; otherwise it's clamped into
    // the device's range and we resample client-side. Order of preference: no
    // resampling, F32 (cpal native, no loss) over I16, then smallest rate delta.
    // TODO: enhance to smallest rate delta that remains integer-factor, then
    // smallest rate delta overall.
    // Note to self: the simple clamping per range actually works because if a device supports
    // several sample rates but NOT continuously (e.g., it supports 48kHz and 96kHz
    // but not 88.2kHz) then it will expose two "ranges": 48-48 and 96-96. A range will
    // NEVER not be continuous.
    let ranges = device
        .supported_output_configs()
        .map_err(|e| format!("Cannot enumerate output configs of {}: {}", &device_name, e))?;
    let mut selected_config: Option<ConfigCandidate> = None;
    for range in ranges {
        let range = dbg!(range);
        if range.channels() != channels {
            continue;
        }
        let device_format = range.sample_format();
        let rank = match device_format {
            cpal::SampleFormat::F32 => 0u8,
            cpal::SampleFormat::I16 => 1,
            _ => continue,
        };

        let (play_rate, resampled) = if range.contains_rate(rate) {
            // Yay no resampling needed
            (rate, false)
        } else {
            let clamped = rate.clamp(range.min_sample_rate(), range.max_sample_rate());
            if clamped == 0 {
                continue;
            }
            (clamped, true)
        };
        let key = (
            resampled as u8,
            rank,
            (play_rate as i64 - rate as i64).unsigned_abs() as u32,
        );
        if selected_config.as_ref().is_none_or(|best| key < best.key) {
            let Some(config) = range.try_with_sample_rate(play_rate) else {
                continue;
            };
            selected_config = Some(ConfigCandidate {
                config,
                format: device_format,
                play_rate,
                key,
            });
        }
    }
    let Some(ConfigCandidate {
        config,
        format: device_format,
        play_rate,
        ..
    }) = selected_config
    else {
        return Err(format!(
            "Audio device {device_name} offers no {channels}-channel output in a supported format (float32 or int16)"
        ));
    };
    let resample = play_rate != rate;

    let device_id = device
        .id()
        .map_err(|cpal_err| String::from(cpal_err.message().unwrap_or("unknown CPAL error")))?;

    let stream_config = config.config();
    let output: Box<dyn StreamTrait> = if resample {
        build_resampled(
            device,
            stream_config,
            &device_name,
            sync_buffer,
            time_provider,
            rate,
            play_rate,
            channels as usize,
            frame_size,
            bits,
            device_format,
        )?
    } else {
        build_direct(
            device,
            stream_config,
            &device_name,
            sync_buffer,
            time_provider,
            rate,
            channels as usize,
            frame_size,
            bits,
            device_format,
        )?
    };

    output
        .play()
        .map_err(|e| format!("Failed to start audio output on {}: {}", &device_name, e))?;

    Ok(StreamSink {
        output,
        format,
        device_id,
        device_name,
    })
}

/// No-resampling path
#[allow(clippy::too_many_arguments)]
fn build_direct(
    device: cpal::Device,
    config: cpal::StreamConfig,
    device_name: &str,
    sync_buffer: Arc<Mutex<SyncBuffer>>,
    time_provider: Arc<Mutex<TimeProvider>>,
    rate: u32,
    channels: usize,
    frame_size: usize,
    bits: u16,
    device_format: cpal::SampleFormat,
) -> Result<Box<dyn StreamTrait>, String> {
    let err_callback = {
        let device_name = device_name.to_owned();
        move |e: cpal::Error| {
            eprintln!("[snapcast] audio device error on {device_name}: {e}");
        }
    };

    // Reused across callbacks and resized in place
    let pcm_buf: Vec<u8> = Vec::new();

    let output: Box<dyn StreamTrait> = match device_format {
        cpal::SampleFormat::F32 => {
            let mut buf = pcm_buf;
            Box::new(
                device
                    .build_output_stream(
                        config,
                        move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                            pull_and_emit(
                                &mut buf,
                                data.len() / channels,
                                &sync_buffer,
                                &time_provider,
                                rate,
                                channels,
                                frame_size,
                                info,
                                |sample, idx| {
                                    data[idx] = pcm_to_f32(sample, bits);
                                },
                            );
                        },
                        err_callback,
                        None,
                    )
                    .map_err(|e| {
                        format!("Failed to build audio output stream on {device_name}: {e}")
                    })?,
            )
        }
        cpal::SampleFormat::I16 => {
            let mut buf = pcm_buf;
            Box::new(
                device
                    .build_output_stream(
                        config,
                        move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                            pull_and_emit(
                                &mut buf,
                                data.len() / channels,
                                &sync_buffer,
                                &time_provider,
                                rate,
                                channels,
                                frame_size,
                                info,
                                |sample, idx| {
                                    data[idx] = if bits == 16 {
                                        // 16bit stream to 16bit device => exact
                                        i16::from_le_bytes([sample[0], sample[1]])
                                    } else {
                                        // Any other stream bitdepth will roundtrip thru f32 first
                                        // before being converted to i16
                                        (pcm_to_f32(sample, bits) * i16::MAX as f32)
                                            .clamp(i16::MIN as f32, i16::MAX as f32)
                                            as i16
                                    };
                                },
                            );
                        },
                        err_callback,
                        None,
                    )
                    .map_err(|e| {
                        format!("Failed to build audio output stream on {device_name}: {e}")
                    })?,
            )
        }
        _ => unreachable!("config selection only picks F32 or I16"),
    };
    Ok(output)
}

/// Resampled path
#[allow(clippy::too_many_arguments)]
fn build_resampled(
    device: cpal::Device,
    config: cpal::StreamConfig,
    device_name: &str,
    sync_buffer: Arc<Mutex<SyncBuffer>>,
    time_provider: Arc<Mutex<TimeProvider>>,
    stream_rate: u32,
    device_rate: u32,
    channels: usize,
    frame_size: usize,
    bits: u16,
    device_format: cpal::SampleFormat,
) -> Result<Box<dyn StreamTrait>, String> {
    let err_callback = {
        let device_name = device_name.to_owned();
        move |e: cpal::Error| {
            eprintln!("[snapcast] audio device error on {device_name}: {e}");
        }
    };

    let mut converter = ResamplerWrapper::new(stream_rate, device_rate, channels);
    // Reused across callbacks and resized in place
    let pcm_buf: Vec<u8> = Vec::new();
    let stage: Vec<f32> = Vec::new();

    let output: Box<dyn StreamTrait> = match device_format {
        cpal::SampleFormat::F32 => {
            let mut buf = pcm_buf;
            let mut stage = stage;
            Box::new(
                device
                    .build_output_stream(
                        config,
                        move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                            pull_resample_fill(
                                &mut buf,
                                &mut stage,
                                &mut converter,
                                data.len() / channels,
                                &sync_buffer,
                                &time_provider,
                                stream_rate,
                                device_rate,
                                channels,
                                frame_size,
                                bits,
                                info,
                            );
                            data.copy_from_slice(&stage);
                        },
                        err_callback,
                        None,
                    )
                    .map_err(|e| {
                        format!("Failed to build audio output stream on {device_name}: {e}")
                    })?,
            )
        }
        cpal::SampleFormat::I16 => {
            let mut buf = pcm_buf;
            let mut stage = stage;
            Box::new(
                device
                    .build_output_stream(
                        config,
                        move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                            pull_resample_fill(
                                &mut buf,
                                &mut stage,
                                &mut converter,
                                data.len() / channels,
                                &sync_buffer,
                                &time_provider,
                                stream_rate,
                                device_rate,
                                channels,
                                frame_size,
                                bits,
                                info,
                            );
                            // Stage is already clamped f32; scale to i16.
                            for (d, s) in data.iter_mut().zip(stage.iter()) {
                                *d = (s * i16::MAX as f32) as i16;
                            }
                        },
                        err_callback,
                        None,
                    )
                    .map_err(|e| {
                        format!("Failed to build audio output stream on {device_name}: {e}")
                    })?,
            )
        }
        _ => unreachable!("config selection only picks F32 or I16"),
    };
    Ok(output)
}

/// Pull `frames` frames from the SyncBuffer then `emit` into `pcm_buf`.
/// Silence is produced by the stream itself on underrun/client being ahead
/// (see `get_player_chunk_or_silence`).
/// Channel order is as stored in the SyncBuffer.
#[allow(clippy::too_many_arguments)]
fn pull_and_emit(
    pcm_buf: &mut Vec<u8>,
    frames: usize,
    sync_buffer: &Arc<Mutex<SyncBuffer>>,
    time_provider: &Arc<Mutex<TimeProvider>>,
    rate: u32,
    channels: usize,
    frame_size: usize,
    info: &cpal::OutputCallbackInfo,
    mut emit: impl FnMut(&[u8], usize),
) {
    let ts = info.timestamp();
    // Predicted DAC delivery time of this buffer, per snapcast-rs
    let dac_usec = ts
        .playback
        .checked_duration_since(ts.callback)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
        + (frames as i64 * 1_000_000) / rate as i64;
    // Estimate current server playhead pos as local time since boot + that base diff.
    let server_now = snapcast_proto::time::now_usec()
        + time_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .diff_to_server_usec();

    pcm_buf.resize(frames * frame_size, 0);
    sync_buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_player_chunk_or_silence(server_now, dac_usec, pcm_buf, frames as u32);

    let sample_size = frame_size / channels.max(1);
    for idx in 0..frames * channels {
        emit(&pcm_buf[idx * sample_size..(idx + 1) * sample_size], idx);
    }
}

/// Like pull_and_emit but for the resampled path: ask resampler how many frames it wants
/// at once, pull that many from buffer, run them through resampler, and fill
/// `stage` with `frames` interleaved device f32 frames. Note how this one doesn't need
/// a variable `emit` func cuz the resampler wrapper already handles conversion to f32.
#[allow(clippy::too_many_arguments)]
fn pull_resample_fill(
    pcm_buf: &mut Vec<u8>,
    stage: &mut Vec<f32>,
    converter: &mut ResamplerWrapper,
    frames: usize,
    sync_buffer: &Arc<Mutex<SyncBuffer>>,
    time_provider: &Arc<Mutex<TimeProvider>>,
    stream_rate: u32,
    device_rate: u32,
    channels: usize,
    frame_size: usize,
    bits: u16,
    info: &cpal::OutputCallbackInfo,
) {
    // Pull exactly what the resampler will consume for this callback's
    // device frames. The fractional carry-over lives inside rubato, so any
    // slack here accumulates (sample drops once a FIFO overflows — see the
    // history in resample.rs) and drains the server-lead buffer.
    let in_frames = converter.input_frames_needed(frames);

    let ts = info.timestamp();
    // Predicted DAC delivery time of this buffer, per snapcast-rs. Device
    // frames at the DEVICE rate.
    let dac_usec = ts
        .playback
        .checked_duration_since(ts.callback)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
        + (frames as i64 * 1_000_000) / device_rate as i64;
    let server_now = snapcast_proto::time::now_usec()
        + time_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .diff_to_server_usec();

    pcm_buf.resize(in_frames * frame_size, 0);
    sync_buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_player_chunk_or_silence(server_now, dac_usec, pcm_buf, in_frames as u32);

    stage.clear();
    stage.resize(frames * channels, 0.0);
    converter.process(pcm_buf, frame_size, bits, frames, stage);
}

// TODO: unify implementation with src/player/fft_backends/fft.rs which has something very similar.
pub(crate) fn pcm_to_f32(pcm: &[u8], bits: u16) -> f32 {
    match bits {
        16 if pcm.len() >= 2 => i16::from_le_bytes([pcm[0], pcm[1]]) as f32 / i16::MAX as f32,
        // 24-bit samples are padded to 4 bytes by the crate (C++ behaviour).
        24 if pcm.len() >= 4 => {
            i32::from_le_bytes([pcm[0], pcm[1], pcm[2], pcm[3]]) as f32
                / snapcast_proto::PCM_24BIT_MAX
        }
        32 if pcm.len() >= 4 => {
            i32::from_le_bytes([pcm[0], pcm[1], pcm[2], pcm[3]]) as f32 / i32::MAX as f32
        }
        _ => 0.0,
    }
}
