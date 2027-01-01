/* window.rs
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

use crate::{
    application::EuphonicaApplication,
    common::ConnectionState,
    preferences::{StatusIconState, set_status_icon},
    stream::AudioStreamState,
    utils::settings_manager,
};
use adw::{prelude::*, subclass::prelude::*};
use glib::WeakRef;
use gtk::{
    gdk,
    gio::{self},
    glib::{self, clone},
};
use std::cell::Cell;
use std::io::Write;

mod imp {
    use std::{cell::RefCell, fs::File, str::FromStr};

    use ashpd::desktop::file_chooser::SelectedFiles;
    use cpal::{
        HostId,
        traits::{DeviceTrait, HostTrait},
    };
    use gtk::glib::closure_local;
    use mpd::Subsystem;

    use crate::{
        client::{
            ClientState,
            password::{get_mpd_password_async, set_mpd_password},
        },
        common::{
            ConnectionState,
            list_models::{DualStringList, DualStringObject},
        },
        preferences::{AudioOutputs, StatusIconState, set_status_icon},
        server::config::{MpdConfig, OutputConfig},
        stream::config as stream_config,
        utils::{
            cpal_alsa_output_devices, cpal_pipewire_output_devices, cpal_pulseaudio_output_devices,
            get_standalone_config_path, tokio_runtime,
        },
    };

    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/htkhiem/Euphonica/gtk/onboarding-window.ui")]
    pub struct EuphonicaOnboardingWindow {
        // Top level widgets
        #[template_child]
        pub page_stack: TemplateChild<adw::ViewStack>,

        // Page 0: welcome
        #[template_child]
        pub p0_next: TemplateChild<gtk::Button>,

        //  Page 1: app mode
        #[template_child]
        pub standalone_mode_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub client_mode_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub standalone_mode: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub client_mode: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub p1_prev: TemplateChild<gtk::Button>,
        #[template_child]
        pub p1_next: TemplateChild<gtk::Button>,

        // Page 2: server/connection settings depending on selection
        // 2.1: standalone mode settings
        #[template_child]
        pub standalone_mode_settings: TemplateChild<gtk::Box>,
        #[template_child]
        pub mpd_library_path: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_library_browse: TemplateChild<gtk::Button>,
        #[template_child]
        pub config_outputs_row: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub standalone_status: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub standalone_status_icon: TemplateChild<gtk::Image>,
        #[template_child]
        pub outputs_box: TemplateChild<AudioOutputs>,
        #[template_child]
        pub add_output: TemplateChild<gtk::Button>,
        #[template_child]
        pub outputs_back: TemplateChild<gtk::Button>,
        #[template_child]
        pub mpd_override_exec_path: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub mpd_exec_path: TemplateChild<adw::EntryRow>,
        // 2.2: client mode settings. TODO: can we avoid replicating the settings here?
        #[template_child]
        pub client_mode_settings: TemplateChild<gtk::Box>,
        #[template_child]
        pub mpd_use_unix_socket: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub mpd_unix_socket: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mpd_host: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mpd_port: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mpd_password: TemplateChild<adw::PasswordEntryRow>,
        #[template_child]
        pub mpd_status: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_status_icon: TemplateChild<gtk::Image>,
        #[template_child]
        pub mpd_download_album_art: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub mpd_backup_meta_as_stickers: TemplateChild<adw::SwitchRow>,
        // Snapcast streaming, only in client mode
        #[template_child]
        pub streaming_group: TemplateChild<adw::PreferencesGroup>,
        #[template_child]
        pub mpd_snapcast_stream: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub mpd_snapcast_stream_host: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mpd_snapcast_stream_port: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub mpd_snapcast_output_server: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub mpd_snapcast_output_device: TemplateChild<adw::ComboRow>,
        /// Flags used to break the notify loop (programmatic set->notify->set->notify->...).
        /// Copied from the OG impl from `client.rs` but I'm frankly not sure if it's needed
        /// here considering this window's short-lived nature.
        pub suppress_server_writeback: Cell<bool>,
        pub suppress_device_writeback: Cell<bool>,
        #[template_child]
        pub mpd_snapcast_stream_server_config: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_snapcast_stream_copy: TemplateChild<gtk::Button>,
        #[template_child]
        pub mpd_snapcast_stream_status: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub mpd_snapcast_stream_status_icon: TemplateChild<gtk::Image>,
        #[template_child]
        pub mpd_snapcast_state_desc: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_snapcast_connection: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_snapcast_format: TemplateChild<adw::ActionRow>,
        #[template_child]
        pub mpd_snapcast_buffer_age: TemplateChild<adw::ActionRow>,
        // Common next/prev
        #[template_child]
        pub p2_prev: TemplateChild<gtk::Button>,
        #[template_child]
        pub p2_next: TemplateChild<gtk::Button>,

        // Page 3: library organisation
        #[template_child]
        pub release_folder_library_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub mixed_library_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub release_folder_library_mode: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub mixed_library_mode: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub p3_prev: TemplateChild<gtk::Button>,
        #[template_child]
        pub p3_next: TemplateChild<gtk::Button>,

        // Page 4: Touchscreen mode
        #[template_child]
        pub only_touchscreen_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub pointer_available_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub only_touchscreen: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub pointer_available: TemplateChild<gtk::CheckButton>,
        #[template_child]
        pub p4_prev: TemplateChild<gtk::Button>,
        #[template_child]
        pub finish_btn: TemplateChild<gtk::Button>,

        // Page 5: init DB (shown only in Standalone Mode)
        #[template_child]
        pub init_db_status: TemplateChild<adw::StatusPage>,

        // Error flags
        pub valid_exec_path: Cell<bool>, // for now simply check if not empty
        pub has_library_path: Cell<bool>,
        pub valid_host: Cell<bool>,
        pub valid_port: Cell<bool>,
        pub valid_unix_socket: Cell<bool>,
        pub valid_stream_host: Cell<bool>,
        pub valid_stream_port: Cell<bool>,

        pub standalone_cfg: RefCell<MpdConfig>,
        pub app: WeakRef<EuphonicaApplication>,
        pub onboard_success: Cell<bool>,
        pub init_db_handle: RefCell<Option<glib::JoinHandle<()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for EuphonicaOnboardingWindow {
        const NAME: &'static str = "EuphonicaOnboardingWindow";
        type Type = super::EuphonicaOnboardingWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for EuphonicaOnboardingWindow {
        fn constructed(&self) {
            self.parent_constructed();
            let _ = self.standalone_cfg.replace(MpdConfig::new_minimal());

            // Prev/next buttons. This is ugly as heck but I'm lazy + there aren't that many pages.
            self.p0_next.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("app_mode");
                }
            ));
            self.p1_prev.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("welcome");
                }
            ));
            self.p1_next.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("server_conn");
                }
            ));
            self.p2_next.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |btn| {
                    // Page 2's config has to go green before we allow the wizard to proceed.
                    btn.set_sensitive(false);
                    // Attempt to start server. If successful, will proceed to next page after a delay
                    // (to let the user see the status row turning green)
                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        #[weak]
                        btn,
                        async move {
                            if let Some(app) = this.app.upgrade() {
                                if this.standalone_mode.is_active() {
                                    let config_path = get_standalone_config_path();
                                    let mut cfg = this.standalone_cfg.borrow_mut();
                                    // Apply all settings.
                                    // Library path has already been applied the moment the browse window closed so skip it here.
                                    // Outputs
                                    cfg.audio_outputs = this.outputs_box.get_config();
                                    // No resampler config in onboarding.
                                    // cfg.resampler = None;
                                    let mut output = File::create(&config_path)
                                        .expect("Unable to write to config file");
                                    write!(output, "{}", cfg).unwrap();
                                } else if this.mpd_snapcast_stream.is_active() {
                                    // Client mode + streaming
                                    // In the wizard, the "Test config" button does both the MPD refresh and stream refresh.
                                    let host = this.mpd_snapcast_stream_host.text();
                                    let Ok(port) = this
                                        .mpd_snapcast_stream_port
                                        .text()
                                        .parse::<u32>()
                                    else {
                                        eprintln!("Refusing to save stream settings: invalid port number.");
                                        btn.set_sensitive(true);
                                        return;
                                    };
                                    if host.is_empty() && this.mpd_use_unix_socket.is_active() {
                                        eprintln!("Refusing to save stream settings: explicit stream host required in Unix-socket mode.");
                                        btn.set_sensitive(true);
                                        return;
                                    }
                                    let conn_settings = settings_manager().child("client");
                                    let _ =
                                        conn_settings.set_string("mpd-snapcast-stream-host", &host);
                                    let _ =
                                        conn_settings.set_uint("mpd-snapcast-stream-port", port);
                                    app.get_stream().refresh();
                                }
                                if app.refresh().await.is_ok() {
                                    glib::timeout_add_local_once(
                                        std::time::Duration::from_millis(400),
                                        clone!(
                                            #[weak]
                                            this,
                                            #[weak]
                                            btn,
                                            move || {
                                                this.goto_page("library");
                                                // Keep button disabled until out of sight
                                                btn.set_sensitive(true);
                                            }
                                        ),
                                    );
                                    return;
                                }
                            }
                            // Else allow retry immediately, no timeout
                            btn.set_sensitive(true);
                        }
                    ));
                }
            ));
            self.p2_prev.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("app_mode");
                }
            ));
            self.finish_btn.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    // If in standalone mode, force a full library scan first before showing the window.
                    if this.standalone_mode.is_active() {
                        this.goto_page("init-db");
                        if let Some(app) = this.app.upgrade() {
                            let client_state = app.get_client().get_client_state();
                            client_state.connect_closure(
                                "idle",
                                false,
                                closure_local!(
                                    #[weak]
                                    this,
                                    move |_: ClientState, subsys: glib::BoxedAnyObject| {
                                        if subsys.borrow::<Subsystem>().clone()
                                            == Subsystem::Database
                                        {
                                            // Scan finished: stop the progress polling loop, then proceed.
                                            if let Some(id) = this.init_db_handle.take() {
                                                id.abort();
                                            }
                                            this.onboard_success.set(true);
                                            this.obj().close();
                                        }
                                    }
                                ),
                            );
                            let _ = app.update_db();
                            // Poll the live song count every ~5s and report it below the spinner.
                            // Additionally fetch status to see if there's still any DB update in progress.
                            // DB update may end silently (no idle message) on an empty folder, for example.
                            let client = app.get_client();
                            this.init_db_handle
                                .replace(Some(glib::spawn_future_local(clone!(
                                    #[weak]
                                    this, // will end loop when window is destroyed or this handle is aborted.
                                    async move {
                                        loop {
                                            if client
                                                .get_status()
                                                .await
                                                .map(|status| status.updating_db)
                                                .unwrap_or(None)
                                                .is_none()
                                            {
                                                // Temporary. Ideally we should go back to the config page.
                                                this.onboard_success.set(true);
                                                this.obj().close();
                                            }
                                            if let Ok(n) = client.count_songs().await {
                                                this.init_db_status.set_description(Some(
                                                    &format!("Found {} song(s)", n),
                                                ));
                                            }
                                            glib::timeout_future_seconds(5).await;
                                        }
                                    }
                                ))));
                        }
                    } else {
                        // In client mode, immediately proceed to main app (assume server already knows library).
                        this.onboard_success.set(true);
                        this.obj().close();
                    }
                }
            ));
            self.p3_prev.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("server_conn");
                }
            ));

            self.p3_next.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("touchscreen");
                }
            ));
            self.p4_prev.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("library");
                }
            ));

            let client_settings = settings_manager().child("client");

            // Page 1
            for (btn, option) in [
                (self.standalone_mode_btn.get(), self.standalone_mode.get()),
                (self.client_mode_btn.get(), self.client_mode.get()),
            ] {
                let p1_next = self.p1_next.get();
                btn.connect_clicked(move |_| {
                    p1_next.set_sensitive(true);
                    option.set_active(true);
                });
            }
            client_settings
                .bind("mpd-use-own-server", &self.standalone_mode.get(), "active")
                .build();

            // Page 2
            // Changes to settings under this page are immediatelly written to the settings backend
            // as there is no risk of unsaved settings breaking the next startup. Thing is, we won't
            // progress out of this onboarding wizard until a connection has been established, so there
            // is no notion of "next startup is broken due to half-edited configs that the user didn't
            // explicitly save last time". Sounds messy, but I dunno how to put this better, sorry.
            // Standalone mode
            // Library browse: initial state is invalid (unspecified)
            self.mpd_library_browse.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    let (sender, receiver) = oneshot::channel();
                    tokio_runtime().spawn(async move {
                        sender
                            .send(
                                SelectedFiles::open_file()
                                    .title("Select folder containing your music")
                                    .directory(true)
                                    .modal(true)
                                    .multiple(false)
                                    .send()
                                    .await
                                    .expect("ashpd folder open await failure")
                                    .response(),
                            )
                            .expect("Broken oneshot sender");
                    });

                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        async move {
                            if let Ok(folders) = receiver.await.expect("Broken oneshot receiver") {
                                let uris = folders.uris();
                                if !uris.is_empty() {
                                    let uri = uris[0].as_str();
                                    if let Ok(uri) =
                                        urlencoding::decode(if uri.starts_with("file://") {
                                            &uri[7..]
                                        } else {
                                            uri
                                        })
                                        .map(String::from)
                                    {
                                        this.set_music_library_path(Some(&uri));
                                        let mut cfg = this.standalone_cfg.borrow_mut();
                                        cfg.music_directory = uri;
                                    }
                                }
                            }
                        }
                    ));
                }
            ));
            // Override exec path
            client_settings
                .bind(
                    "mpd-override-exec-path",
                    &self.mpd_override_exec_path.get(),
                    "active",
                )
                .build();
            let mpd_exec_path = self.mpd_exec_path.get();
            client_settings
                .bind("mpd-exec-path", &mpd_exec_path, "text")
                .build();
            self.on_exec_path_changed();
            mpd_exec_path.connect_text_length_notify(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_exec_path_changed();
                }
            ));
            // Configure outputs
            self.config_outputs_row.connect_activated(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("outputs");
                }
            ));
            let outputs_box = self.outputs_box.get();
            // Populate the audio outputs subpage eagerly from the config generated by ::new_minimal().
            outputs_box.init_from_config(&self.standalone_cfg.borrow());
            outputs_box
                .bind_property("n-outputs", &self.config_outputs_row.get(), "subtitle")
                .transform_to(|_, val: u32| {
                    // TODO: translatable
                    Some(format!("{} output(s)", val).to_value())
                })
                .sync_create()
                .build();
            self.on_outputs_box_is_valid_changed(outputs_box.is_valid());
            outputs_box.connect_notify_local(
                Some("is-valid"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |obox, _| {
                        this.on_outputs_box_is_valid_changed(obox.is_valid());
                    }
                ),
            );
            self.add_output.connect_clicked(move |_| {
                outputs_box.add(&OutputConfig::default(), true);
            });
            self.outputs_back.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.goto_page("server_conn");
                }
            ));
            // Client mode
            client_settings
                .bind(
                    "mpd-use-unix-socket",
                    &self.mpd_use_unix_socket.get(),
                    "active",
                )
                .build();
            self.mpd_use_unix_socket.connect_active_notify(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.update_test_config_btn_sensitivity();
                }
            ));
            self.on_unix_socket_changed();
            self.mpd_unix_socket.connect_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_unix_socket_changed();
                }
            ));
            client_settings
                .bind("mpd-unix-socket", &self.mpd_unix_socket.get(), "text")
                .build();
            self.on_hostname_changed();
            self.mpd_host.connect_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_hostname_changed();
                }
            ));
            client_settings
                .bind("mpd-host", &self.mpd_host.get(), "text")
                .build();
            self.on_port_changed();
            self.mpd_port.connect_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_port_changed();
                }
            ));
            client_settings
                .bind("mpd-port", &self.mpd_port.get(), "text")
                .mapping(|var, _| Some(var.get::<u32>().unwrap().to_string().to_value()))
                .set_mapping(|val, _| {
                    Some(
                        val.get::<&str>()
                            .map(|s| s.parse::<u32>().ok())
                            .ok()
                            .flatten()
                            .unwrap_or(6600)
                            .to_variant(),
                    )
                })
                .build();
            client_settings
                .bind(
                    "mpd-download-album-art",
                    &self.mpd_download_album_art.get(),
                    "active",
                )
                .build();
            client_settings
                .bind(
                    "mpd-backup-metadata",
                    &self.mpd_backup_meta_as_stickers.get(),
                    "active",
                )
                .build();
            let password_field = self.mpd_password.get();
            glib::spawn_future_local(async move {
                match get_mpd_password_async().await {
                    Ok(maybe_password) => {
                        // At startup the password entry is disabled with a tooltip stating that
                        // the credential store is not available.
                        password_field.set_sensitive(true);
                        password_field.set_tooltip_text(None);
                        if let Some(password) = maybe_password {
                            password_field.set_text(&password);
                        }
                    }
                    Err(_e) => {
                        // println!("{e:?}");
                    }
                }
            });
            self.mpd_password.connect_changed(move |entry| {
                if entry.is_sensitive() {
                    glib::spawn_future_local(clone!(
                        #[weak]
                        entry,
                        async move {
                            if entry.is_sensitive() {
                                let password = entry.text();
                                let password: Option<&str> = if password.is_empty() {
                                    None
                                } else {
                                    Some(password.as_str())
                                };
                                let _ = set_mpd_password(password).await;
                            }
                        }
                    ));
                }
            });

            // Snapcast streaming.
            // Wiring mirrors the preferences window, except that there is no dedicated Apply button.
            // Everything is applied by the Test config button instead.
            self.mpd_snapcast_output_server
                .set_expression(Some(&gtk::PropertyExpression::new(
                    DualStringObject::static_type(),
                    gtk::Expression::NONE,
                    "display",
                )));
            self.mpd_snapcast_output_device
                .set_expression(Some(&gtk::PropertyExpression::new(
                    DualStringObject::static_type(),
                    gtk::Expression::NONE,
                    "display",
                )));
            // Populate from settings; like the preferences window, the values
            // are only written back when Test config is clicked.
            self.mpd_snapcast_stream_host
                .set_text(&client_settings.string("mpd-snapcast-stream-host"));
            self.mpd_snapcast_stream_port
                .set_text(&client_settings.uint("mpd-snapcast-stream-port").to_string());
            client_settings
                .bind(
                    "mpd-stream-snapcast",
                    &self.mpd_snapcast_stream.get(),
                    "active",
                )
                .build();
            // Toggling streaming on/off decides whether the stream rows gate
            // the Test config button.
            self.mpd_snapcast_stream.connect_active_notify(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.update_test_config_btn_sensitivity();
                }
            ));
            self.on_stream_host_changed();
            self.mpd_snapcast_stream_host.connect_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_stream_host_changed();
                }
            ));
            self.on_stream_port_changed();
            self.mpd_snapcast_stream_port.connect_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.on_stream_port_changed();
                }
            ));

            // Stream output selection: library + device
            self.populate_cpal_hosts();
            self.populate_stream_output_devices();
            self.mpd_snapcast_output_server
                .connect_selected_notify(clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_| {
                        if !this.suppress_server_writeback.get() {
                            let out_s = this.current_output_server();
                            let _ = settings_manager()
                                .child("client")
                                .set_string("mpd-snapcast-output-server", &out_s.id().to_string());
                        }
                        this.populate_stream_output_devices();
                    }
                ));
            self.mpd_snapcast_output_device
                .connect_selected_notify(clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_| {
                        if !this.suppress_device_writeback.get()
                            && let Some(id) = this
                                .mpd_snapcast_output_device
                                .selected_item()
                                .and_downcast::<DualStringObject>()
                                .map(|dso| dso.internal())
                        {
                            let _ = settings_manager()
                                .child("client")
                                .set_string("mpd-snapcast-output-device", &id);
                        }
                    }
                ));

            self.mpd_snapcast_stream_copy.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    let port = this
                        .mpd_snapcast_stream_port
                        .text()
                        .parse::<u32>()
                        .unwrap_or(stream_config::DEFAULT_STREAM_PORT);
                    let snippet = stream_config::server_config_snippet(port);
                    if let Some(display) = gdk::Display::default() {
                        display.clipboard().set_text(&snippet);
                    }
                }
            ));

            // Page 3
            let library_settings = settings_manager().child("library");
            library_settings
                .bind(
                    "optimize-embedded-cover-loading",
                    &self.release_folder_library_mode.get(),
                    "active",
                )
                .flags(gio::SettingsBindFlags::SET)
                .build();

            for (btn, option) in [
                (
                    self.release_folder_library_btn.get(),
                    self.release_folder_library_mode.get(),
                ),
                (self.mixed_library_btn.get(), self.mixed_library_mode.get()),
            ] {
                let next_btn = self.p3_next.get();
                btn.connect_clicked(move |_| {
                    next_btn.set_sensitive(true);
                    option.set_active(true);
                });
            }

            // Page 4
            let ui_settings = settings_manager().child("ui");
            ui_settings
                .bind("is-touchscreen", &self.only_touchscreen.get(), "active")
                .flags(gio::SettingsBindFlags::SET)
                .build();

            for (btn, option) in [
                (self.only_touchscreen_btn.get(), self.only_touchscreen.get()),
                (
                    self.pointer_available_btn.get(),
                    self.pointer_available.get(),
                ),
            ] {
                let finish_btn = self.finish_btn.get();
                btn.connect_clicked(move |_| {
                    finish_btn.set_sensitive(true);
                    option.set_active(true);
                });
            }
        }
    }
    impl WidgetImpl for EuphonicaOnboardingWindow {}
    impl WindowImpl for EuphonicaOnboardingWindow {}
    impl ApplicationWindowImpl for EuphonicaOnboardingWindow {}
    impl AdwApplicationWindowImpl for EuphonicaOnboardingWindow {}

    impl EuphonicaOnboardingWindow {
        fn goto_page(&self, name: &'static str) {
            if self
                .page_stack
                .visible_child_name()
                .is_none_or(|curr_name| curr_name.as_str() != name)
            {
                self.page_stack.set_visible_child_name(name);
            }
        }
        fn update_test_config_btn_sensitivity(&self) {
            // Which flag to read depends on mode
            let conn_ok = if self.standalone_mode.is_active() {
                self.has_library_path.get()
                    && self.outputs_box.is_valid()
                    && (!self.mpd_override_exec_path.is_active() || self.valid_exec_path.get())
            } else if self.mpd_use_unix_socket.is_active() {
                self.valid_unix_socket.get()
            } else {
                self.valid_host.get() && self.valid_port.get()
            };
            // The streaming rows only gate the button when streaming is
            // enabled
            let stream_ok = self.standalone_mode.is_active()
                || !self.mpd_snapcast_stream.is_active()
                || (self.valid_stream_host.get() && self.valid_stream_port.get());
            self.p2_next.set_sensitive(conn_ok && stream_ok);
        }

        fn set_music_library_path(&self, path: Option<&str>) {
            let library_path_row = self.mpd_library_path.get();
            if let Some(path) = path {
                library_path_row.set_subtitle(path);
                if library_path_row.has_css_class("error") {
                    library_path_row.remove_css_class("error");
                }
                self.has_library_path.set(true);
            } else {
                library_path_row.set_subtitle("(unset)");
                if !library_path_row.has_css_class("error") {
                    library_path_row.add_css_class("error");
                }
                self.has_library_path.set(false);
            }
            self.update_test_config_btn_sensitivity();
        }

        fn on_exec_path_changed(&self) {
            let entry_row = self.mpd_exec_path.get();
            if entry_row.text_length() > 0 {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
                self.valid_exec_path.set(true);
            } else {
                if !entry_row.has_css_class("error") {
                    entry_row.add_css_class("error");
                }
                self.valid_exec_path.set(false);
            }
            self.update_test_config_btn_sensitivity();
        }

        fn on_outputs_box_is_valid_changed(&self, is_valid: bool) {
            let row = self.config_outputs_row.get();
            if is_valid {
                if row.has_css_class("error") {
                    row.remove_css_class("error");
                }
            } else {
                if !row.has_css_class("error") {
                    row.add_css_class("error");
                }
            }
            self.update_test_config_btn_sensitivity();
        }

        pub fn on_standalone_status_changed(&self, running: bool) {
            if running {
                self.standalone_status.set_subtitle("Running");
                set_status_icon(&self.standalone_status_icon.get(), StatusIconState::Full);
            } else {
                self.standalone_status.set_subtitle("Failing");
                set_status_icon(
                    &self.standalone_status_icon.get(),
                    StatusIconState::Disabled,
                );
            }
            self.update_test_config_btn_sensitivity();
        }

        fn on_hostname_changed(&self) {
            let entry_row = self.mpd_host.get();
            if entry_row.text_length() > 0 {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
                self.valid_host.set(true);
            } else {
                if !entry_row.has_css_class("error") {
                    entry_row.add_css_class("error");
                }
                self.valid_host.set(false);
            }
            self.update_test_config_btn_sensitivity();
        }

        fn on_port_changed(&self) {
            let entry_row = self.mpd_port.get();
            if entry_row.text().parse::<u32>().is_err() {
                if !entry_row.has_css_class("error") {
                    entry_row.add_css_class("error");
                }
                self.valid_port.set(false);
            } else {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
                self.valid_port.set(true);
            }
            self.update_test_config_btn_sensitivity();
        }

        fn on_unix_socket_changed(&self) {
            let entry_row = self.mpd_unix_socket.get();
            if entry_row.text_length() == 0 {
                if !entry_row.has_css_class("error") {
                    entry_row.add_css_class("error");
                }
                self.valid_unix_socket.set(false);
            } else {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
                self.valid_unix_socket.set(true);
            }
            self.update_test_config_btn_sensitivity();
            self.on_stream_host_changed();
        }

        pub fn on_connection_state_changed(&self, cs: &ClientState) {
            match cs.connection_state() {
                ConnectionState::NotConnected => {
                    self.mpd_status.set_subtitle("Failed to connect");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::Connecting => {
                    self.mpd_status.set_subtitle("Connecting...");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Loading);
                }
                ConnectionState::Unauthenticated => {
                    self.mpd_status.set_subtitle("Authentication failed");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::CredentialStoreError => {
                    self.mpd_status.set_subtitle("Credential store error");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::WrongPassword => {
                    self.mpd_status.set_subtitle("Incorrect password");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::ConnectionRefused => {
                    self.mpd_status.set_subtitle("Connection refused");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::SocketNotFound => {
                    self.mpd_status.set_subtitle("Socket not found");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Disabled);
                }
                ConnectionState::Connected => {
                    self.mpd_status.set_subtitle("Connected");
                    set_status_icon(&self.mpd_status_icon.get(), StatusIconState::Full);
                }
            }
            self.update_test_config_btn_sensitivity();
        }

        pub fn on_stream_host_changed(&self) {
            let entry_row = self.mpd_snapcast_stream_host.get();
            // Empty is valid
            let valid = !entry_row.text().is_empty() || !self.mpd_use_unix_socket.is_active();
            if valid {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
            } else if !entry_row.has_css_class("error") {
                entry_row.add_css_class("error");
            }
            self.valid_stream_host.set(valid);
            self.update_test_config_btn_sensitivity();
        }

        pub fn on_stream_port_changed(&self) {
            let entry_row = self.mpd_snapcast_stream_port.get();
            let valid = entry_row.text().parse::<u32>().is_ok();
            if valid {
                if entry_row.has_css_class("error") {
                    entry_row.remove_css_class("error");
                }
            } else if !entry_row.has_css_class("error") {
                entry_row.add_css_class("error");
            }
            self.valid_stream_port.set(valid);
            self.update_test_config_btn_sensitivity();
        }

        /// Populate the library combo from the CPAL hosts available on this system.
        pub fn populate_cpal_hosts(&self) {
            let hosts = cpal::available_hosts()
                .iter()
                .map(|h| (h.name(), h.to_string()))
                .collect::<Vec<(&str, String)>>();
            let model = DualStringList::from_str_pairs(
                &hosts
                    .iter()
                    .map(|p| (p.0, p.1.as_str()))
                    .collect::<Vec<(&str, &str)>>(),
            );
            self.mpd_snapcast_output_server.set_model(Some(&model));
            let current = &settings_manager()
                .child("client")
                .string("mpd-snapcast-output-server");
            let idx = model.find(current);
            let idx = if idx == u32::MAX {
                model.find(cpal::default_host().id().name())
            } else {
                idx
            };
            // Suppress the notify handler for programmatic setting.
            self.suppress_server_writeback.set(true);
            self.mpd_snapcast_output_server.set_selected(idx);
            self.suppress_server_writeback.set(false);
        }

        pub fn current_output_server(&self) -> cpal::Host {
            self.mpd_snapcast_output_server
                .selected_item()
                .and_downcast::<DualStringObject>()
                .map(|dso| HostId::from_str(&dso.internal()).ok())
                .flatten()
                .map(|id| cpal::host_from_id(id).ok())
                .flatten()
                .unwrap_or(cpal::default_host())
        }

        /// Populate the device combo with what the selected server reports.
        pub fn populate_stream_output_devices(&self) {
            let current = settings_manager()
                .child("client")
                .string("mpd-snapcast-output-device")
                .to_string();
            let host = self.current_output_server();
            // Euphonica's cpal build offers exactly these three hosts (see
            // populate_cpal_hosts).
            let options = match host.id() {
                HostId::Alsa => {
                    cpal_alsa_output_devices(Some(current.trim_start_matches("alsa:")), true)
                }
                HostId::PipeWire => {
                    // Keep cpal's synthetic default entries: they work for
                    // streaming (cpal autoconnects to the current default)
                    // and the default-device fallback below relies on them.
                    cpal_pipewire_output_devices(true)
                }
                HostId::PulseAudio => cpal_pulseaudio_output_devices(),
            }
            .into_iter()
            .map(|(display, id)| (display, id.to_string()))
            .collect::<Vec<(String, String)>>();
            let model = DualStringList::from_string_pairs(&options);
            self.mpd_snapcast_output_device.set_model(Some(&model));

            // Select the last used device if the library still reports it
            let idx = model.find(&current);
            let idx = if idx == u32::MAX {
                if let Some(id) = host.default_output_device().map(|d| d.id().ok()).flatten() {
                    model.find(&id.to_string())
                } else {
                    idx
                }
            } else {
                idx
            };
            // Suppress the notify handler for programmatic setting.
            self.suppress_device_writeback.set(true);
            self.mpd_snapcast_output_device.set_selected(idx as u32);
            self.suppress_device_writeback.set(false);
        }
    }
}

glib::wrapper! {
    pub struct EuphonicaOnboardingWindow(ObjectSubclass<imp::EuphonicaOnboardingWindow>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow,
    adw::ApplicationWindow,
    @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible,
    gtk::Buildable, gtk::ConstraintTarget, gtk::Native, gtk::Root,
    gtk::ShortcutManager;
}

impl EuphonicaOnboardingWindow {
    pub fn new(application: &EuphonicaApplication) -> Self {
        let win: Self = glib::Object::builder()
            .property("application", application)
            .build();
        win.imp().app.set(Some(application));
        win.imp().onboard_success.set(false);

        // Display connection status
        let standalone_server = application.get_server();
        win.imp().on_standalone_status_changed(matches!(
            standalone_server.status(),
            ConnectionState::Connected
        ));
        // standalone mode
        standalone_server.connect_notify_local(
            Some("status"),
            clone!(
                #[weak(rename_to = this)]
                win,
                move |ss, _| {
                    this.imp().on_standalone_status_changed(matches!(
                        ss.status(),
                        ConnectionState::Connected
                    ));
                }
            ),
        );
        // client mode
        let client_state = application.get_client().get_client_state();
        win.imp().on_connection_state_changed(&client_state);
        client_state.connect_notify_local(
            Some("connection-state"),
            clone!(
                #[weak(rename_to = this)]
                win,
                move |cs, _| {
                    this.imp().on_connection_state_changed(cs);
                }
            ),
        );

        client_state
            .bind_property(
                "supports-snapcast",
                &win.imp().streaming_group.get(),
                "sensitive",
            )
            .build();
        let stream = application.get_stream();
        stream
            .bind_property(
                "state",
                &win.imp().mpd_snapcast_stream_status.get(),
                "subtitle",
            )
            .transform_to(|_, s: AudioStreamState| Some(s.to_string())) // to_string implemented via strum
            .sync_create()
            .build();
        let stream_icon = win.imp().mpd_snapcast_stream_status_icon.get();
        stream.connect_notify_local(Some("state"), move |stream, _| {
            set_status_icon(
                &stream_icon,
                match stream.state() {
                    AudioStreamState::NotConnected => StatusIconState::Partial,
                    AudioStreamState::Error => StatusIconState::Disabled,
                    AudioStreamState::Connecting | AudioStreamState::Handshaking => {
                        StatusIconState::Loading
                    }
                    _ => StatusIconState::Full,
                },
            );
        });
        stream.notify_state(); // sync-create
        stream
            .bind_property(
                "state-desc",
                &win.imp().mpd_snapcast_state_desc.get(),
                "subtitle",
            )
            .sync_create()
            .build();
        stream
            .bind_property(
                "server",
                &win.imp().mpd_snapcast_connection.get(),
                "subtitle",
            )
            .sync_create()
            .build();
        stream
            .bind_property("format", &win.imp().mpd_snapcast_format.get(), "subtitle")
            .sync_create()
            .build();
        stream
            .bind_property(
                "age_ms",
                &win.imp().mpd_snapcast_buffer_age.get(),
                "subtitle",
            )
            .sync_create()
            .build();

        // Only emitted when the close button itself is clicked
        win.connect_close_request(|win| {
            win.imp()
                .app
                .upgrade()
                .unwrap()
                .conclude_onboarding(win.imp().onboard_success.get());
            glib::Propagation::Proceed
        });

        win
    }
}
