/* engine.rs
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

// Given how spartan MPD's Snapcast implementation is, we won't pull in the
// entire snapcast-rs crate (we still use its snapcast-proto subcrate tho).
// Benefits of a custom implementation:
// - Doesn't send ClientInfo and other unsolicited stuff that make MPD freak
//   out. Like I said MPD is so barebones. Using that crate will require forking
//   to silence those.
// - Can stick to std threads and skip tokio.
// Heck even the snapcast-proto subcrate still has to be forked to accept MPD's
// substandard JSON server config chunk (it only returns "bufferMs" and nothing
// else).

// Design: this engine runs a TCP session that pulls timestamped PCM chunks
// into a SyncBuffer. The CPAL playback thread then pulls from it into its
// own playback buffer. Clock sync lives in the shared TimeProvider.

// Stopping: `EngineHandle::stop()` sets the shared flag and shuts down the
// live socket, interrupting the blocking read. Flag is polled in 250ms increments.
// Stopping playback on the MPD server also stops the server. Exact mechanism
// is on the glib controller side, trace it yourself lol.

use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_channel::Receiver;
use snapcast_proto::SampleFormat;

use super::buffer::SyncBuffer;
use super::session;
use super::time_provider::TimeProvider;

/// Events forwarded from the engine thread to the glib-side controller.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// TCP connection established (handshake may still be pending).
    Connected { host: String, port: u16 },
    /// A connection attempt or session failed.
    Disconnected { reason: String },
    /// Server settings received (treat as sign that handshaking is done).
    ServerSettings { buffer_ms: i32 },
    /// Stream format now known. The next chunks will be audio data.
    StreamStarted { format: SampleFormat },
    /// Clock offset to the server's monotonic domain converged (ms).
    /// For now only used for debug printing. Might yeet later.
    TimeSyncComplete { diff_ms: f64 },
    /// Stats for nerds.
    Stats { age_ms: i64 },
    /// The engine thread finished unexpectedly
    Crashed,
}

/// Handle to a running engine; dropping/consuming it stops the thread.
pub struct EngineHandle {
    stop_flag: Arc<AtomicBool>,
    shutdown_slot: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// Signal the engine to stop. The thread exits promptly: a blocking read
    /// is interrupted by shutting down the live socket, and a backoff sleep
    /// polls the flag in ≤250 ms increments.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(stream) = self
            .shutdown_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Await thread termination (WILL BLOCK, ONLY USE FOR APP SHUTDOWN).
    pub fn join(mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawn the engine thread. Returns the stop handle, the shared sync buffer +
/// time provider (for the sink), and the event receiver for the controller.
pub type EngineBundle = (
    EngineHandle,
    Arc<Mutex<SyncBuffer>>,
    Arc<Mutex<TimeProvider>>,
    Receiver<EngineEvent>,
);

pub fn spawn(host: String, port: u16, app_uuid: String) -> EngineBundle {
    // Placeholder format until the first CodecHeader replaces the buffer's
    // contents. An alternative would be to use Option<> but we've got enough nesting here...
    let sync_buffer = Arc::new(Mutex::new(SyncBuffer::new(SampleFormat::new(
        48_000, 16, 2,
    ))));
    let time_provider = Arc::new(Mutex::new(TimeProvider::new()));

    let (event_tx, event_rx) = async_channel::unbounded();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let shutdown_slot: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));

    let (flag_c, slot_c, buffer_c, tp_c, tx_c) = (
        Arc::clone(&stop_flag),
        Arc::clone(&shutdown_slot),
        Arc::clone(&sync_buffer),
        Arc::clone(&time_provider),
        event_tx.clone(),
    );

    let thread = std::thread::Builder::new()
        .name(String::from("Euphonica Snapcast Stream"))
        .spawn(move || {
            session::StreamSession::new(
                &host, port, &app_uuid, &flag_c, &slot_c, &buffer_c, &tp_c, &tx_c,
            )
            .run();
            // The above ended? If unexpected, yell to main thread (which should still be listening to us).
            // Else don't send, as the main thread should have expected this & closed the receiver side already.
            if !flag_c.load(Ordering::Relaxed) {
                let _ = tx_c.try_send(EngineEvent::Crashed);
            }
        })
        .expect("Unable to spawn Snapcast stream thread.");

    (
        EngineHandle {
            stop_flag,
            shutdown_slot,
            thread: Some(thread),
        },
        sync_buffer,
        time_provider,
        event_rx,
    )
}
