use super::{Library, generic_row::GenericRow};
use crate::{
    cache::Cache,
    common::{ContentStack, INode, INodeType, RowDoublePressAction},
    utils::{LazyInit, SearchableView, g_cmp_str_options, settings_manager},
    window::EuphonicaWindow,
};
use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::{ParamSpec, ParamSpecBoolean, SignalHandlerId, WeakRef, clone, subclass::Signal};
use gtk::{
    CompositeTemplate, ListItem, SignalListItemFactory, SingleSelection,
    gio::{ActionEntry, SimpleActionGroup},
    glib,
};
use once_cell::sync::Lazy;
use std::cell::RefCell;
use std::{cell::Cell, cmp::Ordering, rc::Rc, sync::OnceLock};

// Path buttons à la Nautilus.
// Too insignificant to warrant its own custom widget so we'll just use helper functions here.
fn create_path_button<F>(name: &str, callback: F) -> gtk::Box
where
    F: Fn() + 'static,
{
    let res = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    res.append(
        &gtk::Label::builder()
            .label("/")
            .margin_start(3)
            .margin_end(3)
            .css_classes(["dimmed", "heading"])
            .build(),
    );
    let btn = gtk::Button::builder()
        .label(name)
        .css_classes(["dimmed", "flat"])
        .build();
    btn.connect_clicked(move |_| {
        callback();
    });
    res.append(&btn);
    res
}

fn rename_path_button(outer: &gtk::Box, name: &str) {
    // Will just try to set the label of the second child.
    if let Some(btn) = outer
        .first_child()
        .and_then(|c| c.next_sibling())
        .and_downcast::<gtk::Button>()
    {
        btn.set_label(name);
    }
}

fn set_path_button_raised(outer: &gtk::Box, raised: bool) {
    if let Some(btn) = outer
        .first_child()
        .and_then(|c| c.next_sibling())
        .and_downcast::<gtk::Button>()
    {
        if raised && btn.has_css_class("dimmed") {
            btn.remove_css_class("dimmed");
        } else if !btn.has_css_class("dimmed") {
            btn.add_css_class("dimmed");
        }
    }
}

// Folder view implementation
// Unlike other views, here we use a single ListView and update its contents as we browse.
// The back and forward buttons are disasbled/enabled as follows:
// - If history is empty: both are disabled.
// - If history is not empty:
//   - If curr_idx > 0: enable back button, then
//   - If curr_idx < history.len(): enable forward button too.
//
// Upon clicking on a folder:
// 1. Append name to history. If curr_idx is not equal to history.len() then we have to
// first truncate history be curr_idx long before appending, as with common forward button
// behaviour.
// 2. Increment curr_idx by one.
// 3. Send a request for folder contents with uri = current history up to curr_idx - 1
// joined using forward slashes (Linux-only).
// 4. Switch stack to showing loading animation.
// 5. Upon receiving a `folder-contents-downloaded` signal with matching URI, populate
// the inode list with its contents and switch the stack back to showing the ListView.
//
// Upon backing out:
// 1. Decrement curr_idx by one. Do not modify history.
// 2. Repeat steps 3-5 as above. If curr_idx is 0 after decrementing, simply use ""
// as path.
mod imp {
    use super::*;

    #[derive(Debug, CompositeTemplate, Default)]
    #[template(resource = "/io/github/htkhiem/Euphonica/gtk/library/folder-view.ui")]
    pub struct FolderView {
        #[template_child]
        pub show_sidebar: TemplateChild<gtk::Button>,
        #[template_child]
        pub back_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub forward_btn: TemplateChild<gtk::Button>,
        #[template_child]
        pub home_btn: TemplateChild<gtk::Button>,

        #[template_child]
        pub path_stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub enter_path: TemplateChild<gtk::Button>,
        #[template_child]
        pub enter_path_cancel: TemplateChild<gtk::Button>,
        #[template_child]
        pub path_buttons: TemplateChild<gtk::Box>,
        #[template_child]
        pub path_buttons_scroller: TemplateChild<gtk::ScrolledWindow>,
        #[template_child]
        pub path_entry: TemplateChild<gtk::Entry>,

        #[template_child]
        pub stack: TemplateChild<ContentStack>,

        // Search & filter widgets
        #[template_child]
        pub view_options_btn: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub search_btn: TemplateChild<gtk::ToggleButton>,
        #[template_child]
        pub search_bar: TemplateChild<gtk::SearchBar>,
        #[template_child]
        pub search_entry: TemplateChild<gtk::SearchEntry>,

