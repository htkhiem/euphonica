/* config.rs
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

// Config handling utilities for convenience (instead of being scattered around the code).

use gtk::{gio::prelude::SettingsExt, glib};

use crate::utils::settings_manager;

pub const DEFAULT_STREAM_PORT: u32 = 1704;

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u32,
}

impl StreamConfig {
    /// Read GSettings to produce a populated StreamConfig object.
    pub fn init() -> Result<Self, &'static str> {
        let s = settings_manager().child("client");
        let stream_host = s.string("mpd-snapcast-stream-host");
        let resolved_host: glib::GString;
        if stream_host.is_empty() {
            if s.boolean("mpd-use-unix-socket") {
                return Err("Explicit host needed when connected to MPD via Unix socket");
            }
            resolved_host = s.string("mpd-host");
            if resolved_host.is_empty() {
                return Err("No host specified");
            }
        } else {
            resolved_host = stream_host;
        }
        Ok(Self {
            enabled: s.boolean("mpd-stream-snapcast"),
            host: resolved_host.to_string(),
            port: s.uint("mpd-snapcast-stream-port"),
        })
    }
}

/// Generate the `mpd.conf` snippet for the server side.
pub fn server_config_snippet(port: u32) -> String {
    let mut s = String::from("audio_output {\n");
    s.push_str("        type            \"snapcast\"\n");
    s.push_str("        name            \"Euphonica Stream\"\n");
    if port != DEFAULT_STREAM_PORT {
        s.push_str(&format!("        port            \"{port}\"\n"));
    }
    // TODO: vary this?
    s.push_str("        format          \"48000:16:2\"\n}}\n");
    s
}
