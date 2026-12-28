use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{
    CompositeTemplate,
    glib::{self, Value, Variant, clone},
};

use crate::{
    common::{
        RowDoublePressAction, View,
        list_models::{DualStringList, DualStringObject},
        marquee::MarqueeWrapMode,
    },
    player::VolumeUnit,
    utils,
};

mod imp {
    use super::*;

    #[derive(Debug, Default, CompositeTemplate)]
    #[template(resource = "/io/github/htkhiem/Euphonica/gtk/preferences/ui.ui")]
    pub struct UIPreferences {
        #[template_child]
        pub startup_view: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub recent_playlists_count: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub is_touchscreen: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub max_columns: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub auto_accent: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub rotate_album_art: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub return_to_starting_angle: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub album_art_rotation_speed: TemplateChild<gtk::Scale>,
        #[template_child]
        pub use_hires_for_album_cells: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub title_wrap_mode: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub auto_scroll_to_playing: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub action_on_row_double_press: TemplateChild<adw::ComboRow>,

        #[template_child]
        pub use_album_art_as_bg: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub bg_blur_radius: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub bg_opacity: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub bg_transition_duration: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub vol_knob_unit: TemplateChild<adw::ComboRow>,
        #[template_child]
        pub use_gtk_volume_control: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub vol_knob_sensitivity: TemplateChild<adw::SpinRow>,

        #[template_child]
        pub artist_show_all_songs: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub artist_collapse_discography_years: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub artist_collapse_discography_albums: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub artist_sort_discography_years_asc: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub artist_show_logo: TemplateChild<adw::SwitchRow>,

        #[template_child]
        pub show_seek_btns: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub seek_increment: TemplateChild<adw::SpinRow>,

