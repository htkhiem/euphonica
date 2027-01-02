/* controller.rs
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

use cpal::traits::DeviceTrait;
use derivative::Derivative;
use gtk::gio::prelude::SettingsExt;
use gtk::glib::{self, Properties, WeakRef, clone, prelude::*, subclass::prelude::*};
use mpd::status::AudioFormat;
use snapcast_proto::SampleFormat;
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::{Arc, Mutex};
use strum_macros::Display;

use super::Tap;
use super::buffer::SyncBuffer;
use super::time_provider::TimeProvider;

use crate::application::APP_UUID;
use crate::stream::config::StreamConfig;
use crate::utils::prettify_audio_format;
use crate::{
    client::{ClientState, MpdWrapper},
    common::ConnectionState,
    player::{PlaybackState, Player},
    stream::{EngineEvent, engine, sink},
    utils::settings_manager,
};

/// Consecutive failed connection attempts before the Status row's prefix icon goes red.
const ERROR_ICON_STREAK: u32 = 3;

/// A running engine plus the handles the sink needs.
pub struct EngineSession {
    handle: engine::EngineHandle,
    /// Server address this engine was spawned with, for change detection.
    host: String,
    port: u32,
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, glib::Enum, Display)]
#[enum_type(name = "EuphonicaStreamState")]
pub enum AudioStreamState {
    #[default]
    #[strum(to_string = "Not connected")]
    NotConnected,
    #[strum(to_string = "Connecting")]
    Connecting,
    #[strum(to_string = "Handshaking")]
    Handshaking,
    #[strum(to_string = "Connected, not playing")]
    ConnectedNotPlaying,
    #[strum(to_string = "Playing")]
    ConnectedPlaying,
    #[strum(to_string = "Error")]
    Error,
}

mod imp {

    use super::*;

    #[derive(Properties, Derivative)]
    #[derivative(Default)]
    #[properties(wrapper_type = super::AudioStream)]
    pub struct StreamController {
        #[property(get, builder(AudioStreamState::default()))]
        pub state: Cell<AudioStreamState>,
        #[property(get)]
        #[derivative(Default(value = "String::from(\"\").into()"))]
        pub state_desc: RefCell<String>,
        /// Resolved `host:port`
        #[property(get)]
        #[derivative(Default(value = "String::from(\"None\").into()"))]
        pub server: RefCell<String>,

        pub client_state: WeakRef<ClientState>,
        pub player: WeakRef<Player>,
        pub engine: RefCell<Option<EngineSession>>,
        pub engine_rx_handle: RefCell<Option<glib::JoinHandle<()>>>,
        pub sink: RefCell<Option<sink::StreamSink>>,
        pub format: RefCell<Option<SampleFormat>>,

        // Taps for to support multiple consumers of the same stream.
        pub playback_tap: Arc<Mutex<Tap>>,
        pub visualizer_tap: Arc<Mutex<Tap>>,

        #[property(get, name = "format")]
        pub format_str: RefCell<String>,
        /// How far ahead MPD will stream. If this exists (> 0) treat handshaking as complete.
        pub buffer_ms: Cell<i32>,
        /// Age of chunk being played back, from its start to current playhead, in estimated server time.
        #[property(get)]
        pub age_ms: Cell<i64>,
        pub failure_streak: Cell<u32>,

        /// Lately this has to be kept alive for the binds to work...
        #[derivative(Default(value = "OnceCell::new()"))]
        pub conn_settings: OnceCell<gtk::gio::Settings>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for StreamController {
        const NAME: &'static str = "EuphonicaStreamController";
        type Type = super::AudioStream;
    }

    #[glib::derived_properties]
    impl ObjectImpl for StreamController {
        fn dispose(&self) {
            eprintln!("[snapcast] Shutting down controller...");
            if let Some(session) = self.engine.take() {
                self.sink.take();
                session.handle.join();
            }
            // Reset the UI-facing state (engine already gone).
            self.obj().stop_engine(AudioStreamState::NotConnected, None);
        }
    }
}

glib::wrapper! {
    pub struct AudioStream(ObjectSubclass<imp::StreamController>);
}

impl Default for AudioStream {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl AudioStream {
    pub fn setup(&self, client: &MpdWrapper, player: &Player) {
        let imp = self.imp();
        imp.client_state.set(Some(&client.get_client_state()));
        imp.player.set(Some(player));

        self.bind_state();
        self.refresh();
    }

    fn playback_state(&self) -> PlaybackState {
        self.imp()
            .player
            .upgrade()
            .map(|p| p.state())
            .unwrap_or_default()
    }

    fn bind_state(&self) {
        let imp = self.imp();

        // MPD connection state + snapcast availability.
        if let Some(client_state) = imp.client_state.upgrade().as_ref() {
            let client_state = client_state.clone();
            client_state.connect_notify_local(
                Some("connection-state"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        this.refresh();
                    }
                ),
            );
            client_state.connect_notify_local(
                Some("supports-snapcast"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        this.refresh();
                    }
                ),
            );
        }

        // Play/pause/stop transitions also control child thread lifecycle
        if let Some(player) = imp.player.upgrade() {
            player.connect_notify_local(
                Some("playback-state"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        this.refresh();
                    }
                ),
            );
        }

        // Won't run in Standalone Mode
        let conn_settings = imp
            .conn_settings
            .get_or_init(|| settings_manager().child("client"));
        conn_settings.connect_changed(
            Some("mpd-use-own-server"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| {
                    this.refresh();
                }
            ),
        );

        // Output selection changes rebuild only the sink (the engine keeps
        // running); maybe_stream() no-ops unless we're actively streaming.
        for key in ["mpd-snapcast-output-server", "mpd-snapcast-output-device"] {
            conn_settings.connect_changed(
                Some(key),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        if this.imp().engine.borrow().is_some() {
                            this.maybe_stream();
                        }
                    }
                ),
            );
        }
    }

    /// Apply configurations, stops child thread, then restarts it if said config dictates
    /// that one be running.
    ///
    /// The actual body runs inside an idle slot, since some of CPAL's internals, most prominently
    /// the PulseAudio device handling code, uses futures::executor::block_on.
    pub fn refresh(&self) {
        let this = self.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(this) = this.upgrade() {
                this.refresh_inner();
            }
        });
    }

    fn refresh_inner(&self) {
        let imp = self.imp();
        // The weak ref may be gone if the idle source fires after the MPD
        // wrapper was dropped (e.g. during shutdown) — nothing to refresh then.
        let Some(cs) = imp.client_state.upgrade() else {
            return;
        };
        let Ok(config) = StreamConfig::init(true) else {
            self.stop_engine(
                AudioStreamState::Error,
                Some(String::from("Invalid stream configuration")),
            );
            return;
        };
        let connected = cs.connection_state() == ConnectionState::Connected;
        let snapcast_ok = cs.supports_snapcast();
        let standalone = settings_manager()
            .child("client")
            .boolean("mpd-use-own-server");
        // let engine_running = self.imp().engine.borrow().is_some();
        let playback = self.playback_state();

        let should_run = config.enabled
            && !standalone
            && connected
            && snapcast_ok
            && (playback == PlaybackState::Playing || playback == PlaybackState::Paused);
        // || (engine_running && playback == PlaybackState::Paused));

        if should_run {
            self.start_engine(config);
        } else {
            self.stop_engine(
                AudioStreamState::NotConnected,
                Some(String::from(
                    "Did not attempt to connect (e.g. MPD is not playing)",
                )),
            );
        }
    }

    fn start_engine(&self, config: StreamConfig) {
        let imp = self.imp();
        if let Some(session) = imp.engine.borrow().as_ref() {
            if session.host == config.host && session.port == config.port {
                return; // already running with this exact config
            }
            // The server address changed while running: fall through and
            // respawn engine
        }
        // Run this once to reset the various fields.
        // Pass state = Connecting to it since that's our future state (let it set that for us lol)
        self.stop_engine(AudioStreamState::Connecting, None);

        let (handle, events) = engine::spawn(
            config.host.clone(),
            config.port as u16,
            (*APP_UUID).clone(),
            vec![
                self.imp().playback_tap.clone(),
                self.imp().visualizer_tap.clone(),
            ],
        );
        imp.engine.replace(Some(EngineSession {
            handle,
            host: config.host,
            port: config.port,
        }));

        // Receive messages from the engine thread
        let _ =
            self.imp()
                .engine_rx_handle
                .replace(Some(glib::MainContext::default().spawn_local(clone!(
                    #[weak(rename_to = this)]
                    self,
                    async move {
                        while let Ok(event) = events.recv().await {
                            this.handle_engine_event(&event);
                        }
                    }
                ))));
    }

    fn set_format(&self, format: Option<SampleFormat>) {
        self.imp().format_str.replace(
            format
                .map(|f| {
                    prettify_audio_format(&AudioFormat {
                        rate: f.rate(),
                        bits: f.bits() as u8,
                        chans: f.channels() as u8,
                    })
                })
                .unwrap_or("Unknown".into()),
        );
        self.notify("format");
        self.imp().format.replace(format);
    }

    fn set_state(&self, new: AudioStreamState) {
        let old = self.imp().state.replace(new);
        if old != new {
            self.notify_state();
        }
    }

    fn set_state_desc(&self, new: String) {
        self.imp().state_desc.replace(new);
        self.notify_state_desc();
    }

    fn set_server(&self, new: String) {
        self.imp().server.replace(new);
        self.notify_server();
    }

    fn stop_engine(&self, state: AudioStreamState, state_desc: Option<String>) {
        let imp = self.imp();
        // Stop listening to the about-to-be-shut-down engine
        // else latecomer messages from the old engine can still affect our state
        if let Some(handle) = imp.engine_rx_handle.take() {
            handle.abort();
        }
        if let Some(mut session) = imp.engine.take() {
            session.handle.stop();
        }
        self.set_format(None);
        imp.sink.take();
        imp.buffer_ms.set(0);

        self.set_state(state);
        if state != AudioStreamState::Error {
            imp.failure_streak.set(0);
        }
        self.set_state_desc(state_desc.unwrap_or_else(|| String::from("")));
        self.set_server(String::from("None"));
    }

    fn handle_engine_event(&self, event: &EngineEvent) {
        let imp = self.imp();
        if imp.engine.borrow().as_ref().is_none() {
            return;
        }
        match event {
            EngineEvent::Connected { host, port } => {
                // Got connection but can't play just yet
                self.set_state(AudioStreamState::Handshaking);
                self.set_state_desc(String::from(
                    "Waiting for format and buffer length information",
                ));
                self.set_server(format!("{}:{}", host, port));
            }
            EngineEvent::ServerSettings { buffer_ms } => {
                imp.buffer_ms.set(*buffer_ms);
                self.maybe_stream();
            }
            EngineEvent::StreamStarted { format } => {
                self.set_format(Some(*format));
                // Recreate sink if needed
                self.maybe_stream();
            }
            EngineEvent::TimeSyncComplete { diff_ms } => {
                eprintln!(
                    "[snapcast] Time sync complete. Server time base offset is {diff_ms:.1} ms."
                );
            }
            EngineEvent::Stats { age_ms } => {
                imp.age_ms.set(*age_ms);
                self.notify_age_ms();
            }
            EngineEvent::Disconnected { reason } => {
                // Engine said it was disconnected but is still running.
                imp.failure_streak.set(imp.failure_streak.get() + 1);
                // Audio is gone with the connection.
                imp.sink.take();
                // Wait for engine to retry. Meanwhile, update UI.
                // Note: refresh() will also be called on playbackstate changes,
                // so upon playback being Stopped, our Player controller will also
                // notify => trigger StreamController::refresh() => "did not meet conditions".
                // In other words the above path already takes care of shutting the
                // engine down so we won't hammer reconnection when there ain't no
                // stream to connect.
                eprintln!("[snapcast] Connection lost: {reason}");
                let retries = imp.failure_streak.get();
                self.set_state_desc(format!(
                    "Connection lost, retried {} time{}",
                    retries,
                    if retries > 1 { "s" } else { "" }
                ));
                if retries >= ERROR_ICON_STREAK {
                    self.set_state(AudioStreamState::Error);
                } else {
                    self.set_state(AudioStreamState::Connecting);
                }
            }
            EngineEvent::Crashed => {
                // Exit not caused by us calling stop_engine() => cleanup ourselves & alert UI
                if imp.engine.take().is_some() {
                    imp.sink.take();
                    imp.buffer_ms.set(0);
                    self.set_format(None);
                    self.set_state(AudioStreamState::Error);
                    self.set_state_desc(String::from("Engine stopped unexpectedly"));
                    self.set_server(String::from("None"));
                }
                // Normal engine stop would have had the cleanup and state setting performed
                // by stop_engine() already.
            }
        }
    }

    /// If handshake is complete (format known), actually start streaming.///
    /// Deferred to an idle source too, see docstring on refresh().
    fn maybe_stream(&self) {
        let this = self.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(this) = this.upgrade() {
                this.maybe_stream_inner();
            }
        });
    }

    fn maybe_stream_inner(&self) {
        let imp = self.imp();
        let format = {
            match (imp.buffer_ms.get() > 0, imp.format.borrow().as_ref()) {
                (true, Some(format)) => format.clone(),
                _ => return,
            }
        };
        self.set_state_desc(String::from("Stream is playing normally"));
        self.set_state(AudioStreamState::ConnectedPlaying);
        imp.failure_streak.set(0);

        // Get current output config. This call also
        // No config reset allowed here, as this func is also run on changes to the config itself.
        // Allowing it to mutate config will result in a recursed call.
        let Some(device) = StreamConfig::init(false)
            .ok()
            .map(|c| c.output_device)
            .flatten()
        else {
            return;
        };

        let Ok(device_id) = device.id() else {
            return;
        };

        // Ensure sink is compatible with current format AND selection.
        // Take care to end borrow before take().
        let rebuild = imp.sink.borrow().as_ref().map_or(true, |existing| {
            existing.format() != format || !existing.selection_matches(&device_id)
        });
        if !rebuild {
            // No need to rebuild sink
            return;
        }
        imp.sink.take();
        if let Some(session) = imp.engine.borrow().as_ref() {
            match sink::build(
                imp.playback_tap.clone(),
                format,
                device,
            ) {
                Ok(sink) => {
                    println!("[snapcast] playing on {}", sink.device_name());
                    imp.sink.replace(Some(sink));
                }
                Err(e) => {
                    eprintln!("[snapcast] sink build failed: {e}");
                    self.set_state(AudioStreamState::Error);
                    self.set_state_desc(format!("Audio output error: {e}"));
                }
            }
        }
    }
}
