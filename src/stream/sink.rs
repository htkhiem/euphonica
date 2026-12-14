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
// Wiring mirrors the reference `snapclient-rs` binary:
// - cpal callback pulls from `Stream` via `get_player_chunk_or_silence`,
// with `server_now` estimated by adding the base diff between server time
// and client time (both counting from their respective boots). Said base
// diff is calculated during time syncs by TimeProvider.
// The above estimated server time also allows us to hold off playing if
// the local playhead is ahead, preventing startup starve/underrun clustering.
// No client-side gain: rely on the MPD mixer instead.

use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use snapcast_proto::SampleFormat;

use super::buffer::SyncBuffer;
use super::time_provider::TimeProvider;

/// A running playback sink. Dropping it stops the device stream.
pub struct StreamSink {
    output: Box<dyn StreamTrait>,
    format: SampleFormat,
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
}

/// Build and start a sink for the given stream format on the default output
/// device.
pub fn build(
    sync_buffer: Arc<Mutex<SyncBuffer>>,
    time_provider: Arc<Mutex<TimeProvider>>,
    format: SampleFormat,
) -> Result<StreamSink, String> {
    let host = cpal::default_host();
    // if let Ok(devices) = host.output_devices() {
    //     for dev in devices {
    //         println!("{:?}", dev);
    //     }
    // }
    let device = host
        .default_output_device()
        .ok_or_else(|| String::from("No default audio output device"))?;
    let device_name = device.to_string();

    let rate = format.rate();
    let channels = format.channels();
    let bits = format.bits();
    if rate == 0 || channels == 0 {
        return Err(String::from("Stream format not yet initialised"));
    }

    // The below frame size calc is only valid for raw wave/PCM.
    // MPD's snapcast output hardcodes wave/PCM so we'll ONLY support that.
    let frame_size = format.frame_size() as usize;

    // Pick a supported config matching the stream's channel count and sample
    // rate; prefer F32 (cpal native, no loss) to I16.
    let ranges = device
        .supported_output_configs()
        .map_err(|e| format!("Cannot enumerate output configs of {device_name}: {e}"))?;
    let mut chosen: Option<(cpal::SupportedStreamConfig, cpal::SampleFormat, u8)> = None;
    for range in ranges {
        if range.channels() != channels || !range.contains_rate(rate) {
            continue;
        }
        let device_format = range.sample_format();
        let rank = match device_format {
            cpal::SampleFormat::F32 => 0u8,
            cpal::SampleFormat::I16 => 1,
            _ => continue,
        };
        if chosen.as_ref().is_none_or(|(_, _, best)| rank < *best) {
            let Some(config) = range.try_with_sample_rate(rate) else {
                continue;
            };
            chosen = Some((config, device_format, rank));
        }
    }
    let Some((config, device_format, _)) = chosen else {
        return Err(format!(
            "Audio device {device_name} offers no {rate} Hz / {channels}-channel output \
             in a supported format (float32 or int16)"
        ));
    };

    let stream_config = config.config();
    let stream_callback = Arc::clone(&sync_buffer);
    let time_callback = Arc::clone(&time_provider);

    // Reused across callbacks and resized in place
    let pcm_buf: Vec<u8> = Vec::new();
    let err_callback = {
        let device_name = device_name.clone();
        move |e: cpal::Error| {
            eprintln!("[snapcast] audio device error on {device_name}: {e}");
        }
    };

    let output: Box<dyn StreamTrait> = match device_format {
        cpal::SampleFormat::F32 => {
            let mut buf = pcm_buf;
            Box::new(
                device
                    .build_output_stream(
                        stream_config,
                        move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                            pull_and_emit(
                                &mut buf,
                                data.len() / channels as usize,
                                &stream_callback,
                                &time_callback,
                                rate,
                                channels as usize,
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
                        stream_config,
                        move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                            pull_and_emit(
                                &mut buf,
                                data.len() / channels as usize,
                                &stream_callback,
                                &time_callback,
                                rate,
                                channels as usize,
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

    output
        .play()
        .map_err(|e| format!("Failed to start audio output on {device_name}: {e}"))?;

    Ok(StreamSink {
        output,
        format,
        device_name,
    })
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

// TODO: unify implementation with src/player/fft_backends/fft.rs which has something very similar.
fn pcm_to_f32(pcm: &[u8], bits: u16) -> f32 {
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