        #[template_child]
        pub use_visualizer: TemplateChild<adw::ExpanderRow>,
        #[template_child]
        pub visualizer_use_cairo: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub visualizer_min_hz: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_max_hz: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_smoothing: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_bottom_opacity: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_top_opacity: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_use_log_bins: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub visualizer_scale: TemplateChild<adw::SpinRow>,
        #[template_child]
        pub visualizer_use_splines: TemplateChild<adw::SwitchRow>,
        #[template_child]
        pub visualizer_stroke_width: TemplateChild<adw::SpinRow>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for UIPreferences {
        const NAME: &'static str = "EuphonicaUIPreferences";
        type Type = super::UIPreferences;
        type ParentType = adw::PreferencesPage;

        fn class_init(klass: &mut Self::Class) {
            Self::bind_template(klass);
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for UIPreferences {}
    impl WidgetImpl for UIPreferences {}
    impl PreferencesPageImpl for UIPreferences {}
}

glib::wrapper! {
    pub struct UIPreferences(ObjectSubclass<imp::UIPreferences>)
        @extends adw::PreferencesPage,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Widget;
}

impl Default for UIPreferences {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl UIPreferences {
    pub fn setup(&self) {
        let imp = self.imp();
        // Populate with current gsettings values
        let settings = utils::settings_manager();

        let player_settings = settings.child("player");
        let ui_settings = settings.child("ui");
        let state = settings.child("state");
        // Set up UI settings
        let startup_view = imp.startup_view.get();
        state
            .bind("startup-view", &startup_view, "selected")
            .mapping(|v: &Variant, _| {
                Some(
                    View::try_from(v.get::<String>().unwrap().as_str())
                        .unwrap_or_default()
                        .as_idx()
                        .to_value(),
                )
            })
            .set_mapping(|v: &Value, _| {
                Some(
                    View::try_from(v.get::<u32>().unwrap())
                        .unwrap_or_default()
                        .as_str()
                        .into(),
                )
            })
            .build();
        let recent_playlists_count = imp.recent_playlists_count.get();
        ui_settings
            .bind("recent-playlists-count", &recent_playlists_count, "value")
            .build();

        let is_touchscreen = imp.is_touchscreen.get();
        ui_settings
            .bind("is-touchscreen", &is_touchscreen, "active")
            .build();

        let max_columns = imp.max_columns.get();
        ui_settings
            .bind("max-columns", &max_columns, "value")
            .build();

        let auto_accent = imp.auto_accent.get();
        ui_settings
            .bind("auto-accent", &auto_accent, "active")
            .build();
        ui_settings
            .bind(
                "rotate-album-art",
                &imp.rotate_album_art.get(),
                "enable-expansion",
            )
            .build();
        ui_settings
            .bind(
                "return-to-starting-angle",
                &imp.return_to_starting_angle.get(),
                "active",
            )
            .build();
        ui_settings
            .bind(
                "album-art-rotation-speed",
                &imp.album_art_rotation_speed.get().adjustment(),
                "value",
            )
            .build();
        let use_hires_for_album_cells = imp.use_hires_for_album_cells.get();
        ui_settings
            .bind(
                "use-hires-for-album-cells",
                &use_hires_for_album_cells,
                "active",
            )
            .build();
        let title_wrap_mode = imp.title_wrap_mode.get();
        ui_settings
            .bind("title-wrap-mode", &title_wrap_mode, "selected")
            .mapping(|v: &Variant, _| {
                Some(
                    MarqueeWrapMode::try_from(v.get::<String>().unwrap().as_str())
                        .unwrap_or_default()
                        .as_idx()
                        .to_value(),
                )
            })
            .set_mapping(|v: &Value, _| {
                Some(
                    MarqueeWrapMode::try_from(v.get::<u32>().unwrap())
                        .unwrap_or_default()
                        .into(),
                )
            })
            .build();

        let auto_scroll_to_playing = imp.auto_scroll_to_playing.get();
        ui_settings
            .bind("auto-scroll-to-playing", &auto_scroll_to_playing, "active")
            .build();
        let action_on_row_double_press = imp.action_on_row_double_press.get();
        ui_settings
            .bind(
                "action-on-row-double-press",
                &action_on_row_double_press,
                "selected",
            )
            .mapping(|v: &Variant, _| {
                Some(
                    RowDoublePressAction::try_from(v.get::<String>().unwrap().as_str())
                        .unwrap_or_default()
                        .as_idx()
                        .to_value(),
                )
            })
            .set_mapping(|v: &Value, _| {
                Some(
                    RowDoublePressAction::try_from(v.get::<u32>().unwrap())
                        .unwrap_or_default()
                        .as_str()
                        .into(),
                )
            })
            .build();
        ui_settings
            .bind(
                "artist-show-all-songs",
                &imp.artist_show_all_songs.get(),
                "active",
            )
            .build();
        ui_settings
            .bind(
                "artist-collapse-discography-years-on-load",
                &imp.artist_collapse_discography_years.get(),
                "active",
            )
            .build();
        ui_settings
            .bind(
                "artist-collapse-discography-albums-on-load",
                &imp.artist_collapse_discography_albums.get(),
                "active",
            )
            .build();
        ui_settings
            .bind(
                "artist-sort-discography-years-asc",
                &imp.artist_sort_discography_years_asc.get(),
                "active",
            )
            .build();
        ui_settings
            .bind("artist-show-logo", &imp.artist_show_logo.get(), "active")
            .build();
        let use_album_art_as_bg = imp.use_album_art_as_bg.get();
        let bg_blur_radius = imp.bg_blur_radius.get();
        let bg_opacity = imp.bg_opacity.get();
        let bg_transition_duration = imp.bg_transition_duration.get();
        ui_settings
            .bind(
                "use-album-art-as-bg",
                &use_album_art_as_bg,
                "enable-expansion",
            )
            .build();

        ui_settings
            .bind("bg-blur-radius", &bg_blur_radius.adjustment(), "value")
            .build();

        ui_settings
            .bind("bg-opacity", &bg_opacity.adjustment(), "value")
            .build();

        ui_settings
            .bind(
                "bg-transition-duration-s",
                &bg_transition_duration.adjustment(),
                "value",
            )
            .build();

        let vol_knob_unit = imp.vol_knob_unit.get();
        let none = gettextrs::gettext("None");
        let units = DualStringList::from_string_pairs(&[
            ("%", &VolumeUnit::Percents.to_string()),
            ("dBFS", &VolumeUnit::Decibels.to_string()),
            (&none, &VolumeUnit::None.to_string()),
        ]);
        vol_knob_unit.set_model(Some(&units));
        vol_knob_unit.set_expression(Some(&gtk::PropertyExpression::new(
            DualStringObject::static_type(),
            gtk::Expression::NONE,
            "display",
        )));
        let unit_factory = gtk::SignalListItemFactory::new();
        unit_factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let label = gtk::Label::builder()
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .width_chars(4)
                .max_width_chars(8)
                .xalign(0.0)
                .build();
            let container = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            container.append(&label);
            item.set_child(Some(&container));
            item.property_expression("item")
                .chain_property::<DualStringObject>("display")
                .bind(&label, "label", gtk::Widget::NONE);
        });
        vol_knob_unit.set_factory(Some(&unit_factory));

        let vol_knob_sensitivity = imp.vol_knob_sensitivity.get();
        ui_settings
            .bind("use-gtk-volume-control", &imp.use_gtk_volume_control.get(), "active")
            .build();
        ui_settings
            .bind("vol-knob-unit", &vol_knob_unit, "selected")
            .mapping(clone!(
                #[strong]
                units,
                move |v: &Variant, _| Some(units.find(&v.get::<String>()?).to_value())
            ))
            .set_mapping(clone!(
                #[strong]
                units,
                move |v: &Value, _| {
                    Some(
                        units
                            .item(v.get::<u32>().ok()?)?
                            .property::<String>("internal")
                            .to_variant(),
                    )
                }
            ))
            .build();

        ui_settings
            .bind("vol-knob-sensitivity", &vol_knob_sensitivity, "value")
            .build();

        ui_settings
            .bind("show-seek-buttons", &imp.show_seek_btns.get(), "active")
            .build();
        player_settings
            .bind("seek-increment", &imp.seek_increment.get(), "value")
            .build();

        ui_settings
            .bind(
                "visualizer-use-cairo",
                &imp.visualizer_use_cairo.get(),
                "active",
            )
            .build();

        ui_settings
            .bind(
                "use-visualizer",
                &imp.use_visualizer.get(),
                "enable-expansion",
            )
            .build();

        player_settings
            .bind(
                "visualizer-spectrum-min-hz",
                &imp.visualizer_min_hz.get(),
                "value",
            )
            .build();

        player_settings
            .bind(
                "visualizer-spectrum-max-hz",
                &imp.visualizer_max_hz.get(),
                "value",
            )
            .build();

        // Constrain min and max hz to never flip around
        imp.visualizer_min_hz
            .bind_property("value", &imp.visualizer_max_hz.adjustment(), "lower")
            .sync_create()
            .build();
        imp.visualizer_max_hz
            .bind_property("value", &imp.visualizer_min_hz.adjustment(), "upper")
            .sync_create()
            .build();

        player_settings
            .bind(
                "visualizer-spectrum-curr-step-weight",
                &imp.visualizer_smoothing.get(),
                "value",
            )
            .mapping(|variant, _| Some((1.0 - variant.get::<f64>().unwrap()).to_value()))
            .set_mapping(|val, _| Some((1.0 - val.get::<f64>().unwrap()).to_variant()))
            .build();

        ui_settings
            .bind(
                "visualizer-bottom-opacity",
                &imp.visualizer_bottom_opacity.get(),
                "value",
            )
            .build();

        ui_settings
            .bind(
                "visualizer-top-opacity",
                &imp.visualizer_top_opacity.get(),
                "value",
            )
            .build();

        player_settings
            .bind(
                "visualizer-spectrum-use-log-bins",
                &imp.visualizer_use_log_bins.get(),
                "active",
            )
            .build();

        ui_settings
            .bind(
                "visualizer-use-splines",
                &imp.visualizer_use_splines.get(),
                "active",
            )
            .build();

        ui_settings
            .bind(
                "visualizer-stroke-width",
                &imp.visualizer_stroke_width.get(),
                "value",
            )
            .build();

        ui_settings
            .bind("visualizer-scale", &imp.visualizer_scale.get(), "value")
            .build();
    }
}