        // Content
        #[template_child]
        pub list_view: TemplateChild<gtk::ListView>,

        #[template_child]
        pub invalid_path_dialog: TemplateChild<adw::AlertDialog>,

        // Search & filter models
        pub search_filter: gtk::StringFilter,
        pub sorter: gtk::CustomSorter,
        // The sorted (unfiltered) list of inodes at the current level, kept around
        // so we can queue the whole level in displayed order.
        pub sorted_inodes: gtk::SortListModel,
        // Keep last length to optimise search
        // If search term is now longer, only further filter still-matching
        // items.
        // If search term is now shorter, only check non-matching items to see
        // if they now match.
        pub last_search_len: Cell<usize>,
        pub library: WeakRef<Library>,
        pub window: WeakRef<EuphonicaWindow>,
        pub sort_by_id: RefCell<Option<SignalHandlerId>>,
        pub sort_direction_id: RefCell<Option<SignalHandlerId>>,
        pub collapsed: Cell<bool>,
        pub initializing: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FolderView {
        const NAME: &'static str = "EuphonicaFolderView";
        type Type = super::FolderView;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            Self::bind_template(klass);
            klass.set_layout_manager_type::<gtk::BinLayout>();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for FolderView {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
            if let Some(id) = self.sort_by_id.take() {
                self.sorter.disconnect(id);
            }
            if let Some(id) = self.sort_direction_id.take() {
                self.sorter.disconnect(id);
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            self.stack.show_placeholder();

            self.back_btn.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        async move {
                            if let Some(lib) = this.library.upgrade() {
                                if let Err(e) = lib.folder_backward().await {
                                    dbg!(e);
                                }
                            }
                        }
                    ));
                }
            ));

            self.forward_btn.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        async move {
                            if let Some(lib) = this.library.upgrade() {
                                if let Err(e) = lib.folder_forward().await {
                                    dbg!(e);
                                }
                            }
                        }
                    ));
                }
            ));

            self.home_btn.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.obj().goto_root();
                }
            ));

            let path_stack = self.path_stack.get();
            let path_entry = self.path_entry.get();
            self.enter_path.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                #[weak]
                path_stack,
                #[weak]
                path_entry,
                move |_| {
                    if path_stack
                        .visible_child_name()
                        .is_some_and(|c| c != "entry")
                    {
                        // Init entry to current path
                        if let Some(library) = this.library.upgrade() {
                            path_entry.buffer().set_text(library.folder_path());
                            path_stack.set_visible_child_name("entry");
                            path_entry.grab_focus();
                        }
                    }
                }
            ));

            self.enter_path_cancel.connect_clicked(clone!(
                #[weak]
                path_stack,
                move |_| {
                    if path_stack
                        .visible_child_name()
                        .is_some_and(|c| c != "buttons")
                    {
                        path_stack.set_visible_child_name("buttons");
                    }
                }
            ));

            self.path_entry.connect_activate(clone!(
                #[weak(rename_to = this)]
                self,
                move |entry| {
                    if let Some(library) = this.library.upgrade() {
                        let text = entry.buffer().text().to_string();
                        if this
                            .path_stack
                            .visible_child_name()
                            .is_some_and(|name| name != "buttons")
                        {
                            let _ = this.path_stack.set_visible_child_name("buttons");
                        }
                        glib::spawn_future_local(async move {
                            if dbg!(library.goto_path(text).await).is_err() {
                                this.invalid_path_dialog
                                    .present(this.window.upgrade().as_ref());
                            }
                        });
                    }
                }
            ));

            self.obj()
                .bind_property("collapsed", &self.show_sidebar.get(), "visible")
                .sync_create()
                .build();

            self.show_sidebar.connect_clicked(clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    this.obj().emit_by_name::<()>("show-sidebar-clicked", &[]);
                }
            ));

            let settings = settings_manager();
            let state = settings.child("state").child("folderview");
            let library_settings = settings.child("library");

            // Setup sorting
            let view_options_btn = self.view_options_btn.get();
            state
                .bind("sort-direction", &view_options_btn, "icon-name")
                .get_only()
                .mapping(|dir, _| match dir.get::<String>().unwrap().as_ref() {
                    "asc" => Some("view-sort-ascending-symbolic".to_value()),
                    _ => Some("view-sort-descending-symbolic".to_value()),
                })
                .build();
            // Note to self: to work with menus, an action's state must be boolean or string.
            let action_sort_by = ActionEntry::builder("sort-by")
                .parameter_type(Some(&String::static_variant_type()))
                .state(state.enum_("sort-by").to_string().into())
                .activate(clone!(
                    #[weak(rename_to = this)]
                    self,
                    #[strong]
                    state,
                    move |_, action, param| {
                        let param = param
                            .expect("Could not get parameter.")
                            .get::<String>()
                            .expect("The value needs to be of type `String`.");
                        let idx = param.parse::<i32>().unwrap();

                        if state.set_enum("sort-by", idx).is_ok() {
                            this.sorter.changed(gtk::SorterChange::Different);
                            action.set_state(&param.to_variant());
                        }
                    }
                ))
                .build();

            let action_sort_direction = ActionEntry::builder("sort-direction")
                .parameter_type(Some(&String::static_variant_type()))
                .state(state.enum_("sort-direction").to_string().into())
                .activate(clone!(
                    #[weak(rename_to = this)]
                    self,
                    #[strong]
                    state,
                    move |_, action, param| {
                        let param = param
                            .expect("Could not get parameter.")
                            .get::<String>()
                            .expect("The value needs to be of type `String`.");
                        let idx = param.parse::<i32>().unwrap();

                        if state.set_enum("sort-direction", idx).is_ok() {
                            this.sorter.changed(gtk::SorterChange::Inverted);
                            action.set_state(&param.to_variant());
                        }
                    }
                ))
                .build();

            self.sorter.set_sort_func(clone!(
                #[strong]
                library_settings,
                #[strong]
                state,
                move |obj1, obj2| {
                    let inode1 = obj1
                        .downcast_ref::<INode>()
                        .expect("Sort obj has to be a common::INode.");

                    let inode2 = obj2
                        .downcast_ref::<INode>()
                        .expect("Sort obj has to be a common::INode.");

                    // Should we sort ascending?
                    let asc = state.enum_("sort-direction") > 0;
                    // Should the sorting be case-sensitive, i.e. uppercase goes first?
                    let case_sensitive = library_settings.boolean("sort-case-sensitive");
                    // Should nulls be put first or last?
                    let nulls_first = library_settings.boolean("sort-nulls-first");

                    // Vary behaviour depending on sort menu
                    match state.enum_("sort-by") {
                        // Refer to the io.github.htkhiem.Euphonica.sortby enum the gschema
                        6 => {
                            // Filename
                            g_cmp_str_options(
                                Some(inode1.get_uri()),
                                Some(inode2.get_uri()),
                                nulls_first,
                                asc,
                                case_sensitive,
                            )
                        }
                        7 => {
                            // Last modified
                            g_cmp_str_options(
                                inode1.get_last_modified(),
                                inode2.get_last_modified(),
                                nulls_first,
                                asc,
                                case_sensitive,
                            )
                        }
                        idx => {
                            dbg!(idx);
                            unreachable!()
                        }
                    }
                }
            ));

            // Update when changing sort settings
            self.sort_by_id.replace(Some(state.connect_changed(
                Some("sort-by"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        this.sorter.changed(gtk::SorterChange::Different);
                    }
                ),
            )));
            self.sort_direction_id.replace(Some(state.connect_changed(
                Some("sort-direction"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        // Don't actually sort, just flip the results :)
                        this.sorter.changed(gtk::SorterChange::Inverted);
                    }
                ),
            )));

            // Setup searching
            library_settings
                .bind("search-case-sensitive", &self.search_filter, "ignore-case")
                .get_only()
                .invert_boolean()
                .build();
            self.search_filter
                .set_expression(Some(&gtk::PropertyExpression::new(
                    INode::static_type(),
                    Option::<gtk::PropertyExpression>::None,
                    "uri",
                )));
            let search_entry = self.search_entry.get();
            search_entry
                .bind_property("text", &self.search_filter, "search")
                .build();
            search_entry.connect_search_changed(clone!(
                #[weak(rename_to = this)]
                self,
                move |entry| {
                    let text = entry.text();
                    let new_len = text.len();
                    let old_len = this.last_search_len.replace(new_len);
                    match new_len.cmp(&old_len) {
                        Ordering::Greater => {
                            this.search_filter.changed(gtk::FilterChange::MoreStrict);
                        }
                        Ordering::Less => {
                            this.search_filter.changed(gtk::FilterChange::LessStrict);
                        }
                        Ordering::Equal => {
                            this.search_filter.changed(gtk::FilterChange::Different);
                        }
                    }
                }
            ));

            // Create a new action group and add actions to it
            let actions = SimpleActionGroup::new();
            actions.add_action_entries([action_sort_by, action_sort_direction]);
            self.obj()
                .insert_action_group("folder-view", Some(&actions));
        }

        fn properties() -> &'static [ParamSpec] {
            static PROPERTIES: Lazy<Vec<ParamSpec>> =
                Lazy::new(|| vec![ParamSpecBoolean::builder("collapsed").build()]);
            PROPERTIES.as_ref()
        }

        fn property(&self, _id: usize, pspec: &ParamSpec) -> glib::Value {
            match pspec.name() {
                "collapsed" => self.collapsed.get().to_value(),
                _ => unimplemented!(),
            }
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &ParamSpec) {
            match pspec.name() {
                "collapsed" => {
                    if let Ok(new) = value.get::<bool>() {
                        let old = self.collapsed.replace(new);
                        if old != new {
                            self.obj().notify("collapsed");
                        }
                    }
                }
                _ => unimplemented!(),
            }
        }

        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| vec![Signal::builder("show-sidebar-clicked").build()])
        }
    }

    impl WidgetImpl for FolderView {}

    impl FolderView {
        pub fn update_nav_btn_sensitivity(&self) {
            let lib = self.library.upgrade().unwrap();
            let curr_idx = lib.folder_curr_idx();
            let hist_len = lib.folder_history_len();
            // println!("Curr idx: {}", curr_idx);
            // println!("Hist len: {}", hist_len);
            if curr_idx == 0 {
                self.back_btn.set_sensitive(false);
            } else {
                self.back_btn.set_sensitive(true);
            }
            if curr_idx == hist_len {
                self.forward_btn.set_sensitive(false);
            } else {
                self.forward_btn.set_sensitive(true);
            }
        }
    }
}

