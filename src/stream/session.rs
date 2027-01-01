/* session.rs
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

// Blocking snapcast session loop.
// Equivalent to snapcast-client's async `Controller`/`TcpConnection` stack.

// Runs on the engine std::thread.
// Correspondence: server pushes `CodecHeader`/`WireChunk`, we greet
// once with `Hello`, then during playback send `Time` periodically to
// check if it's still in sync. We can't speak anything else or MPD will
// just close the connection.
// Cadence constants mirror snapcast-rs:
// `Time` at loop start, then `QUICK_SYNC_INTERVAL` x `INITIAL_QUICK_SYNCS`
// quick syncs, then a slower `SYNC_INTERVAL`. Linear reconnect backoff,
// capped at `MAX_RECONNECT_DELAY_SECS`, with a `Disconnected` event per failed
// attempt.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use async_channel::Sender;
use snapcast_proto::message::base::BaseMessage;
use snapcast_proto::message::factory::{self, MessagePayload, TypedMessage};
use snapcast_proto::message::hello::Hello;
use snapcast_proto::message::time::Time;
use snapcast_proto::{MessageType, SampleFormat, Timeval};

use crate::config::VERSION;

use super::buffer::SyncBuffer;
use super::engine::EngineEvent;
use super::time_provider::TimeProvider;

// Copying snapcast-rs
const SYNC_INTERVAL: Duration = Duration::from_secs(1);
const QUICK_SYNC_INTERVAL: Duration = Duration::from_millis(100);
const INITIAL_QUICK_SYNCS: u32 = 50;
const MAX_RECONNECT_DELAY_SECS: u32 = 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub struct StreamSession<'a> {
    pub host: &'a str,
    pub port: u16,
    pub app_uuid: &'a str,
    pub stop_flag: &'a AtomicBool,
    /// We hold a handle to the stream here so we can interrupt it upon receiving the stop flag
    pub stream_handle: &'a Mutex<Option<TcpStream>>,
    pub buffer: &'a Mutex<SyncBuffer>,
    pub time_provider: &'a Mutex<TimeProvider>,
    pub event_tx: &'a Sender<EngineEvent>,
    lead_ms: Option<i64>,
    format_known: bool,
}

impl<'a> StreamSession<'a> {
    pub fn new(
        host: &'a str,
        port: u16,
        app_uuid: &'a str,
        stop_flag: &'a AtomicBool,
        stream_handle: &'a Mutex<Option<TcpStream>>,
        buffer: &'a Mutex<SyncBuffer>,
        time_provider: &'a Mutex<TimeProvider>,
        event_tx: &'a Sender<EngineEvent>,
    ) -> Self {
        Self {
            host,
            port,
            app_uuid,
            stop_flag,
            stream_handle,
            buffer,
            time_provider,
            event_tx,
            lead_ms: None,
            format_known: false,
        }
    }

    pub fn run(&mut self) {
        let mut attempts: u32 = 0;
        while !self.stop_flag.load(Ordering::Relaxed) {
            // Catch panics to reconnect gracefully
            let outcome =
                panic::catch_unwind(AssertUnwindSafe(|| self.session_once(&mut attempts)));
            match outcome {
                Ok(Ok(())) => break,
                Ok(Err(reason)) => {
                    let _ = self.event_tx.try_send(EngineEvent::Disconnected { reason });
                    attempts += 1;
                    sleep_backoff(attempts, self.stop_flag);
                }
                Err(payload) => {
                    let reason = if let Some(s) = payload.downcast_ref::<&str>() {
                        String::from(*s)
                    } else if let Some(s) = payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        String::from("unknown panic")
                    };
                    eprintln!("[snapcast] session thread panicked: {reason}");
                    let _ = self.event_tx.try_send(EngineEvent::Disconnected {
                        reason: format!("Session panicked: {reason}"),
                    });
                    attempts += 1;
                    sleep_backoff(attempts, self.stop_flag);
                }
            }
        }
    }

    fn session_once(&mut self, attempts: &mut u32) -> Result<(), String> {
        let res = self.session_inner(attempts);
        // Drop the shutdown handle whatever the session's fate.
        *self.stream_handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
        res
    }

    fn session_inner(&mut self, attempts: &mut u32) -> Result<(), String> {
        let addr = (self.host, self.port)
            .to_socket_addrs()
            .map_err(|e| format!("connect: resolve: {e}"))?
            .next()
            .ok_or_else(|| String::from("connect: no address resolved"))?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|e| format!("connect: {e}"))?;
        stream
            .set_nodelay(true)
            .map_err(|e| format!("connect: set_nodelay: {e}"))?;

        *attempts = 0;
        if let Ok(clone) = stream.try_clone() {
            *self.stream_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(clone);
        }
        if self.stop_flag.load(Ordering::Relaxed) {
            return Ok(());
        }

        let _ = self.event_tx.try_send(EngineEvent::Connected {
            host: self.host.to_owned(),
            port: self.port,
        });

        // Hola amigo
        send_message(
            &mut stream,
            MessageType::Hello,
            &MessagePayload::Hello(build_hello(self.app_uuid)),
        )
        .map_err(|e| format!("sending Hello: {e}"))?;

        let mut quick_syncs = INITIAL_QUICK_SYNCS;
        let mut tick = QUICK_SYNC_INTERVAL;
        // Do `Time` sync once at loop start then follow cadence
        // Also report buffer age there.
        let mut next_time_due = Instant::now();

        loop {
            if self.stop_flag.load(Ordering::Relaxed) {
                return Ok(());
            }

            if Instant::now() >= next_time_due {
                send_message(
                    &mut stream,
                    MessageType::Time,
                    &MessagePayload::Time(Time::new()),
                )
                .map_err(|e| format!("sending Time: {e}"))?;
                let _ = self.event_tx.try_send(EngineEvent::Stats {
                    age_ms: self
                        .buffer
                        .lock()
                        .map_or(0, |buffer| buffer.buffer_age_ms()),
                });
                next_time_due += tick;
                if quick_syncs > 0 {
                    quick_syncs -= 1;
                    if quick_syncs == 0 {
                        // Clock-offset convergence window closed (reference-crate
                        // parity, controller.rs:229-231).
                        let diff = self
                            .time_provider
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .diff_to_server_usec();
                        let _ = self.event_tx.try_send(EngineEvent::TimeSyncComplete {
                            diff_ms: diff as f64 / 1000.0,
                        });
                        tick = SYNC_INTERVAL;
                    }
                }
            }

            let due_in = next_time_due
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            stream
                .set_read_timeout(Some(due_in))
                .map_err(|e| format!("read setup: {e}"))?;

            match read_frame(&mut stream) {
                FrameRead::Frame(msg) => {
                    self.handle_message(msg)?;
                }
                FrameRead::Tick => continue,
                FrameRead::Fatal(e) => {
                    if e.kind() == ErrorKind::UnexpectedEof {
                        return Err(String::from("server closed the connection"));
                    }
                    return Err(format!("read: {e}"));
                }
            }
        }
    }

    fn handle_message(&mut self, msg: TypedMessage) -> Result<(), String> {
        match msg.payload {
            MessagePayload::ServerSettings(ss) => {
                // Effective lead: server buffer minus server-side latency
                let lead = (ss.buffer_ms - ss.latency).max(0) as i64;
                self.lead_ms = Some(lead);
                if self.format_known {
                    self.buffer
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .set_buffer_ms(lead);
                }
                let _ = self.event_tx.try_send(EngineEvent::ServerSettings {
                    buffer_ms: ss.buffer_ms,
                });
            }
            MessagePayload::CodecHeader(ch) => {
                // Only support PCM for now since that's what the only thing MPD's snapcast output does
                if ch.codec != "pcm" {
                    return Err(format!("unsupported codec: {}", ch.codec));
                }
                let format = parse_riff_header(&ch.payload)?;
                let recreate_buf: bool;
                {
                    let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
                    // Technically MPD doesn't ever change format mid-stream but
                    // if that ever happens, recreate sync buffer too.
                    recreate_buf = !self.format_known || buffer.format() != format;
                    if recreate_buf {
                        *buffer = SyncBuffer::new(format);
                        if let Some(lead) = self.lead_ms {
                            buffer.set_buffer_ms(lead);
                        }
                    }
                    self.format_known = true;
                    // done, release lock
                }
                if recreate_buf {
                    let _ = self
                        .event_tx
                        .try_send(EngineEvent::StreamStarted { format });
                }
            }
            MessagePayload::WireChunk(wc) => {
                let payload = Arc::new(wc.payload);
                self.buffer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(wc.timestamp.to_usec(), payload);
            }
            MessagePayload::Time(t) => {
                // snapcast-rs's Time-echo arm copied verbatim :D
                let s2c = msg.base.received - msg.base.sent;
                self.time_provider
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .calculate_diff(&t.latency, &s2c);
            }
            MessagePayload::Error(e) => {
                eprintln!("[snapcast] server error {}: {}", e.code, e.error);
            }
            // StreamTags (deprecated) and anything else: ignored (§5.4).
            _ => {}
        }
        Ok(())
    }
}

/// Build a hello message. MPD doesn't care if the MAC address is real or not so we'll just
/// send the client UUID (also, better privacy :)). Same for hostname.
/// Might not work with other Snapcast servers though.
fn build_hello(app_uuid: &str) -> Hello {
    Hello {
        mac: String::from(app_uuid),
        host_name: String::from(app_uuid),
        version: VERSION.to_owned(),
        client_name: String::from("Euphonica"),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        instance: 0,
        id: String::from(app_uuid),
        snap_stream_protocol_version: snapcast_proto::PROTOCOL_VERSION,
        auth: None,
    }
}

/// Monotonic "seconds since boot" time as a `Timeval`, matching MPD's
/// `steady_clock` semantics. Not necessarily same boot time, but
/// that's fine: we'll record that diff at quick sync & cancel it out
/// in buffer age calcs.
fn now_timeval() -> Timeval {
    let usec = snapcast_proto::time::now_usec();
    Timeval {
        sec: (usec / 1_000_000) as i32,
        usec: (usec % 1_000_000) as i32,
    }
}

fn send_message(
    stream: &mut TcpStream,
    msg_type: MessageType,
    payload: &MessagePayload,
) -> io::Result<()> {
    let mut base = BaseMessage {
        msg_type,
        id: 0,
        refers_to: 0,
        sent: now_timeval(),
        received: Timeval { sec: 0, usec: 0 },
        size: 0,
    };
    let frame = factory::serialize(&mut base, payload).map_err(io::Error::other)?;
    stream.write_all(&frame)
}

enum FrameRead {
    Frame(TypedMessage),
    /// Benign
    Tick,
    /// Connection, EOF, or truncated frame
    Fatal(io::Error),
}

/// Read one complete frame: 26-byte base header, then `size` payload bytes.
/// Mirrors snapcast-rs' imp.
fn read_frame(stream: &mut TcpStream) -> FrameRead {
    let mut header_buf = [0u8; BaseMessage::HEADER_SIZE];
    let mut header_read = 0;
    while header_read < BaseMessage::HEADER_SIZE {
        match stream.read(&mut header_buf[header_read..]) {
            Ok(0) => {
                return FrameRead::Fatal(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "server closed the connection",
                ));
            }
            Ok(n) => header_read += n,
            Err(ref e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.raw_os_error() == Some(libc::ETIMEDOUT) =>
            {
                return if header_read == 0 {
                    // Nothing got cut so we're safe
                    FrameRead::Tick
                } else {
                    // Eww
                    FrameRead::Fatal(io::Error::other("header truncated by read timeout"))
                };
            }
            Err(e) => return FrameRead::Fatal(e),
        }
    }
    let mut base = match BaseMessage::read_from(&mut &header_buf[..]) {
        Ok(base) => base,
        Err(e) => return FrameRead::Fatal(io::Error::new(ErrorKind::InvalidData, e)),
    };

    // Stamp the local reception time (same as what snapcast-rs does).
    // MPD leaves base.received = 0 for us to fill in (obviously, since
    // it can't know when the message arrived when it has yet to send the thing).
    base.received = now_timeval();
    // Watch out for corrupt headers & spurious payload size bytes (thanks snapcast-rs)
    if base.size > snapcast_proto::DEFAULT_MAX_PAYLOAD_SIZE {
        return FrameRead::Fatal(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "header says payload is {} bytes which is too large (corrupted header?)",
                base.size
            ),
        ));
    }
    let mut payload_buf = vec![0u8; base.size as usize];
    if base.size > 0 {
        // Any failure here results in a truncated payload. 5s timeout is fat af already.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        if let Err(e) = stream.read_exact(&mut payload_buf) {
            return FrameRead::Fatal(e);
        }
    }
    match factory::deserialize(base, &payload_buf) {
        Ok(msg) => FrameRead::Frame(msg),
        Err(e) => FrameRead::Fatal(io::Error::new(ErrorKind::InvalidData, e)),
    }
}

fn sleep_backoff(attempts: u32, stop_flag: &AtomicBool) {
    let total = Duration::from_secs(attempts.min(MAX_RECONNECT_DELAY_SECS) as u64);
    let mut slept = Duration::ZERO;
    while slept < total && !stop_flag.load(Ordering::Relaxed) {
        let step = STOP_POLL_INTERVAL.min(total - slept);
        thread::sleep(step);
        slept += step;
    }
}

/// Parse a Codec chunk (https://en.wikipedia.org/wiki/Resource_Interchange_File_Format)
/// into a SampleFormat. Ported from snapcast-rs.
fn parse_riff_header(payload: &[u8]) -> Result<SampleFormat, String> {
    if payload.len() < 44 {
        return Err(format!(
            "RIFF header too small ({} bytes, expected 44)",
            payload.len()
        ));
    }
    if &payload[0..4] != b"RIFF" || &payload[8..12] != b"WAVE" {
        return Err(String::from("not a RIFF/WAVE header"));
    }

    let mut pos = 12;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut num_channels: u16 = 0;

    while pos + 8 <= payload.len() {
        let chunk_id = &payload[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(payload[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;

        if chunk_id == b"fmt " {
            if pos + 16 > payload.len() {
                return Err(String::from("fmt chunk too small"));
            }
            num_channels = u16::from_le_bytes(payload[pos + 2..pos + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(payload[pos + 4..pos + 8].try_into().unwrap());
            bits_per_sample = u16::from_le_bytes(payload[pos + 14..pos + 16].try_into().unwrap());
            pos += chunk_size;
        } else if chunk_id == b"data" {
            break;
        } else {
            pos += chunk_size;
        }
    }

    if sample_rate == 0 {
        return Err(String::from("sample format not found in RIFF header"));
    }

    Ok(SampleFormat::new(
        sample_rate,
        bits_per_sample,
        num_channels,
    ))
}

// pls don't make me do this twice
#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal valid 44-byte WAV header for the given format.
    fn wav_header(rate: u32, bits: u16, channels: u16) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes()); // file size (don't care)
        h.extend_from_slice(b"WAVE");
        // fmt chunk
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes()); // chunk size
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * u32::from(channels) * u32::from(bits) / 8).to_le_bytes());
        h.extend_from_slice(&(channels * bits / 8).to_le_bytes()); // block align
        h.extend_from_slice(&bits.to_le_bytes());
        // data chunk
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes()); // data size
        h
    }

    #[test]
    fn parse_wav_header_48000_16_2() {
        let format = parse_riff_header(&wav_header(48000, 16, 2)).unwrap();
        assert_eq!(format, SampleFormat::new(48000, 16, 2));
    }

    /// Not as obvious as u think
    #[test]
    fn parse_wav_header_48000_24_2() {
        let format = parse_riff_header(&wav_header(48000, 24, 2)).unwrap();
        assert_eq!(format, SampleFormat::new(48000, 24, 2));
    }

    #[test]
    fn too_small_header_fails() {
        assert!(parse_riff_header(&[0u8; 43]).is_err());
    }

    #[test]
    fn not_riff_fails() {
        let mut header = wav_header(48000, 16, 2);
        header[..4].copy_from_slice(b"lmao");
        assert!(parse_riff_header(&header).is_err());
    }
}