glib::wrapper! {
    pub struct FolderView(ObjectSubclass<imp::FolderView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for FolderView {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderView {
    pub fn new() -> Self {
        glib::Object::new()
    }

    fn library(&self) -> Library {
        self.imp().library.upgrade().unwrap()
    }

    pub fn setup(&self, library: &Library, cache: Rc<Cache>, window: &EuphonicaWindow) {
        self.imp().library.set(Some(library));
        self.imp().window.set(Some(window));
        self.setup_listview(cache.clone(), library.clone());

        library.connect_notify_local(
            Some("folder-path"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |library, _| {
                    // Update button list as follows:
                    // Step through each history index of the controller
                    // If we've got a button at that index already, just update its name
                    // Else create a new one
                    // After the loop ends, remove all leftover buttons
                    let buttons = this.imp().path_buttons.get();
                    // First child is the home button so skip it immediately.
                    let mut curr_btn = buttons.first_child().and_then(|w| w.next_sibling());
                    for (i, hist_step) in library.folder_history().iter().enumerate() {
                        if let Some(btn) = curr_btn.clone().and_downcast::<gtk::Box>() {
                            rename_path_button(&btn, hist_step);
                        } else {
                            let btn: gtk::Widget = create_path_button(
                                hist_step,
                                clone!(
                                    #[weak]
                                    library,
                                    move || {
                                        glib::spawn_future_local(async move {
                                            let _ = library.folder_at_step(i as u32 + 1).await;
                                        });
                                    }
                                ),
                            )
                            .into();
                            curr_btn = Some(btn.clone());
                            buttons.append(&btn);
                        }
                        curr_btn = curr_btn.and_then(|w| w.next_sibling());
                    }

                    // If we exited the loop with some leftover buttons, truncate them all
                    while let Some(btn) = curr_btn.as_ref() {
                        buttons.remove(btn);
                        curr_btn = btn.next_sibling();
                    }
                }
            ),
        );

        self.imp().update_nav_btn_sensitivity();
        library.connect_notify_local(
            Some("folder-curr-idx"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |library, _| {
                    let target_idx = library.folder_curr_idx();
                    if target_idx == 0 {
                        this.imp().home_btn.remove_css_class("dimmed");
                    } else {
                        this.imp().home_btn.add_css_class("dimmed");
                    }
                    this.imp().update_nav_btn_sensitivity();
                    let buttons = this.imp().path_buttons.get();
                    // Ignore home button
                    let mut curr_btn = buttons.first_child().and_then(|w| w.next_sibling());
                    let mut curr_idx = 1;
                    while let Some(btn) = curr_btn.clone().and_downcast::<gtk::Box>() {
                        set_path_button_raised(&btn, curr_idx == target_idx);
                        curr_idx += 1;
                        curr_btn = btn.next_sibling();
                    }
                }
            ),
        );
        library.connect_notify_local(
            Some("folder-his-len"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| {
                    this.imp().update_nav_btn_sensitivity();
                }
            ),
        );
    }

    pub fn on_inode_clicked(&self, inode: &INode) {
        // - Upon receiving double-click (row activation), get the list item at the indicated
        //   activate index.
        // - Extract inode from that list item.
        // - If this inode is a folder:
        //   - If we're not currently at the head of the history, truncate history to be curr_idx long.
        //   - Append inode name to CWD
        //   - Increment curr_idx
        //   - Send an lsinfo query with the newly-updated URI.
        //   - Switch to loading page.
        // - If it's a song: perform the configured "action on row double-press".
        // Double-clicking on a folder simply navigates.
        match inode.get_info().inode_type {
            INodeType::Folder => {
                glib::spawn_future_local(clone!(
                    #[weak(rename_to = this)]
                    self,
                    #[weak]
                    inode,
                    async move {
                        if let Some(name) = inode.get_name() {
                            let stack = this.imp().stack.get();
                            stack.show_spinner();
                            if let Err(e) = this.library().navigate_to(name).await {
                                dbg!(e);
                            }
                            if this.library().folder_inodes().n_items() > 0 {
                                stack.show_content();
                            } else {
                                stack.show_placeholder();
                            }
                        }
                    }
                ));
            }
            INodeType::Song => {
                let action = RowDoublePressAction::from_settings();
                if let Some(window) = self.imp().window.upgrade() {
                    window.maybe_show_double_press_toast();
                }
                match action {
                    RowDoublePressAction::DoNothing => {}
                    RowDoublePressAction::Append
                    | RowDoublePressAction::AppendAndPlay
                    | RowDoublePressAction::Replace
                    | RowDoublePressAction::ReplaceAndPlay => {
                        let uri = inode.get_uri().to_owned();
                        let replace = matches!(
                            action,
                            RowDoublePressAction::Replace | RowDoublePressAction::ReplaceAndPlay
                        );
                        // Append-and-play starts playback at the appended song, which
                        // lands at the end of the (not-yet-extended) queue.
                        let play_from = match action {
                            RowDoublePressAction::AppendAndPlay => Some(self.library().queue_len()),
                            RowDoublePressAction::ReplaceAndPlay => Some(0),
                            _ => return,
                        };
                        glib::spawn_future_local(clone!(
                            #[weak(rename_to = this)]
                            self,
                            async move {
                                if let Err(e) = this
                                    .library()
                                    .queue_uris(vec![uri], replace, play_from)
                                    .await
                                {
                                    dbg!(e);
                                }
                            }
                        ));
                    }
                    RowDoublePressAction::ReplaceViewAndPlay => {
                        // Collect the current level's songs in displayed (sorted) order,
                        // skipping folders & playlist files, & find the clicked inode's
                        // position among them.
                        let sorted = &self.imp().sorted_inodes;
                        let target_uri = inode.get_uri().to_owned();
                        let mut uris: Vec<String> = Vec::new();
                        let mut play_from: Option<u32> = None;
                        for i in 0..sorted.n_items() {
                            if let Some(item) = sorted.item(i).and_downcast::<INode>()
                                && item.get_info().inode_type == INodeType::Song
                            {
                                if item.get_uri() == target_uri {
                                    play_from = Some(uris.len() as u32);
                                }
                                uris.push(item.get_uri().to_owned());
                            }
                        }
                        glib::spawn_future_local(clone!(
                            #[weak(rename_to = this)]
                            self,
                            async move {
                                if let Err(e) =
                                    this.library().queue_uris(uris, true, play_from).await
                                {
                                    dbg!(e);
                                }
                            }
                        ));
                    }
                }
            }
            INodeType::PlaylistFile => {
                // A single playlist file acts like multiple song files bundled together.
                let action = RowDoublePressAction::from_settings();
                if let Some(window) = self.imp().window.upgrade() {
                    window.maybe_show_double_press_toast();
                }
                match action {
                    RowDoublePressAction::DoNothing => {}
                    _ => {
                        // ReplaceViewAndPlay only works within this playlist file since it's common to have this file
                        // sit in the same folder as the tracks themselves. Queuing everything in view easily leads
                        // to queuing a track many times (once by itself and once for every playlist containing it).
                        let uri = inode.get_uri().to_owned();
                        let replace = matches!(
                            action,
                            RowDoublePressAction::Replace
                                | RowDoublePressAction::ReplaceAndPlay
                                | RowDoublePressAction::ReplaceViewAndPlay
                        );
                        let play_from = match action {
                            RowDoublePressAction::AppendAndPlay => Some(self.library().queue_len()),
                            RowDoublePressAction::ReplaceAndPlay
                            | RowDoublePressAction::ReplaceViewAndPlay => Some(0),
                            _ => None,
                        };
                        glib::spawn_future_local(clone!(
                            #[weak(rename_to = this)]
                            self,
                            async move {
                                if let Err(e) =
                                    this.library().queue_playlist(uri, replace, play_from).await
                                {
                                    dbg!(e);
                                }
                            }
                        ));
                    }
                }
            }
            _ => {
                // No action for folders (just navigate)
            }
        }
    }

    /// Moved outta the home click handler so we can call from the sidebar
    pub fn goto_root(&self) {
        if self.library().folder_curr_idx() == 0 {
            return;
        }
        glib::spawn_future_local(clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                if let Err(e) = this.library().folder_at_step(0).await {
                    dbg!(e);
                }
            }
        ));
    }

    pub fn search_bar(&self) -> gtk::SearchBar {
        self.imp().search_bar.get()
    }

    fn setup_listview(&self, _cache: Rc<Cache>, library: Library) {
        // Setup search bar
        let search_bar = self.imp().search_bar.get();
        let search_entry = self.imp().search_entry.get();
        search_bar.connect_entry(&search_entry);

        let search_btn = self.imp().search_btn.get();
        search_btn
            .bind_property("active", &search_bar, "search-mode-enabled")
            .sync_create()
            .bidirectional()
            .build();

        // Chain search & sort. Put sort after search to reduce number of sort items.
        let search_model = gtk::FilterListModel::new(
            Some(self.library().folder_inodes()),
            Some(self.imp().search_filter.clone()),
        );
        search_model.set_incremental(true);
        self.imp().sorted_inodes.set_model(Some(&search_model));
        let sorter = self.imp().sorter.clone();
        self.imp().sorted_inodes.set_sorter(Some(&sorter));
        self.imp().sorted_inodes.set_incremental(true);
        let sorted_inodes = self.imp().sorted_inodes.clone();
        let sel_model = SingleSelection::new(Some(sorted_inodes));

        self.imp().list_view.set_model(Some(&sel_model));

        // Set up factory
        let factory = SignalListItemFactory::new();
        let window = self.imp().window.upgrade();

        // Create an empty `INodeCell` during setup
        factory.connect_setup(clone!(
            #[weak]
            library,
            move |_, list_item| {
                let item = list_item
                    .downcast_ref::<ListItem>()
                    .expect("Needs to be ListItem");
                let folder_row = GenericRow::new(library, item, window.as_ref());
                item.set_child(Some(&folder_row));
            }
        ));

        // Set the factory of the list view
        self.imp().list_view.set_factory(Some(&factory));

        // Setup click action
        self.imp().list_view.connect_activate(clone!(
            #[weak(rename_to = this)]
            self,
            move |grid_view, position| {
                let model = grid_view.model().expect("The model has to exist.");
                let inode = model
                    .item(position)
                    .and_downcast::<INode>()
                    .expect("The item has to be a `common::INode`.");
                this.on_inode_clicked(&inode);
            }
        ));
    }
}

impl LazyInit for FolderView {
    fn populate(&self) {
        if let Some(library) = self.imp().library.upgrade()
            && !self.imp().initializing.get()
        {
            self.imp().initializing.set(true);
            let stack = self.imp().stack.get();
            let this = self.clone();
            stack.show_spinner();
            glib::spawn_future_local(async move {
                if let Err(e) = library.get_folder_contents().await {
                    dbg!(e);
                }
                if library.folder_inodes().n_items() > 0 {
                    stack.show_content();
                } else {
                    stack.show_placeholder();
                }
                this.imp().initializing.set(false);
            });
        }
    }
}

impl SearchableView for FolderView {
    fn trigger_search(&self) {
        self.imp().search_bar.set_search_mode(true);
    }
}
