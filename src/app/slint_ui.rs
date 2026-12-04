//! Slint presentation adapter. File operations and their guards stay in Commander.
use super::*;
use crate::native_files::MountedDrive;
use base64::Engine;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{cell::RefCell, rc::Rc, sync::atomic::AtomicBool};

slint::include_modules!();
mod desktop_commands;
mod dialogs;
mod drafts;
mod drag;
mod enhancements;
#[cfg(feature = "screenshot")]
mod icon_smoke;
mod icons;
mod interaction;
mod keys;
mod management;
mod parity;
mod preview_native;
mod security;
mod source_views;
mod svg_images;
mod viewer_native;
pub(in crate::app) mod viewer_tools;
mod windows;

#[derive(Clone, PartialEq)]
struct RowData {
    id: String,
    path: PathBuf,
    icon_key: Option<crate::native_icons::Key>,
    name: String,
    fallback_icon: &'static str,
    symlink: bool,
    cells: Vec<String>,
    directory: bool,
    selected: bool,
    cursor: bool,
    payload: String,
}

#[derive(PartialEq)]
struct ListingStamp {
    tab: u64,
    revision: u64,
    location: Location,
    sort: filesystem::Sort,
    descending: bool,
    show_hidden: bool,
    filter: String,
    columns: Vec<crate::preferences::Column>,
    language: crate::i18n::Language,
    metadata_revision: u64,
}

struct DriveOperation {
    drive: MountedDrive,
    result: Receiver<anyhow::Result<()>>,
}

pub(super) struct Adapter {
    app: Commander,
    enhancements: enhancements::State,
    management: management::State,
    desktop_commands: desktop_commands::State,
    #[cfg(target_os = "macos")]
    native_extract: dialogs::native_extract::Host,
    #[cfg(target_os = "macos")]
    native_extract_request: Option<dialogs::native_extract::Request>,
    #[cfg(target_os = "macos")]
    native_extract_inflight: bool,
    #[cfg(target_os = "macos")]
    native_extract_accept: Option<dialogs::native_extract::Intent>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    native_forms: dialogs::native_host::Host,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    native_forms_accept: Option<dialogs::native_intent::Intent>,
    #[cfg(test)]
    desktop_settings_path: Option<PathBuf>,
    drag: drag::State,
    extra: parity::State,
    interaction: interaction::State,
    metadata_revision: u64,
    ctx: UiSignal,
    rows: [Rc<VecModel<FileRow>>; 2],
    row_cache: [Vec<RowData>; 2],
    // Encoded UI identifier to (visible row, entry in the sorted listing).
    row_indices: [std::collections::HashMap<String, (usize, usize)>; 2],
    icons: icons::Cache,
    icon_rows: [std::ops::Range<usize>; 2],
    listing_stamp: [Option<ListingStamp>; 2],
    breadcrumbs: [Vec<Location>; 2],
    breadcrumb_stamp: [String; 2],
    selection_stamp: [u64; 2],
    pending_native_drag: Option<Vec<PathBuf>>,
    pending_drops: Vec<PathBuf>,
    pending_drop_side: Option<usize>,
    drop_deadline: Option<std::time::Instant>,
    fields: Rc<VecModel<FormField>>,
    field_cache: Vec<dialogs::Field>,
    form_rows: Rc<VecModel<FormRow>>,
    form_row_cache: Vec<dialogs::Row>,
    settings_pages: ModelRc<FormPage>,
    dialog_buttons: Rc<VecModel<Command>>,
    dialog_button_cache: Vec<(String, String, bool)>,
    places: Vec<(String, Location)>,
    docker_available: bool,
    mounted_drives: Vec<MountedDrive>,
    drive_scan: Option<Receiver<Vec<MountedDrive>>>,
    last_drive_scan: Option<std::time::Instant>,
    drive_operation: Option<DriveOperation>,
    place_cache: Vec<Place>,
    place_sections_expanded: [bool; 4],
    toolbar_cache: Vec<(String, String, bool)>,
    columns_cache: Vec<(crate::preferences::Column, String, f32)>,
    columns: Rc<VecModel<FileColumn>>,
    tabs_cache: [Vec<String>; 2],
    dialog_kind: String,
    labels_language: Option<crate::i18n::Language>,
    field_error: Option<String>,
    invalid_fields: std::collections::BTreeMap<String, (String, String)>,
    quit_confirmation: Option<windows::QuitConfirmation>,
    last_terminal: String,
    viewer_stamp: Option<(u64, u64, usize)>,
    pdf_marks_stamp: Option<(u64, u64, Option<std::ops::Range<usize>>)>,
    preview_stamp: Option<String>,
    viewer_svg_raster: svg_images::Cache,
    preview_svg_raster: svg_images::Cache,
    viewer_source_cache: source_views::Cache,
    preview_source_cache: source_views::Cache,
    native_viewer: viewer_native::Host,
    native_preview: preview_native::Host,
    security: Option<security::Form>,
    drafts: drafts::State,
    dark: bool,
    window_scheme: Option<crate::appearance::ColorScheme>,
}

fn strings(values: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        values.into_iter().map(Into::into).collect::<Vec<_>>(),
    ))
    .into()
}

fn publish<T: Clone + 'static, S: PartialEq>(
    model: &VecModel<T>,
    cache: &mut Vec<S>,
    next: Vec<S>,
    convert: impl Fn(&S) -> T,
) {
    if cache.len() != next.len() {
        model.set_vec(next.iter().map(&convert).collect::<Vec<_>>());
    } else {
        for (index, (old, new)) in cache.iter().zip(&next).enumerate() {
            if old != new {
                model.set_row_data(index, convert(new));
            }
        }
    }
    *cache = next;
}

// Search and column toggles change the number of settings fields. Keep the
// surviving controls in place so filtering cannot destroy the focused editor.
fn publish_settings_fields(
    model: &VecModel<FormField>,
    cache: &mut Vec<dialogs::Field>,
    next: Vec<dialogs::Field>,
) {
    let count = next.len();
    let same_control = |a: &dialogs::Field, b: &dialogs::Field| {
        a.id == b.id
            && a.page == b.page
            && a.kind == b.kind
            && (!a.id.is_empty() || a.title == b.title)
    };
    for (index, field) in next.into_iter().enumerate() {
        if !cache
            .get(index)
            .is_some_and(|old| same_control(old, &field))
        {
            if let Some(offset) = cache[index..]
                .iter()
                .position(|old| same_control(old, &field))
            {
                for _ in 0..offset {
                    cache.remove(index);
                    model.remove(index);
                }
            } else {
                model.insert(index, field.slint());
                cache.insert(index, field);
                continue;
            }
        }
        if cache[index] != field {
            model.set_row_data(index, field.slint());
            cache[index] = field;
        }
    }
    while cache.len() > count {
        cache.remove(count);
        model.remove(count);
    }
}

fn path_id(path: &Path) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path.as_os_str().as_encoded_bytes())
}

fn place_section_index(section: &str) -> Option<usize> {
    match section {
        "places" => Some(0),
        "favorites" => Some(1),
        "devices" => Some(2),
        "connections" => Some(3),
        _ => None,
    }
}

pub(crate) fn supported_commands() -> Vec<String> {
    parity::command_catalog()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}
fn action_named(name: &str) -> Option<Action> {
    all_actions().into_iter().find(|a| format!("{a:?}") == name)
}

fn image(image: &crate::viewer::RasterImage) -> slint::Image {
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
        image.size[0] as u32,
        image.size[1] as u32,
    );
    for (output, input) in pixels.make_mut_slice().iter_mut().zip(&image.pixels) {
        *output = slint::Rgba8Pixel::new(input[0], input[1], input[2], input[3]);
    }
    slint::Image::from_rgba8(pixels)
}

impl Adapter {
    fn action_available(&self, id: &str) -> bool {
        self.app.action_available(id)
    }
    fn new(paths: &[PathBuf], loaded: anyhow::Result<Settings>) -> Self {
        let ctx = UiSignal::default();
        let app = Commander::with_settings(&ctx, paths, loaded);
        let fields = Rc::new(VecModel::<FormField>::default());
        let form_rows = Rc::new(VecModel::<FormRow>::default());
        let settings_pages = Rc::new(VecModel::from(
            (0..9)
                .map(|page| FormPage {
                    fields: Rc::new(slint::FilterModel::new(
                        fields.clone(),
                        move |field: &FormField| field.page == page,
                    ))
                    .into(),
                    rows: Rc::new(slint::FilterModel::new(
                        form_rows.clone(),
                        move |row: &FormRow| row.page == page,
                    ))
                    .into(),
                })
                .collect::<Vec<_>>(),
        ))
        .into();
        Self {
            app,
            enhancements: Default::default(),
            management: Default::default(),
            desktop_commands: Default::default(),
            #[cfg(target_os = "macos")]
            native_extract: Default::default(),
            #[cfg(target_os = "macos")]
            native_extract_request: None,
            #[cfg(target_os = "macos")]
            native_extract_inflight: false,
            #[cfg(target_os = "macos")]
            native_extract_accept: None,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            native_forms: Default::default(),
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            native_forms_accept: None,
            #[cfg(test)]
            desktop_settings_path: None,
            drag: Default::default(),
            extra: Default::default(),
            interaction: Default::default(),
            metadata_revision: 0,
            ctx,
            rows: std::array::from_fn(|_| Rc::new(VecModel::default())),
            row_cache: Default::default(),
            row_indices: Default::default(),
            icons: Default::default(),
            icon_rows: [0..0, 0..0],
            listing_stamp: Default::default(),
            breadcrumbs: Default::default(),
            breadcrumb_stamp: Default::default(),
            selection_stamp: [0, 0],
            pending_native_drag: None,
            pending_drops: Vec::new(),
            pending_drop_side: None,
            drop_deadline: None,
            fields,
            field_cache: Vec::new(),
            form_rows,
            form_row_cache: Vec::new(),
            settings_pages,
            dialog_buttons: Rc::new(VecModel::default()),
            dialog_button_cache: Vec::new(),
            places: Vec::new(),
            docker_available: false,
            mounted_drives: Vec::new(),
            drive_scan: None,
            last_drive_scan: None,
            drive_operation: None,
            place_cache: Vec::new(),
            place_sections_expanded: [true; 4],
            toolbar_cache: Vec::new(),
            columns_cache: Vec::new(),
            columns: Rc::new(VecModel::default()),
            tabs_cache: Default::default(),
            dialog_kind: String::new(),
            labels_language: None,
            field_error: None,
            invalid_fields: Default::default(),
            quit_confirmation: None,
            last_terminal: String::new(),
            viewer_stamp: None,
            pdf_marks_stamp: None,
            preview_stamp: None,
            viewer_svg_raster: Default::default(),
            preview_svg_raster: Default::default(),
            viewer_source_cache: Default::default(),
            preview_source_cache: Default::default(),
            native_viewer: Default::default(),
            native_preview: Default::default(),
            security: None,
            drafts: Default::default(),
            dark: false,
            window_scheme: None,
        }
    }

    fn blocked(&self) -> bool {
        (self.security.is_some() || self.drafts.open)
            || self.desktop_commands.active()
            || self.management.active()
            || self.enhancements_modal()
            || self.drag.preparation.is_some()
            || self.extra.dialog.is_some()
            || self.app.features.active()
            || self.app.prompt.is_some()
            || self
                .app
                .job
                .as_ref()
                .is_some_and(|j| j.foreground && j.owner == self.app.window_id)
            || self.app.editor.is_some()
            || self.app.help
            || self.app.message.is_some()
            || self.app.confirm_exit
            || self.quit_confirmation.is_some()
            || self.app.connection_form.is_some()
            || self.app.archive_form.is_some()
            || self.app.show_history
            || self.app.tools.active()
            || self.app.preferences_form.is_some()
    }

    fn entry(&self, side: usize, id: &str) -> Option<Entry> {
        let tab = self.app.panes.get(side)?.tab();
        if self.listing_stamp[side].as_ref().is_some_and(|stamp| {
            stamp.tab == tab.id
                && stamp.revision == tab.revision
                && stamp.location == tab.location
                && stamp.sort == tab.sort
                && stamp.descending == tab.descending
                && stamp.show_hidden == self.app.show_hidden
                && stamp.filter == tab.filter
        }) {
            let &(row, index) = self.row_indices[side].get(id)?;
            return tab
                .entries
                .get(index)
                .filter(|entry| entry.path == self.row_cache[side][row].path)
                .cloned();
        }
        // An input event can arrive after a listing completes and before its rows are published.
        let requested = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(id)
            .ok()?;
        tab.visible_indices(self.app.show_hidden)
            .map(|i| &tab.entries[i])
            .find(|entry| entry.path.as_os_str().as_encoded_bytes() == requested)
            .cloned()
    }

    fn select(&mut self, side: usize, id: &str, toggle: bool, range: bool) {
        if self.blocked() || side > 1 {
            return;
        }
        let Some(entry) = self.entry(side, id) else {
            return;
        };
        self.app.active = side;
        let hidden = self.app.show_hidden;
        let tab = self.app.tab_mut();
        if range {
            let visible = tab.visible(hidden);
            let start = visible
                .iter()
                .position(|&i| Some(&tab.entries[i].path) == tab.cursor.as_ref())
                .unwrap_or(0);
            if let Some(end) = visible
                .iter()
                .position(|&i| tab.entries[i].path == entry.path)
            {
                for &i in &visible[start.min(end)..=start.max(end)] {
                    tab.selected.insert(tab.entries[i].path.clone());
                }
            }
        } else if toggle && !tab.selected.remove(&entry.path) {
            tab.selected.insert(entry.path.clone());
        }
        // Cursor navigation is independent of persistent file marks.
        tab.cursor = Some(entry.path);
    }

    fn open(&mut self, side: usize, id: &str) {
        if self.blocked() || side > 1 {
            return;
        }
        if let Some(entry) = self.entry(side, id) {
            self.app.active = side;
            self.app.open_entry(entry, &self.ctx);
        }
    }

    fn current_rename(&self, side: usize, id: &str) -> Option<&RenameEdit> {
        let edit = self.app.rename_edit.as_ref()?;
        let tab = self.app.tab();
        (!self.blocked()
            && !self.app.exiting
            && self.app.active == side
            && tab.id == edit.tab
            && tab.location == edit.location
            && tab.cursor.as_ref() == Some(&edit.source)
            && path_id(&edit.source) == id
            && self
                .entry(side, id)
                .is_some_and(|entry| entry.name == edit.original))
        .then_some(edit)
    }

    fn sync_rename(&mut self, ui: &CommanderWindow) {
        let side = self.app.active;
        let edit = self.app.rename_edit.as_ref().and_then(|edit| {
            let id = path_id(&edit.source);
            self.current_rename(side, &id).map(|edit| RenameField {
                id: id.into(),
                name: edit.draft.as_str().into(),
                selection_end: if edit.draft == edit.original {
                    edit.selection_end
                } else {
                    edit.draft.len()
                } as i32,
            })
        });
        if edit.is_none() {
            self.app.rename_edit = None;
        }
        let (left, right) = if side == 0 {
            (edit.unwrap_or_default(), RenameField::default())
        } else {
            (RenameField::default(), edit.unwrap_or_default())
        };
        ui.set_left_rename(left);
        ui.set_right_rename(right);
    }

    fn parent_entry(&mut self, side: usize, open: bool) {
        if self.blocked()
            || side > 1
            || !self.app.preferences.parent_entry
            || self.app.panes[side].tab().location.parent().is_none()
        {
            return;
        }
        let open = open || (self.app.active == side && self.app.panes[side].tab().parent_focused());
        self.app.active = side;
        if open {
            self.app.act(Action::Parent, &self.ctx);
        } else {
            self.app.tab_mut().focus_parent();
        }
    }

    fn action(&mut self, id: &str) {
        self.ctx.request_repaint();
        if id.starts_with("Column:") {
            if !self.blocked() {
                self.interaction_action(id);
            }
            return;
        }
        let (name, side) = id.split_once(':').map_or((id, None), |(name, side)| {
            (name, side.parse::<usize>().ok())
        });
        if name == "SaveText" {
            self.viewer_action("save");
            return;
        }
        if name == "CloseWindow" {
            self.request_close();
            return;
        }
        if name == "Quit" {
            self.extra.window_request = Some(windows::Request::Quit);
            return;
        }
        if matches!(name, "MinimizeWindow" | "MaximizeWindow") {
            self.desktop_command_action(name);
            return;
        }
        if name == "PauseTransfer" {
            if let Some(control) = self.app.job.as_ref().and_then(|j| j.control.as_ref()) {
                control.toggle_pause();
            }
            return;
        }
        if name == "CancelJob" {
            if let Some(preparation) = &self.drag.preparation {
                preparation.cancel.store(true, Ordering::Relaxed);
            }
            if let Some(job) = &self.app.job {
                job.cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        if self.blocked() || self.app.exiting {
            return;
        }
        if let Some(place) = id.strip_prefix("RemoveDrive:") {
            self.remove_drive(place);
            return;
        }
        match name {
            "CancelNavigation" => {
                self.app
                    .cancel_uri_navigation(side.filter(|s| *s < 2).unwrap_or(self.app.active));
                return;
            }
            "ToggleLocationBar" => {
                self.app.preferences.location_bar = match self.app.preferences.location_bar {
                    crate::preferences::LocationBar::Address => {
                        crate::preferences::LocationBar::Breadcrumbs
                    }
                    _ => crate::preferences::LocationBar::Address,
                };
                self.app.save_settings();
                return;
            }
            "SaveConnection" => {
                if let Some(side) = side.filter(|s| *s < 2) {
                    self.app.active = side;
                }
                self.app.save_current_connection();
                return;
            }
            "RemoveBookmark" => {
                if let Some(index) = side
                    && index < self.app.bookmarks.len()
                {
                    self.app.bookmarks.remove(index);
                    self.app.save_settings();
                }
                return;
            }
            "EditConnection" => {
                if let Some(index) = side
                    && let Some(connection) = self.app.connections.get(index).cloned()
                {
                    self.app.connection_form = Some(ConnectionForm {
                        connection,
                        ..Default::default()
                    });
                }
                return;
            }
            "ForgetCredentials" => {
                if let Some(index) = side
                    && let Some(connection) = self.app.connections.get(index)
                    && let Err(error) = crate::remote::forget_credentials(&connection.id)
                {
                    self.app.fail(error);
                }
                return;
            }
            _ => {}
        }
        if let Some(side) = side.filter(|&side| side < 2) {
            self.app.active = side;
        }
        if name == "Mount" {
            let tab = self.app.tab();
            if tab.location.local().is_some()
                && let Some(entry) = tab.focused(self.app.show_hidden)
                && !entry.is_dir
                && crate::disk_images::supported(&entry.path)
            {
                self.app.open_disk_image(entry.path, false, &self.ctx);
            }
            return;
        }
        if !self.action_available(name) {
            self.app
                .fail("This operation is unavailable for a read-only location.");
            return;
        }
        if action_named(name).is_some() {
            crate::debug_log::record("command", name);
        }
        if self.desktop_command_action(name) {
            return;
        }
        if self.management_action(name) {
            return;
        }
        if name == "RecoverEditorDrafts" {
            self.drafts_open();
            return;
        }
        if name == "OwnershipAcl" {
            self.security_open();
            return;
        }
        if self.enhancements_action(name) {
            return;
        }
        if self.parity_action(name) {
            return;
        }
        if name == "Back" || name == "Forward" {
            self.app.tab_mut().history(name == "Forward", &self.ctx);
        } else if name == "NativeDrag" {
            let entries = self.app.tab().chosen(self.app.show_hidden);
            if !entries.is_empty() {
                self.drag.prepare_requested = true;
                self.drag.pending = Some(Rc::new(crate::drag_drop::Selection {
                    from: self.app.tab().location.clone(),
                    entries,
                }));
            }
        } else if let Some(action) = action_named(name) {
            if name == "Preferences" {
                self.extra.shortcut_filter.clear();
            }
            self.app.act(action, &self.ctx);
        }
    }

    fn navigate(&mut self, side: usize, text: &str) {
        if self.blocked() || side > 1 {
            return;
        }
        self.app.navigate_input(side, text, &self.ctx);
    }

    fn drop_files(&mut self, side: usize, data: slint::DataTransfer) -> bool {
        if side > 1 || self.blocked() || self.app.job.is_some() {
            return false;
        }
        let Ok(paths) = data.file_paths() else {
            return false;
        };
        let paths = paths.map(Path::to_owned).collect::<Vec<_>>();
        if paths.is_empty() || paths.iter().any(|path| !path.is_absolute()) {
            return false;
        }
        let destination = self.app.panes[side].tab().location.clone();
        self.app.drop_files(side, paths, destination, &self.ctx);
        // The drop opens a confirmation; no source is removed until the operation succeeds.
        true
    }

    fn request_close(&mut self) {
        if self.quit_confirmation.is_some() {
            return;
        }
        if windows::is_last_window(self.app.window_id) {
            self.extra.window_request = Some(windows::Request::Quit);
            return;
        }
        if self.desktop_commands.email_open() {
            self.app
                .fail("Close Email files before closing this window; wait for any pending delivery result");
            return;
        }
        if self
            .app
            .job
            .as_ref()
            .is_some_and(|job| job.owner == self.app.window_id)
            || self.drag.preparation.is_some()
            || self.app.editor.as_ref().is_some_and(Editor::dirty)
            || self.enhancements.external.is_some()
        {
            self.app.confirm_exit = true;
        } else {
            self.app.exiting = true;
        }
    }

    fn drive_for_place(&self, id: &str) -> Option<&MountedDrive> {
        let key = id.strip_prefix("drive:")?;
        self.mounted_drives
            .iter()
            .find(|drive| path_id(&drive.path) == key)
    }

    fn remove_drive(&mut self, id: &str) {
        if self.blocked() || self.app.exiting || self.drive_operation.is_some() {
            return;
        }
        let Some(drive) = self
            .drive_for_place(id)
            .filter(|drive| drive.removal.is_some())
            .cloned()
        else {
            return;
        };
        if self.app.job.is_some() {
            self.app.fail(tr(
                "Wait for the file operation to finish before removing a device.",
            ));
            return;
        }
        self.app.status = format!("{} ‘{}’…", tr("Removing device"), drive.name);
        self.app.status_error = false;
        let (send, result) = mpsc::channel();
        self.drive_operation = Some(DriveOperation {
            drive: drive.clone(),
            result,
        });
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = send.send(drive.remove());
            ctx.request_repaint();
        });
    }

    fn poll_drive_operation(&mut self) -> bool {
        let Some(operation) = &self.drive_operation else {
            return false;
        };
        let result = match operation.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Volume removal stopped unexpectedly"))
            }
        };
        let drive = self.drive_operation.take().unwrap().drive;
        // Discard any scan that may have captured the device before the operation finished.
        self.drive_scan = None;
        self.last_drive_scan = None;
        if let Err(error) = result {
            self.app.fail(format!(
                "{} ‘{}’ ({error})",
                tr("Could not remove device"),
                drive.name
            ));
            return true;
        }

        self.mounted_drives
            .retain(|mounted| mounted.path != drive.path);
        let home = filesystem::home();
        let fallback = Location::Local(if home.starts_with(&drive.path) {
            PathBuf::from("/")
        } else {
            home
        });
        for tab in self.app.panes.iter_mut().flat_map(|pane| &mut pane.tabs) {
            match &tab.location {
                Location::Local(path) | Location::Archive { file: path, .. }
                    if path.starts_with(&drive.path) =>
                {
                    if tab.state.locked.is_some() {
                        tab.refresh(&self.ctx);
                    } else {
                        tab.navigate(fallback.clone(), &self.ctx);
                    }
                }
                _ => {}
            }
        }
        self.app.status = format!("{} ‘{}’", tr("Removed device"), drive.name);
        self.app.status_error = false;
        true
    }

    fn needs_tick(&mut self, ui: &CommanderWindow) -> bool {
        let repaint = self.ctx.take_repaint();
        let removal_finished = self.poll_drive_operation();
        let scan_due = self.drive_scan.is_none()
            && self
                .last_drive_scan
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        if scan_due {
            let (send, receive) = mpsc::channel();
            self.drive_scan = Some(receive);
            self.last_drive_scan = Some(std::time::Instant::now());
            std::thread::spawn(move || {
                let _ = send.send(crate::native_files::sidebar_drives());
            });
        }
        let mut drives_changed = false;
        if let Some(result) = self.drive_scan.as_ref().map(Receiver::try_recv) {
            match result {
                Ok(drives) => {
                    drives_changed = self.mounted_drives != drives;
                    self.mounted_drives = drives;
                    self.drive_scan = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.drive_scan = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        #[cfg(target_os = "macos")]
        let native_form = self.native_extract.has_events();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        let native_form = self.native_forms.needs_update();
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let native_form = false;
        // The infrequent device scan also refreshes system appearance and detects disconnected workers.
        repaint
            || scan_due
            || removal_finished
            || drives_changed
            || native_form
            || self.native_viewer.has_events()
            || self.native_preview.has_click()
            || self
                .viewer_svg_raster
                .needs_render(svg_images::Request::viewer(self.app.editor.as_ref(), ui))
            || (self.app.preferences.preview
                && self
                    .preview_svg_raster
                    .needs_render(svg_images::Request::preview(&self.app.preview, ui)))
            || self.icons_need_update(ui)
            || self.metadata_revision != crate::metadata::names_revision()
            || self.extra.window_request.is_some()
            || self.app.exiting
            || !self.drag.hovered.is_empty()
            || self.drag.pressed
            || self.drag.prepare_requested
            || self.drag.preparation.is_some()
            || self.drag.finished.is_some()
            || self.drop_deadline.is_some()
    }

    fn tick(&mut self, ui: &CommanderWindow) {
        #[cfg(target_os = "macos")]
        use slint::winit_030::WinitWindowAccessor;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if self.app.native_window.is_none() {
            use raw_window_handle::HasWindowHandle;
            if let Ok(handle) = ui.window().window_handle().window_handle() {
                self.app.native_window = Some(crate::native_files::Window(handle.as_raw()));
            }
        }
        #[cfg(target_os = "macos")]
        if self.app.native_window.is_some() && self.app.native_menu.is_none() {
            match crate::native_menu::NativeMenu::new() {
                Ok(menu) => self.app.native_menu = Some(menu),
                Err(error) => self.app.fail(error),
            }
        }
        #[cfg(target_os = "macos")]
        if (ui
            .window()
            .with_winit_window(|window| window.has_focus())
            .unwrap_or(false)
            || self.native_extract.focused())
            && let Some(menu) = &self.app.native_menu
        {
            menu.update_bindings(&self.app.preferences);
            let actions = menu.poll(self.blocked() || self.app.exiting);
            for action in actions {
                self.action(&format!("{action:?}"));
            }
        }
        self.drag_tick(ui);
        if self
            .drop_deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            self.drop_deadline = None;
            let paths = std::mem::take(&mut self.pending_drops);
            let pane = self.pending_drop_side.take();
            let target = self.drag.last_hit.take().or_else(|| {
                let side = pane?;
                self.drag
                    .position
                    .is_none_or(|(x, y)| ui.invoke_drop_side(x, y) >= 0)
                    .then(|| (side as i32, "pane".into()))
            });
            if let Some((side, target)) = target {
                let data = self
                    .drag
                    .incoming
                    .take()
                    .unwrap_or_else(|| drag::dropped_payload(paths));
                let action = self
                    .drag
                    .drop_action
                    .take()
                    .unwrap_or(slint::private_unstable_api::re_exports::DragAction::Copy);
                self.drop_to(side, &target, data, action);
            } else {
                self.drag.incoming = None;
                self.drag.drop_action = None;
            }
            self.drag.hovered.clear();
        }
        self.app.poll(&self.ctx);
        if std::mem::take(&mut self.app.disk_image_mounted) {
            self.drive_scan = None;
            self.last_drive_scan = None;
        }
        self.security_tick();
        self.drafts_tick();
        self.enhancements_tick();
        self.desktop_commands_tick();
        self.management_tick();
        self.viewer_tools_tick();
        self.parity_tick();
        self.app.poll_prompt(&self.ctx);
        self.poll_dialogs();
        if self.app.preferences.preview {
            let entry = self
                .app
                .tab()
                .entries
                .iter()
                .find(|e| Some(&e.path) == self.app.tab().cursor.as_ref())
                .cloned();
            self.app
                .preview
                .select(self.app.tab().location.clone(), entry);
            self.app.preview.poll(&self.ctx);
        }
        let (clipboard, close) = self.ctx.take_events();
        for text in clipboard {
            if let Err(error) = self.app.native_files.copy_text(text) {
                self.app.fail(error);
            }
        }
        if close {
            self.request_close();
        }
        self.sync(ui);
    }

    fn sync(&mut self, ui: &CommanderWindow) {
        self.native_viewer_events(ui);
        self.preview_native_events();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        for event in self.native_forms.events() {
            use dialogs::native_host::Event;
            match event {
                Event::Editing => self.native_forms_accept = None,
                Event::Field(id, value) => self.edit_field(&id, &value),
                Event::Action(id) => {
                    self.native_forms_accept = None;
                    self.dialog_action(&id);
                    if id == "accept"
                        && self
                            .app
                            .prompt
                            .as_ref()
                            .is_some_and(|p| p.pending_conflicts.is_some())
                    {
                        self.native_forms_accept = dialogs::native_intent::Intent::capture(self);
                    }
                }
                Event::Select(id) => self.dialog_select(&id),
                Event::Ready | Event::Failed => {}
                #[cfg(feature = "screenshot")]
                Event::Checked(_) | Event::Captured(_) => {}
            }
        }
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if self.native_forms_accept.is_some() {
            if !self.native_forms.active()
                || self.app.exiting
                || self.app.confirm_exit
                || self.quit_confirmation.is_some()
                || self.app.message.is_some()
                || self.native_forms_accept != dialogs::native_intent::Intent::capture(self)
            {
                self.native_forms_accept = None;
            } else if self
                .app
                .prompt
                .as_ref()
                .is_some_and(|p| p.pending_conflicts.is_none())
            {
                self.native_forms_accept = None;
                if self.app.prompt.as_ref().is_some_and(|p| p.error.is_none()) {
                    self.dialog_action("accept");
                }
            }
        }
        let metadata_revision = crate::metadata::names_revision();
        if self.metadata_revision != metadata_revision {
            self.metadata_revision = metadata_revision;
            for pane in &mut self.app.panes {
                for tab in &mut pane.tabs {
                    if matches!(tab.sort, filesystem::Sort::Owner | filesystem::Sort::Group) {
                        let sort = tab.listing_sort();
                        filesystem::sort_entries_with_options(
                            &mut tab.entries,
                            sort,
                            tab.descending,
                            tab.folders_first,
                        );
                        tab.revision = tab.revision.wrapping_add(1);
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        for event in self.native_extract.events() {
            match event {
                dialogs::native_extract::Event::Review(page) => self.native_extract.show_page(page),
                dialogs::native_extract::Event::Editing => self.native_extract_accept = None,
                dialogs::native_extract::Event::Field(id, value) => self.edit_field(&id, &value),
                dialogs::native_extract::Event::Select(id) => self.dialog_select(&id),
                dialogs::native_extract::Event::Action(id) => {
                    self.native_extract_accept = None;
                    self.dialog_action(&id);
                    if id == "accept"
                        && self
                            .app
                            .prompt
                            .as_ref()
                            .is_some_and(|p| p.pending_conflicts.is_some())
                    {
                        self.native_extract_accept = dialogs::native_extract::Intent::capture(self);
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        if self.native_extract_accept.is_some() {
            if self.app.exiting
                || self.app.confirm_exit
                || self.quit_confirmation.is_some()
                || self.app.message.is_some()
                || self.native_extract_accept != dialogs::native_extract::Intent::capture(self)
            {
                self.native_extract_accept = None;
            } else if self
                .app
                .prompt
                .as_ref()
                .is_some_and(|p| p.pending_conflicts.is_none())
            {
                self.native_extract_accept = None;
                if self.app.prompt.as_ref().is_some_and(|p| p.error.is_none()) {
                    self.dialog_action("accept");
                }
            }
        }
        self.sync_tree(ui);
        let was_modal = !ui.get_dialog_title().is_empty() || ui.get_viewer_visible();
        #[cfg(target_os = "macos")]
        let was_modal = was_modal || self.native_extract.active();
        use slint::winit_030::WinitWindowAccessor;
        if self.window_scheme != Some(self.app.preferences.color_scheme) {
            let theme = match self.app.preferences.color_scheme {
                crate::appearance::ColorScheme::System => None,
                crate::appearance::ColorScheme::Dark => {
                    Some(slint::winit_030::winit::window::Theme::Dark)
                }
                crate::appearance::ColorScheme::Light => {
                    Some(slint::winit_030::winit::window::Theme::Light)
                }
            };
            if ui
                .window()
                .with_winit_window(|window| window.set_theme(theme))
                .is_some()
            {
                self.window_scheme = Some(self.app.preferences.color_scheme);
            }
        }
        let system_dark = ui
            .window()
            .with_winit_window(|window| {
                window
                    .theme()
                    .is_some_and(|theme| theme == slint::winit_030::winit::window::Theme::Dark)
            })
            .unwrap_or(false);
        self.dark = match self.app.preferences.color_scheme {
            crate::appearance::ColorScheme::Dark => true,
            crate::appearance::ColorScheme::Light => false,
            _ => system_dark,
        };
        ui.set_native_menus(cfg!(target_os = "macos"));
        ui.global::<Words>()
            .set_version(self.app.preferences.language as i32);
        ui.set_dark(self.dark);
        ui.global::<Chrome>().set_dark(self.dark);
        ui.global::<Chrome>()
            .set_platform(match env!("RUST_COMMANDER_WIDGET_STYLE") {
                "fluent" => 1,
                "cosmic" => 2,
                _ => 0,
            });
        ui.global::<Palette>()
            .set_color_scheme(match self.app.preferences.color_scheme {
                crate::appearance::ColorScheme::System => slint::language::ColorScheme::Unknown,
                crate::appearance::ColorScheme::Dark => slint::language::ColorScheme::Dark,
                crate::appearance::ColorScheme::Light => slint::language::ColorScheme::Light,
            });

        let contrast = crate::high_contrast::system().or_else(|| {
            (self.app.preferences.contrast == crate::high_contrast::Contrast::High)
                .then(|| crate::high_contrast::Colors::fallback(self.dark))
        });
        ui.global::<Chrome>().set_high_contrast(contrast.is_some());
        let mut palette =
            crate::appearance::Palette::new(self.app.preferences.desktop_style, self.dark);
        if let Some(colors) = contrast {
            ui.global::<Chrome>()
                .set_contrast_background(colors.background);
            ui.global::<Chrome>()
                .set_contrast_foreground(colors.foreground);
            ui.global::<Chrome>().set_contrast_disabled(colors.disabled);
            palette.accent = colors.foreground;
            palette.selection = colors.highlight;
            palette.selection_text = colors.highlight_text;
            palette.marked_text = colors.foreground;
            palette.marked_cursor = colors.highlight;
            palette.inactive_selection = colors.highlight;
        }
        ui.set_accent(palette.accent);
        ui.global::<Chrome>().set_accent(palette.accent);
        ui.global::<Chrome>().set_selection(palette.selection);
        ui.global::<Chrome>()
            .set_selection_text(palette.selection_text);
        ui.set_active_location(self.app.tab().location.label().into());
        ui.set_selection_color(palette.selection);
        ui.set_selection_text(palette.selection_text);
        ui.set_marked_text(palette.marked_text);
        ui.set_marked_cursor_color(palette.marked_cursor);
        ui.set_inactive_selection(palette.inactive_selection);
        ui.set_text_size(self.app.preferences.font_size);
        ui.global::<DialogTheme>()
            .set_macos(env!("RUST_COMMANDER_WIDGET_STYLE") == "cupertino");
        ui.global::<DialogTheme>()
            .set_font_size((self.app.preferences.font_size - 1.0).max(13.0));
        ui.set_toolbar_visible(self.app.preferences.toolbar);
        ui.set_sidebar_visible(self.app.preferences.sidebar);
        ui.set_sidebar_width(self.app.preferences.sidebar_width);
        ui.set_tree_width(self.app.preferences.tree_width);
        ui.set_preview_width(self.app.preferences.preview_width);
        ui.set_breadcrumbs_mode(
            self.app.preferences.location_bar == crate::preferences::LocationBar::Breadcrumbs,
        );
        #[cfg(target_os = "macos")]
        if let Some(window) = &self.app.native_window {
            crate::native_files::align_window_controls(
                window.0,
                f64::from(ui.get_native_header_height()),
            );
        }
        self.parity_sync(ui);
        ui.set_command_bar_visible(self.app.preferences.command_bar);
        let rename_error = self
            .app
            .rename_edit
            .as_ref()
            .and_then(|edit| edit.error.as_deref());
        ui.set_status_visible(self.app.preferences.status_bar || rename_error.is_some());
        ui.set_single_pane(self.app.preferences.single_pane);
        let active_changed = ui.get_active_pane() != self.app.active as i32;
        ui.set_active_pane(self.app.active as i32);
        ui.set_busy(self.app.job.is_some() || self.drag.preparation.is_some());
        ui.set_show_hidden(self.app.show_hidden);
        let transfer_progress = self
            .app
            .job
            .as_ref()
            .map(|job| &job.progress)
            .or_else(|| self.drag.preparation.as_ref().map(|p| &p.progress));
        let fraction = transfer_progress.and_then(Progress::fraction);
        // Reserve completion for the finished job: flushes, guarded publishing
        // and verification can still be running after the last byte is copied.
        let fraction = fraction.map(|value| value.min(0.99));
        ui.set_progress(fraction.unwrap_or(0.0));
        ui.set_progress_indeterminate(fraction.is_none());
        ui.set_progress_text(
            fraction
                .map(|value| format!("{:.0}%", (value * 100.0).floor()))
                .unwrap_or_default()
                .into(),
        );
        let control = self.app.job.as_ref().and_then(|j| j.control.as_ref());
        ui.set_transfer_controllable(control.is_some());
        ui.set_transfer_paused(control.is_some_and(|c| c.paused()));
        ui.set_transfer_speed(
            transfer_progress
                .filter(|_| !self.app.status_error && control.is_none_or(|c| c.status().is_empty()))
                .and_then(Progress::bytes_per_second)
                .map(|rate| format!("{}/s", filesystem::human_size(rate)))
                .unwrap_or_default()
                .into(),
        );
        let status = if let Some(error) = rename_error {
            tr(error).into_owned()
        } else if self.security_loading() {
            tr("Reading ownership and ACL…").into_owned()
        } else if let Some(preparation) = &self.drag.preparation {
            format!(
                "{} · {} · {}",
                tr(
                    if preparation
                        .external
                        .as_ref()
                        .is_some_and(|session| session.waiting())
                    {
                        "Waiting for an external drop…"
                    } else {
                        "Preparing files for drag…"
                    }
                ),
                preparation.progress.current,
                filesystem::human_size(preparation.progress.bytes)
            )
        } else if let Some(job) = &self.app.job
            && !self.app.status_error
        {
            format!(
                "{}{} · {} · {} files · {}",
                job.control
                    .as_ref()
                    .map(|c| c.status())
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("{s} · "))
                    .unwrap_or_default(),
                tr(&job.label),
                job.progress.current,
                job.progress.files,
                filesystem::human_size(job.progress.bytes),
            )
        } else {
            tr(
                if self.app.status == "Ready · Select files to get started" {
                    "Ready"
                } else {
                    &self.app.status
                },
            )
            .into_owned()
        };
        ui.set_status(status.into());
        ui.set_status_error(
            rename_error.is_some() || (!self.security_loading() && self.app.status_error),
        );
        let toolbar = self
            .app
            .preferences
            .toolbar_actions
            .iter()
            .map(|action| {
                (
                    format!("{:?}", action.action()),
                    tr(action.label()).into_owned(),
                    !self.blocked() && self.action_available(&format!("{:?}", action.action())),
                )
            })
            .collect::<Vec<_>>();
        if self.toolbar_cache != toolbar {
            ui.set_toolbar(
                Rc::new(VecModel::from(
                    toolbar
                        .iter()
                        .map(|(id, title, enabled)| Command {
                            id: id.into(),
                            title: title.into(),
                            enabled: *enabled,
                        })
                        .collect::<Vec<_>>(),
                ))
                .into(),
            );
            self.toolbar_cache = toolbar;
        }
        let columns = self
            .app
            .preferences
            .columns
            .iter()
            .map(|column| {
                (
                    column.kind,
                    tr(column.kind.label()).into_owned(),
                    column.width,
                )
            })
            .collect::<Vec<_>>();
        publish(
            &self.columns,
            &mut self.columns_cache,
            columns,
            |(kind, title, width)| FileColumn {
                title: title.as_str().into(),
                width: *width,
                role: match kind {
                    crate::preferences::Column::Name => ColumnRole::Name,
                    crate::preferences::Column::Size => ColumnRole::Size,
                    crate::preferences::Column::Modified => ColumnRole::Modified,
                    _ => ColumnRole::Other,
                },
            },
        );
        ui.set_columns(self.columns.clone().into());
        for side in 0..2 {
            let tab = self.app.panes[side].tab();
            let sort_column = self
                .app
                .preferences
                .columns
                .iter()
                .position(|column| column.kind.sort() == Some(tab.sort))
                .map_or(-1, |index| index as i32);
            if side == 0 {
                ui.set_left_sort_column(sort_column);
                ui.set_left_sort_descending(tab.descending);
            } else {
                ui.set_right_sort_column(sort_column);
                ui.set_right_sort_descending(tab.descending);
            }
            if self.breadcrumb_stamp[side] != tab.location.label() {
                let crumbs = location_breadcrumbs(&tab.location);
                let model = Rc::new(VecModel::from(
                    crumbs
                        .iter()
                        .map(|(title, _)| Place {
                            title: title.as_str().into(),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                ));
                if side == 0 {
                    ui.set_left_breadcrumbs(model.into());
                } else {
                    ui.set_right_breadcrumbs(model.into());
                }
                self.breadcrumbs[side] = crumbs.into_iter().map(|(_, location)| location).collect();
                self.breadcrumb_stamp[side] = tab.location.label();
            }
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            tab.selected.hash(&mut hasher);
            tab.cursor.hash(&mut hasher);
            let selection = hasher.finish();
            let listing = ListingStamp {
                tab: tab.id,
                revision: tab.revision,
                location: tab.location.clone(),
                sort: tab.sort,
                descending: tab.descending,
                show_hidden: self.app.show_hidden,
                filter: tab.filter.clone(),
                columns: self
                    .app
                    .preferences
                    .columns
                    .iter()
                    .map(|c| c.kind)
                    .collect(),
                language: self.app.preferences.language,
                metadata_revision,
            };
            let listing_changed = self.listing_stamp[side].as_ref() != Some(&listing);
            if listing_changed {
                let visible = tab.visible(self.app.show_hidden);
                let virtual_list = tab.location.is_virtual_list();
                self.drag.rows[side] = if virtual_list {
                    Vec::new()
                } else {
                    visible
                        .iter()
                        .map(|&index| {
                            drag::Handle::new(crate::drag_drop::Selection {
                                from: tab.location.clone(),
                                entries: vec![tab.entries[index].clone()],
                            })
                        })
                        .collect()
                };
                let rows = visible
                    .iter()
                    .enumerate()
                    .map(|(row_index, &index)| {
                        let entry = &tab.entries[index];
                        RowData {
                            id: path_id(&entry.path),
                            path: entry.path.clone(),
                            icon_key: tab.location.local().map(|_| crate::native_icons::Key {
                                path: entry.path.clone(),
                                directory: entry.is_dir,
                                modified: entry.modified,
                            }),
                            name: entry.name.clone(),
                            fallback_icon: crate::icons::file_icon(&entry.name, entry.is_dir),
                            symlink: entry.is_symlink,
                            cells: self
                                .app
                                .preferences
                                .columns
                                .iter()
                                .map(|column| {
                                    column.kind.value(entry, tab.location.local().is_some())
                                })
                                .collect(),
                            directory: entry.is_dir,
                            selected: tab.selected.contains(&entry.path),
                            cursor: tab.cursor.as_ref() == Some(&entry.path),
                            payload: self.drag.rows[side]
                                .get(row_index)
                                .map(|handle| handle.token.clone())
                                .unwrap_or_default(),
                        }
                    })
                    .collect();
                publish(&self.rows[side], &mut self.row_cache[side], rows, |row| {
                    FileRow {
                        id: row.id.as_str().into(),
                        name: row.name.as_str().into(),
                        cells: strings(row.cells.iter().map(String::as_str)),
                        directory: row.directory,
                        selected: row.selected,
                        cursor: row.cursor,
                        payload: row.payload.as_str().into(),
                        icon: Default::default(),
                        native_icon: false,
                        fallback_icon: row.fallback_icon.into(),
                        symlink: row.symlink,
                    }
                });
                self.row_indices[side] = self.row_cache[side]
                    .iter()
                    .zip(visible)
                    .enumerate()
                    .map(|(row, (data, index))| (data.id.clone(), (row, index)))
                    .collect();
            } else if self.selection_stamp[side] != selection {
                for (index, row) in self.row_cache[side].iter_mut().enumerate() {
                    let selected = tab.selected.contains(&row.path);
                    let cursor = tab.cursor.as_ref() == Some(&row.path);
                    if selected != row.selected || cursor != row.cursor {
                        row.selected = selected;
                        row.cursor = cursor;
                        if let Some(mut item) = self.rows[side].row_data(index) {
                            item.selected = selected;
                            item.cursor = cursor;
                            self.rows[side].set_row_data(index, item);
                        }
                    }
                }
            }
            if self.selection_stamp[side] != selection || listing_changed {
                let chosen = tab.chosen(self.app.show_hidden);
                self.drag.selected[side] = (!chosen.is_empty()).then(|| {
                    drag::Handle::new(crate::drag_drop::Selection {
                        from: tab.location.clone(),
                        entries: chosen,
                    })
                });
                let payload = self.drag.selected[side]
                    .as_ref()
                    .map(|handle| handle.token.clone())
                    .unwrap_or_default();
                if side == 0 {
                    ui.set_left_selection_payload(payload.into());
                } else {
                    ui.set_right_selection_payload(payload.into());
                }
            }
            if side == self.app.active {
                let destination = &self.app.panes[1 - side].tab().location;
                let context = self.drag.selected[side]
                    .as_ref()
                    .map(|handle| {
                        let (count, noun) = handle.count_label();
                        format!("{count} {} → {}", tr(noun), destination.title())
                    })
                    .unwrap_or_default();
                ui.set_transfer_context(context.into());
            }
            self.listing_stamp[side] = Some(listing);
            self.selection_stamp[side] = selection;
            let tabs = self.app.panes[side]
                .tabs
                .iter()
                .map(parity::tab_label)
                .collect::<Vec<_>>();
            if tabs != self.tabs_cache[side] {
                if side == 0 {
                    ui.set_left_tabs(strings(tabs.iter().map(String::as_str)));
                } else {
                    ui.set_right_tabs(strings(tabs.iter().map(String::as_str)));
                }
                self.tabs_cache[side] = tabs;
            }
            let cursor = tab
                .cursor
                .as_ref()
                .and_then(|path| self.row_indices[side].get(&path_id(path)))
                .map_or(-1, |&(row, _)| row as i32);
            if side == 0 {
                ui.set_left_cursor(cursor);
            } else {
                ui.set_right_cursor(cursor);
            }
            if tab.scroll_to_cursor {
                ui.invoke_scroll_to_cursor(side as i32);
            }
            let visible_count = self.row_cache[side].len();
            let item_label = tr(if visible_count == 1 { "item" } else { "items" });
            let summary = if tab.selected.is_empty() {
                format!("{visible_count} {item_label}")
            } else {
                format!(
                    "{} {} · {} {}",
                    visible_count,
                    item_label,
                    tab.selected.len(),
                    tr("selected")
                )
            };
            let summary = if let Some(status) = tab.docker_status() {
                format!("{status} · {summary}")
            } else {
                summary
            };
            if side == 0 {
                ui.set_left_parent_selected(tab.parent_focused());
                ui.set_left_parent_visible(
                    self.app.preferences.parent_entry && tab.location.parent().is_some(),
                );
                ui.set_left_rows(self.rows[side].clone().into());
                ui.set_left_committed_address(tab.location.label().into());
                ui.set_left_protocol(crate::uri::protocol(&tab.location).into());
                ui.set_left_tab(self.app.panes[side].active as i32);
                if !tab.focus_address {
                    ui.set_left_address(tab.address.as_str().into());
                }
                ui.set_left_filter(tab.filter.as_str().into());
                ui.set_left_error(tab.error.clone().unwrap_or_default().into());
                ui.set_left_busy(tab.loading);
                ui.set_left_summary(summary.into());
            } else {
                ui.set_right_parent_selected(tab.parent_focused());
                ui.set_right_parent_visible(
                    self.app.preferences.parent_entry && tab.location.parent().is_some(),
                );
                ui.set_right_rows(self.rows[side].clone().into());
                ui.set_right_committed_address(tab.location.label().into());
                ui.set_right_protocol(crate::uri::protocol(&tab.location).into());
                ui.set_right_tab(self.app.panes[side].active as i32);
                if !tab.focus_address {
                    ui.set_right_address(tab.address.as_str().into());
                }
                ui.set_right_filter(tab.filter.as_str().into());
                ui.set_right_error(tab.error.clone().unwrap_or_default().into());
                ui.set_right_busy(tab.loading);
                ui.set_right_summary(summary.into());
            }
            if tab.focus_address {
                ui.invoke_focus_address(side as i32);
            }
            if tab.focus_filter {
                ui.invoke_focus_filter(side as i32);
            }
            self.app.panes[side].tab_mut().focus_address = false;
            self.app.panes[side].tab_mut().focus_filter = false;
            self.app.panes[side].tab_mut().scroll_to_cursor = false;
        }
        if active_changed && !self.blocked() {
            ui.invoke_focus_files(self.app.active as i32);
        }
        self.sync_rename(ui);
        self.sync_icons(ui);
        self.sync_places(ui);
        self.sync_viewer(ui);
        self.sync_terminal(ui);
        let mut spec = self.dialog();
        spec.native_pickers(self.app.prompt.as_ref());
        if env!("RUST_COMMANDER_WIDGET_STYLE") == "fluent" {
            // Windows ContentDialog places the safe dismissal after actions;
            // macOS and GNOME put cancellation before the affirmative action.
            spec.buttons.sort_by_key(|(id, _, _)| id == "cancel");
        }
        if self.dialog_kind != spec.kind {
            self.field_error = None;
            self.invalid_fields.clear();
            self.dialog_kind = spec.kind.clone();
            if spec.kind == "preferences" {
                ui.set_settings_tab(0);
                ui.set_settings_folder_tab(0);
                ui.set_settings_appearance_tab(0);
            }
        }
        ui.set_dialog_preferences(spec.kind == "preferences");
        ui.set_settings_pages(self.settings_pages.clone());
        if self.labels_language != Some(self.app.preferences.language) {
            self.labels_language = Some(self.app.preferences.language);
            ui.set_settings_labels(strings(
                [
                    "General",
                    "Folders",
                    "Appearance",
                    "Shortcuts",
                    "Mail",
                    "Advanced",
                    "Browsing",
                    "Columns",
                    "Theme and icons",
                    "Toolbar",
                    "Command bar",
                    "Column order",
                    "Button order",
                    "Primary shortcut",
                    "Alternate shortcut",
                ]
                .map(|label| tr(label).into_owned()),
            ));
        }
        ui.set_settings_error_page(
            self.invalid_fields
                .keys()
                .next()
                .and_then(|id| spec.fields.iter().find(|field| &field.id == id))
                .map_or(-1, |field| field.page),
        );
        for field in &mut spec.fields {
            if let Some((value, _)) = self.invalid_fields.get(&field.id) {
                field.value = value.clone();
            }
        }
        #[cfg(target_os = "macos")]
        let native_extract = {
            let extract = !self.app.exiting && dialogs::native_supported(&spec);
            self.native_extract_request = Some(dialogs::native_extract::Request {
                ui: ui.as_weak(),
                spec: extract.then(|| self.native_dialog(&spec)),
                scheme: self.app.preferences.color_scheme,
            });
            extract
                && (self.native_extract.active()
                    || self.native_extract_inflight
                    || dialogs::native_extract::Host::available(ui))
        };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let native_extract = {
            let native_spec = self.native_dialog(&spec);
            #[cfg(target_os = "linux")]
            let parent = self.drag.linux.as_ref().and_then(|d| d.parent_handle());
            #[cfg(not(target_os = "linux"))]
            let parent = None;
            let active = self.native_forms.sync(
                ui,
                (!self.app.exiting).then_some(&native_spec),
                self.app.preferences.color_scheme,
                self.app.preferences.language,
                parent,
            );
            ui.set_native_form_open(active && self.native_forms.active());
            active
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let native_extract = false;
        ui.set_dialog_preferred_height(match spec.kind.as_str() {
            "exit" | "quit" => 240.0,
            "prompt" => {
                let macos = env!("RUST_COMMANDER_WIDGET_STYLE") == "cupertino";
                let fields: f32 = spec
                    .fields
                    .iter()
                    .map(|field| match field.kind {
                        2 => {
                            if macos {
                                26.0
                            } else {
                                36.0
                            }
                        }
                        4 => 174.0,
                        _ => {
                            if macos {
                                52.0
                            } else {
                                64.0
                            }
                        }
                    })
                    .sum();
                (fields + 180.0 + if spec.error.is_empty() { 0.0 } else { 40.0 })
                    .clamp(240.0, 700.0)
            }
            "pack" => {
                let macos = env!("RUST_COMMANDER_WIDGET_STYLE") == "cupertino";
                let fields: f32 = spec
                    .fields
                    .iter()
                    .map(|field| match field.kind {
                        2 => {
                            if macos {
                                26.0
                            } else {
                                36.0
                            }
                        }
                        4 => 174.0,
                        8 | 9 => 40.0,
                        _ => {
                            if macos {
                                52.0
                            } else {
                                64.0
                            }
                        }
                    })
                    .sum();
                (fields
                    + 180.0
                    + if spec.description.is_empty() {
                        0.0
                    } else {
                        40.0
                    })
                .clamp(384.0, 720.0)
            }
            "pack-progress" => 300.0,
            "preferences" => 700.0,
            "open-with" => 300.0,
            "open-as" => {
                if spec.fields.len() > 1 {
                    300.0
                } else {
                    240.0
                }
            }
            "workspaces" => 480.0,
            "history" => 520.0,
            "archive" => 520.0,
            "text-diff" => (spec.fields.len() as f32 * 32.0 + 240.0).clamp(300.0, 700.0),
            "updates" | "diagnostics" | "report" => 360.0,
            "donate" | "browser-url" => 300.0,
            "bookmarks" | "debug-console" => 620.0,
            _ => 700.0,
        });
        ui.set_dialog_diff(spec.kind == "text-diff");
        ui.set_dialog_pack(matches!(spec.kind.as_str(), "pack" | "pack-progress"));
        ui.set_dialog_simple(matches!(
            spec.kind.as_str(),
            "prompt" | "exit" | "quit" | "open-with" | "open-as" | "donate" | "browser-url"
        ));
        ui.set_dialog_primary(
            spec.kind == "quit"
                || (spec.buttons.iter().any(|(id, _, _)| id == "accept")
                    && matches!(
                        spec.kind.as_str(),
                        "pack" | "prompt" | "preferences" | "open-with" | "open-as"
                    )
                    && !self.app.prompt.as_ref().is_some_and(|prompt| {
                        matches!(
                            prompt.kind,
                            PromptKind::Trash(_)
                                | PromptKind::PermanentDelete(_)
                                | PromptKind::RemoteDelete { .. }
                        )
                    })),
        );
        ui.set_dialog_default_action(
            self.native_dialog(&spec)
                .default_action_id()
                .unwrap_or("")
                .into(),
        );
        ui.set_dialog_input_locked(self.desktop_commands.sending());
        ui.set_dialog_compact(matches!(
            spec.kind.as_str(),
            "text-diff"
                | "comparison"
                | "search"
                | "sync"
                | "history"
                | "pack"
                | "pack-progress"
                | "open-as"
                | "updates"
                | "diagnostics"
                | "report"
                | "donate"
                | "browser-url"
                | "email"
                | "bookmarks"
                | "debug-console"
        ));
        ui.set_dialog_title(if native_extract {
            "".into()
        } else {
            spec.title.into()
        });
        ui.set_dialog_description(spec.description.into());
        ui.set_dialog_error(
            self.invalid_fields
                .values()
                .next()
                .map(|(_, error)| error.clone())
                .or_else(|| self.field_error.clone())
                .unwrap_or(spec.error)
                .into(),
        );
        ui.set_dialog_busy(spec.busy);
        if spec.kind == "preferences" {
            publish_settings_fields(&self.fields, &mut self.field_cache, spec.fields);
        } else {
            publish(
                &self.fields,
                &mut self.field_cache,
                spec.fields,
                dialogs::Field::slint,
            );
        }
        publish(
            &self.form_rows,
            &mut self.form_row_cache,
            spec.rows,
            dialogs::Row::slint,
        );
        ui.set_dialog_fields(self.fields.clone().into());
        ui.set_dialog_rows(self.form_rows.clone().into());
        let buttons = spec
            .buttons
            .into_iter()
            .map(|(id, title, enabled)| (id, tr(&title).into_owned(), enabled))
            .collect::<Vec<_>>();
        publish(
            &self.dialog_buttons,
            &mut self.dialog_button_cache,
            buttons,
            |(id, title, enabled)| Command {
                id: id.into(),
                title: title.into(),
                enabled: *enabled,
            },
        );
        ui.set_dialog_buttons(self.dialog_buttons.clone().into());
        #[cfg(target_os = "macos")]
        if let Some(window) = &self.app.native_window {
            crate::native_files::set_window_controls_hidden(
                window.0,
                ui.get_viewer_visible() || !ui.get_dialog_title().is_empty(),
            );
        }
        if was_modal && !self.blocked() {
            // Removing a focused dialog otherwise leaves keyboard input without
            // a target (for example Cmd+Z immediately after confirming Copy).
            ui.invoke_focus_files(self.app.active as i32);
        }
    }

    fn sync_places(&mut self, ui: &CommanderWindow) {
        let mut entries = vec![("".into(), tr("Places").into_owned(), true, "places")];
        self.places.clear();
        for (name, path) in [
            ("Home", filesystem::home()),
            ("Desktop", filesystem::home().join("Desktop")),
            ("Documents", filesystem::home().join("Documents")),
            ("Downloads", filesystem::home().join("Downloads")),
            (
                "Computer",
                PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }),
            ),
        ] {
            let id = format!("place:{}", self.places.len());
            entries.push((id.clone(), tr(name).into_owned(), false, "places"));
            self.places.push((id, Location::Local(path)));
        }
        entries.push((
            "network".into(),
            tr("Network").into_owned(),
            false,
            "places",
        ));
        self.places
            .push(("network".into(), Location::Network { server: None }));
        entries.push((
            String::new(),
            tr("Favorites").into_owned(),
            true,
            "favorites",
        ));
        for (index, bookmark) in self.app.bookmarks.iter().enumerate() {
            let id = format!("bookmark:{index}");
            entries.push((id.clone(), bookmark.name.clone(), false, "favorites"));
            self.places.push((id, bookmark.location.clone()));
        }
        entries.push((String::new(), tr("Devices").into_owned(), true, "devices"));
        if self.docker_available {
            entries.push((
                "containers".into(),
                tr("Containers").into_owned(),
                false,
                "devices",
            ));
            self.places
                .push(("containers".into(), Location::Containers));
        }
        for drive in &self.mounted_drives {
            let id = format!("drive:{}", path_id(&drive.path));
            entries.push((id.clone(), drive.name.clone(), false, "devices"));
            self.places.push((id, Location::Local(drive.path.clone())));
        }
        entries.push((
            String::new(),
            tr("Connections").into_owned(),
            true,
            "connections",
        ));
        for (index, connection) in self.app.connections.iter().enumerate() {
            if !connection.listed {
                continue;
            }
            let id = format!("connection:{index}");
            entries.push((id.clone(), connection.name.clone(), false, "connections"));
            self.places.push((
                id,
                Location::Remote {
                    connection: connection.id.clone(),
                    path: connection.initial_path.clone(),
                },
            ));
        }
        entries.push((
            "Connections".into(),
            tr("Connections…").into_owned(),
            false,
            "connections",
        ));
        let entries = entries
            .into_iter()
            .filter_map(|(id, title, heading, section)| {
                let expanded = self.place_sections_expanded[place_section_index(section)?];
                (heading || expanded).then(|| Place {
                    removal: self
                        .drive_for_place(&id)
                        .and_then(|drive| drive.removal.as_ref())
                        .map_or("", |action| action.label())
                        .into(),
                    detail: self
                        .places
                        .iter()
                        .find(|(key, _)| key == &id)
                        .map(|(_, location)| location.label())
                        .unwrap_or_default()
                        .into(),
                    id: id.into(),
                    title: title.into(),
                    heading,
                    section: section.into(),
                    expanded,
                })
            })
            .collect::<Vec<_>>();
        ui.set_drive_removal_pending(self.drive_operation.is_some());
        if entries != self.place_cache {
            ui.set_places(Rc::new(VecModel::from(entries.clone())).into());
            self.place_cache = entries;
        }
    }

    fn sync_viewer(&mut self, ui: &CommanderWindow) {
        self.sync_source_views(ui);
        let opening = self.app.editor.is_some() && !ui.get_viewer_visible();
        ui.set_viewer_visible(self.app.editor.is_some());
        if let Some(editor) = &self.app.editor {
            ui.set_viewer_title(
                editor
                    .navigation
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| editor.title.clone())
                    .into(),
            );
            ui.set_viewer_path(editor.title.clone().into());
            ui.set_viewer_kind(editor.kind.into());
            ui.set_viewer_can_save(editor.editable);
            ui.set_viewer_svg(editor.svg.is_some());
            ui.set_viewer_svg_xml(editor.shows_svg_xml());
            if editor.svg.is_some() && !editor.shows_svg_xml() {
                ui.set_viewer_find_visible(false);
            }
            ui.set_viewer_pdf_document(editor.pdf.is_some());
            ui.set_viewer_locked(editor.pdf.as_ref().is_some_and(|p| p.locked));
            ui.set_viewer_busy(
                self.app.pending_pdf.is_some()
                    || editor.navigation.pending.is_some()
                    || editor
                        .pdf
                        .as_ref()
                        .is_some_and(|pdf| pdf.search_pending.is_some()),
            );
            ui.set_viewer_pdf_text(editor.pdf.as_ref().is_some_and(|pdf| pdf.text_view));
            ui.set_viewer_pdf_copy(
                editor
                    .pdf
                    .as_ref()
                    .is_some_and(|pdf| pdf.selection.as_ref().is_some_and(|r| !r.is_empty())),
            );
            let mark_stamp = (
                editor.navigation.id,
                editor.image_revision,
                editor.pdf.as_ref().and_then(|p| p.selection.clone()),
            );
            if self.pdf_marks_stamp.as_ref() != Some(&mark_stamp) {
                let marks = editor
                    .pdf
                    .as_ref()
                    .and_then(|pdf| {
                        pdf.selection
                            .as_ref()
                            .map(|r| pdf.text.rectangles(r, pdf.rotation))
                    })
                    .unwrap_or_default();
                ui.set_viewer_pdf_marks(
                    Rc::new(VecModel::from(
                        marks
                            .into_iter()
                            .map(|[x, y, x1, y1]| PdfMark {
                                x,
                                y,
                                width: x1 - x,
                                height: y1 - y,
                            })
                            .collect::<Vec<_>>(),
                    ))
                    .into(),
                );
                self.pdf_marks_stamp = Some(mark_stamp);
            }
            let notice = editor
                .pdf
                .as_ref()
                .filter(|p| !p.locked)
                .and_then(|pdf| {
                    pdf.text.error.as_deref().or_else(|| {
                        if pdf.text.text.is_empty() {
                            Some("No selectable text on this page. Scanned pages need OCR.")
                        } else if pdf.text.unmapped {
                            Some("Some PDF glyphs have no Unicode mapping.")
                        } else {
                            None
                        }
                    })
                })
                .filter(|_| editor.navigation.notice.is_empty())
                .unwrap_or(&editor.navigation.notice);
            ui.set_viewer_notice(tr(notice).into_owned().into());
            ui.set_viewer_fit_width(editor.navigation.fit_width);
            ui.set_viewer_text(
                if ui.get_viewer_source() {
                    editor.navigation.presentation.display(&editor.text)
                } else if editor.svg.is_some() {
                    ""
                } else {
                    &editor.text
                }
                .into(),
            );
            ui.set_viewer_editable(
                editor.editable
                    && editor.navigation.presentation.mode == crate::source_view::Mode::Plain,
            );
            ui.set_viewer_dirty(editor.dirty());
            ui.set_viewer_save_key(
                self.app
                    .preferences
                    .shortcuts
                    .get("SaveText")
                    .map(|binding| parity::display_binding(binding))
                    .unwrap_or_default()
                    .into(),
            );
            ui.set_viewer_confirm_close(editor.confirm_close);
            ui.set_viewer_error(editor.error.clone().unwrap_or_default().into());
            ui.set_viewer_text_controls(editor.image.is_none() && editor.pdf.is_none());
            ui.set_viewer_encoding(
                editor
                    .document
                    .as_ref()
                    .map(|d| d.encoding)
                    .or_else(|| editor.text_page.as_ref().map(|p| p.document.encoding))
                    .unwrap_or_default()
                    .label()
                    .into(),
            );
            ui.set_viewer_save_encoding(
                editor
                    .document
                    .as_ref()
                    .map(|d| d.encoding)
                    .unwrap_or_default()
                    .label()
                    .into(),
            );
            let hex_source = editor
                .kind
                .starts_with("Hex")
                .then_some(editor.navigation.source.as_ref())
                .flatten();
            let hex_offset = editor.navigation.last.unwrap_or(0);
            ui.set_viewer_pdf(
                editor.pdf.is_some() || editor.text_page.is_some() || hex_source.is_some(),
            );
            ui.set_viewer_has_previous(
                (editor.pdf.as_ref().is_some_and(|pdf| pdf.page > 0)
                    || editor.text_page.as_ref().is_some_and(|p| p.offset > 0)
                    || hex_source.is_some() && hex_offset > 0)
                    && self.app.pending_pdf.is_none()
                    && editor
                        .pdf
                        .as_ref()
                        .is_none_or(|p| p.search_pending.is_none()),
            );
            ui.set_viewer_has_next(
                (editor
                    .pdf
                    .as_ref()
                    .is_some_and(|pdf| pdf.page + 1 < pdf.pages)
                    || editor.text_page.as_ref().is_some_and(|p| p.next < p.total)
                    || hex_source.is_some_and(|s| hex_offset + 65536 < s.total))
                    && self.app.pending_pdf.is_none()
                    && editor
                        .pdf
                        .as_ref()
                        .is_none_or(|p| p.search_pending.is_none()),
            );
            ui.set_viewer_page(
                editor
                    .pdf
                    .as_ref()
                    .map(|pdf| format!("{} / {}", pdf.page + 1, pdf.pages))
                    .or_else(|| {
                        editor
                            .text_page
                            .as_ref()
                            .map(|p| format!("Bytes {}–{} / {}", p.offset, p.next, p.total))
                    })
                    .or_else(|| {
                        hex_source.map(|s| {
                            format!(
                                "Bytes {}–{} / {}",
                                hex_offset,
                                (hex_offset + 65536).min(s.total),
                                s.total
                            )
                        })
                    })
                    .unwrap_or_default()
                    .into(),
            );
            let stamp = (
                editor.navigation.id,
                editor.image_revision,
                editor.pdf.as_ref().map(|pdf| pdf.page).unwrap_or(0),
            );
            if self.viewer_stamp.as_ref() != Some(&stamp) {
                if editor.svg.is_none()
                    || self
                        .viewer_stamp
                        .as_ref()
                        .is_none_or(|old| old.0 != editor.navigation.id)
                {
                    ui.set_viewer_zoom(editor.zoom);
                }
                if let Some(svg) = &editor.svg {
                    let [width, height] = svg.image.display_size();
                    ui.set_viewer_svg_width(width);
                    ui.set_viewer_svg_height(height);
                }
                ui.set_viewer_image(
                    if editor.shows_svg_xml()
                        || editor.pdf.as_ref().is_some_and(|pdf| pdf.text_view)
                    {
                        Default::default()
                    } else {
                        editor.image.as_ref().map(image).unwrap_or_default()
                    },
                );
                self.viewer_stamp = Some(stamp);
            }
        } else {
            ui.set_viewer_svg(false);
            ui.set_viewer_svg_xml(false);
            self.viewer_stamp = None;
            self.pdf_marks_stamp = None;
        }
        if let Some(image) = self.viewer_svg_raster.update(
            svg_images::Request::viewer(self.app.editor.as_ref(), ui),
            &self.ctx,
        ) {
            ui.set_viewer_image(image);
        }
        if let Some(selection) = self
            .app
            .editor
            .as_mut()
            .and_then(|e| e.navigation.selection.take())
        {
            ui.invoke_select_viewer(selection.0, selection.1);
        }
        if opening {
            ui.invoke_focus_viewer();
        }
        self.native_viewer.sync(
            ui,
            self.app.editor.as_ref().map(|e| e.navigation.id),
            self.dark,
            &self.app.preferences,
        );
        ui.set_preview_visible(self.app.preferences.preview);
        ui.set_preview_video(self.app.preview.is_video());
        ui.set_preview_svg(self.app.preview.svg.is_some());
        ui.set_preview_svg_xml(self.app.preview.svg_xml);
        let image_target = self.app.preview.image_target();
        ui.set_preview_image_file(self.app.preferences.preview && image_target.is_some());
        ui.set_preview_can_open(
            (self.app.preview.external_video_path().is_some() || ui.get_preview_image_file())
                && !self.blocked(),
        );
        if self.app.preferences.preview {
            ui.set_preview_title(
                self.app
                    .preview
                    .target
                    .as_ref()
                    .map(|(_, entry)| entry.name.clone())
                    .unwrap_or_else(|| tr("Preview").into_owned())
                    .into(),
            );
            ui.set_preview_text(
                if self.app.preview.svg.is_none() || self.app.preview.svg_xml {
                    self.app
                        .preview
                        .presentation
                        .display(&self.app.preview.text)
                } else {
                    ""
                }
                .into(),
            );
            let stamp = self.app.preview.target.as_ref().map(|(location, entry)| {
                format!(
                    "{}:{:?}:{:?}:{}:{}:{}",
                    location.label(),
                    entry.path,
                    entry.modified,
                    entry.size,
                    entry.size_known,
                    self.app.preview.image.is_some() && !self.app.preview.svg_xml
                )
            });
            if self.preview_stamp != stamp {
                let details = self
                    .app
                    .preview
                    .image_details()
                    .into_iter()
                    .map(|(label, value)| ImageDetail {
                        label: label.into(),
                        value: value.into(),
                    })
                    .collect::<Vec<_>>();
                ui.set_preview_image_details(ModelRc::new(VecModel::from(details)));
                ui.set_preview_image(
                    self.app
                        .preview
                        .image
                        .as_ref()
                        .filter(|_| !self.app.preview.svg_xml)
                        .map(image)
                        .unwrap_or_default(),
                );
                self.preview_stamp = stamp;
            }
            if let Some(image) = self.preview_svg_raster.update(
                svg_images::Request::preview(&self.app.preview, ui),
                &self.ctx,
            ) {
                ui.set_preview_image(image);
            }
        } else {
            if self.preview_stamp.take().is_some() {
                ui.set_preview_image_details(ModelRc::default());
            }
            self.preview_svg_raster = Default::default();
        }
        let target = self
            .app
            .preview
            .external_video_path()
            .map(Path::to_owned)
            .or_else(|| image_target.map(|(_, entry)| entry.path.clone()));
        self.native_preview.sync(ui, target, self.dark);
    }

    fn sync_terminal(&mut self, ui: &CommanderWindow) {
        let was_visible = ui.get_terminal_visible();
        ui.set_terminal_visible(self.app.terminal_visible);
        if !self.app.terminal_visible {
            ui.set_terminal_focused(false);
            if was_visible {
                ui.invoke_focus_files(self.app.active as i32);
            }
        }
        let Some(terminal) = &mut self.app.terminal else {
            return;
        };
        // Keep the current screen during the drag and reflow it once on release.
        if !self.app.terminal_visible || ui.get_terminal_resizing() {
            return;
        }
        let _ = terminal.resize(
            ui.get_terminal_row_count() as u16,
            ui.get_terminal_column_count() as u16,
        );
        terminal.focused = ui.get_terminal_focused();
        ui.set_terminal_status(terminal.status.as_str().into());
        let screen = terminal.screen();
        let (rows, cols) = screen.size();
        let cursor_position = screen.cursor_position();
        let stamp = format!(
            "{rows}x{cols}:{}:{cursor_position:?}",
            String::from_utf8_lossy(&screen.contents_formatted()),
        );
        if self.last_terminal == stamp {
            return;
        }
        self.last_terminal = stamp;
        let mut lines = Vec::new();
        for row in 0..rows {
            let mut cells = Vec::new();
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                let cursor = cursor_position == (row, col);
                let background = cell.bgcolor();
                if !cursor && !cell.has_contents() && background == vt100::Color::Default {
                    continue;
                }
                cells.push(TerminalCell {
                    column: i32::from(col),
                    text: cell.contents().into(),
                    foreground: terminal_color(cell.fgcolor(), true),
                    background: terminal_color(background, false),
                    bold: cell.bold(),
                    cursor,
                });
            }
            lines.push(TerminalRow {
                text: cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .into(),
                cells: Rc::new(VecModel::from(cells)).into(),
            });
        }
        ui.set_terminal_rows(Rc::new(VecModel::from(lines)).into());
    }
}

fn terminal_color(color: vt100::Color, foreground: bool) -> slint::Color {
    match color {
        vt100::Color::Rgb(r, g, b) => slint::Color::from_rgb_u8(r, g, b),
        vt100::Color::Idx(index) => {
            const BASE: [[u8; 3]; 16] = [
                [0, 0, 0],
                [205, 49, 49],
                [13, 188, 121],
                [229, 229, 16],
                [36, 114, 200],
                [188, 63, 188],
                [17, 168, 205],
                [229, 229, 229],
                [102, 102, 102],
                [241, 76, 76],
                [35, 209, 139],
                [245, 245, 67],
                [59, 142, 234],
                [214, 112, 214],
                [41, 184, 219],
                [255, 255, 255],
            ];
            let [r, g, b] = if index < 16 {
                BASE[index as usize]
            } else if index < 232 {
                let n = index - 16;
                let c = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                [c(n / 36), c((n / 6) % 6), c(n % 6)]
            } else {
                let c = 8 + (index - 232) * 10;
                [c, c, c]
            };
            slint::Color::from_rgb_u8(r, g, b)
        }
        _ => {
            if foreground {
                slint::Color::from_rgb_u8(225, 225, 230)
            } else {
                slint::Color::from_rgb_u8(16, 16, 21)
            }
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        if let Some(preparation) = &self.drag.preparation {
            preparation.cancel.store(true, Ordering::Relaxed);
        }

        if let Some(cancel) = &self.app.oauth_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.app.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.app.save_settings();
    }
}

// A native sheet is posted outside the timer driver. Chain screenshot steps so
// overdue timers cannot overtake its presentation during a busy startup.
#[cfg(feature = "screenshot")]
struct SmokeStep {
    name: String,
    delay: u64,
    action: Box<dyn FnMut() -> bool>,
}
#[cfg(feature = "screenshot")]
fn smoke_steps(mut steps: std::collections::VecDeque<SmokeStep>, done: Rc<std::cell::Cell<bool>>) {
    if let Some(step) = steps.pop_front() {
        smoke_step(step, steps, done, 0);
    } else {
        done.set(true);
    }
}
#[cfg(feature = "screenshot")]
fn smoke_step(
    mut step: SmokeStep,
    steps: std::collections::VecDeque<SmokeStep>,
    done: Rc<std::cell::Cell<bool>>,
    retries: u32,
) {
    slint::Timer::single_shot(Duration::from_millis(step.delay), move || {
        if (step.action)() {
            smoke_steps(steps, done);
        } else {
            // File operations can outlast native form startup on a hosted runner.
            let max_retries = if step.name == "wait-operation" {
                600
            } else {
                100
            };
            assert!(
                retries < max_retries,
                "Screenshot step '{}' did not finish after {max_retries} retries",
                step.name
            );
            step.delay = 50;
            smoke_step(step, steps, done, retries + 1);
        }
    });
}

/// Starts the desktop application, restores windows with the supplied startup paths, and
/// runs the Slint event loop until quit.
///
/// # Errors
///
/// Returns an error if the UI backend, windows, or event loop cannot be initialized or run.
pub fn run(paths: &[PathBuf]) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // Slint otherwise reinstalls its default menu whenever the window gains
        // focus, replacing our commands and their guarded Quit handler.
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        let mut backend = i_slint_backend_winit::Backend::builder()
            .with_default_menu_bar(false)
            .with_window_attributes_hook(|attributes| {
                attributes
                    .with_titlebar_transparent(true)
                    .with_title_hidden(true)
                    .with_fullsize_content_view(true)
            });
        if let Ok(selection) = std::env::var("SLINT_BACKEND")
            && let Some(renderer) = selection.strip_prefix("winit-")
        {
            backend = backend.with_renderer_name(renderer);
        }
        slint::platform::set_platform(Box::new(backend.build()?))?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let backend = slint::BackendSelector::new().backend_name("winit".into());
        // Match Slint's own Win32 menu setup: DWM window transparency
        // makes native menu text nearly invisible on light surfaces.
        #[cfg(target_os = "windows")]
        let backend = backend
            .with_winit_window_attributes_hook(|attributes| attributes.with_transparent(false));
        backend.select()?;
    }
    #[cfg(feature = "screenshot")]
    if let Some(path) = std::env::var_os("RUST_COMMANDER_ICON_GALLERY_TO") {
        return icon_smoke::run(path.into());
    }
    let smoke_ui = windows::restore(paths, settings::load())?;
    #[cfg(not(feature = "screenshot"))]
    let _ = &smoke_ui;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(50),
        windows::tick,
    );
    #[cfg(feature = "screenshot")]
    let screenshot_timer = Rc::new(slint::Timer::default());
    #[cfg(feature = "screenshot")]
    if let Some(path) = std::env::var_os("RUST_COMMANDER_SCREENSHOT_TO") {
        let weak = smoke_ui.as_weak();
        if let Ok(action) = std::env::var("RUST_COMMANDER_SCREENSHOT_ACTION") {
            let action_ui = smoke_ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(750), move || {
                if let Some(ui) = action_ui.upgrade() {
                    if let Some(title) = action.strip_prefix("Menu:") {
                        ui.invoke_show_menu(title.into());
                    } else if let Some(section) = action.strip_prefix("ToggleSection:") {
                        ui.invoke_toggle_place_section(section.into());
                    } else if let Some(file) = action.strip_prefix("Open:") {
                        ui.invoke_opened(0, path_id(Path::new(file)).into());
                    } else if let Some(uri) = action.strip_prefix("Navigate:") {
                        ui.invoke_navigate(0, uri.into());
                    } else {
                        ui.invoke_action(action.into());
                    }
                }
            });
        }
        let sequence_done = Rc::new(std::cell::Cell::new(true));
        if let Ok(sequence) = std::env::var("RUST_COMMANDER_SCREENSHOT_SEQUENCE") {
            let steps: Vec<(u64, String, String)> = serde_json::from_str(&sequence)
                .expect("Screenshot sequence must contain delay, callback, value tuples");
            let mut previous = 0;
            let mut scheduled = std::collections::VecDeque::new();
            for (delay, callback, value) in steps {
                let delay = delay.min(30_000);
                let interval = delay.saturating_sub(previous);
                previous = delay;
                let step_ui = smoke_ui.as_weak();
                let mut payload = Some((callback.clone(), value));
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                let mut field_entered = false;
                scheduled.push_back(SmokeStep {
                    name: callback,
                    delay: interval,
                    action: Box::new(move || {
                        let callback = &payload.as_ref().unwrap().0;
                        if callback == "wait-operation" {
                            return windows::smoke_operation_finished();
                        }
                        let native = (callback.starts_with("native-")
                            && callback != "native-viewer")
                            || (cfg!(target_os = "macos") && callback == "settings-page");
                        if native
                            && callback != "native-check-closed"
                            && !windows::native_form_ready()
                        {
                            return false;
                        }
                        let (callback, value) = payload.as_ref().unwrap().clone();
                        if let Some(ui) = step_ui.upgrade() {
                            match callback.as_str() {
                                "navigate" => ui.invoke_navigate(0, value.into()),
                                "open" => ui.invoke_opened(0, path_id(Path::new(&value)).into()),
                                "click" => {
                                    ui.invoke_clicked_file(0, path_id(Path::new(&value)).into())
                                }
                                "inline-rename" => {
                                    use slint::platform::{Key, WindowEvent};
                                    assert!(
                                        !ui.get_left_rename().id.is_empty(),
                                        "The left pane's inline rename editor must be active"
                                    );
                                    for text in [SharedString::from(value), Key::Return.into()] {
                                        ui.window().dispatch_event(WindowEvent::KeyPressed {
                                            text: text.clone(),
                                        });
                                        ui.window()
                                            .dispatch_event(WindowEvent::KeyReleased { text });
                                    }
                                }
                                "menu" => ui.invoke_show_menu(value.into()),
                                "action" => ui.invoke_action(value.into()),
                                "dialog" => ui.invoke_dialog_action(value.into()),
                                "settings-page" => {
                                    #[cfg(target_os = "macos")]
                                    windows::native_extract_smoke("native-page", &value);
                                    #[cfg(any(target_os = "windows", target_os = "linux"))]
                                    match windows::native_form_smoke("native-page", &value) {
                                        Some(false) => return false,
                                        Some(true) => {}
                                        None => ui.invoke_show_settings_page(
                                            value.parse().expect("Settings page must be a number"),
                                        ),
                                    }
                                }
                                "select" => ui.invoke_dialog_select(value.into()),
                                "viewer" => ui.invoke_viewer_action(value.into()),
                                "viewer-edit" => ui.invoke_viewer_edit(value.into()),
                                "viewer-assert" => {
                                    let expected: serde_json::Value = serde_json::from_str(&value)
                                        .expect("Viewer assertions must be an object");
                                    for (key, value) in expected
                                        .as_object()
                                        .expect("Viewer assertions must be an object")
                                    {
                                        match key.as_str() {
                                            "native" => assert_eq!(
                                                ui.get_viewer_native(),
                                                value.as_bool().unwrap()
                                            ),
                                            "dirty" => assert_eq!(
                                                ui.get_viewer_dirty(),
                                                value.as_bool().unwrap()
                                            ),
                                            "query" => assert_eq!(
                                                ui.get_viewer_query().as_str(),
                                                value.as_str().unwrap()
                                            ),
                                            "find" => assert_eq!(
                                                ui.get_viewer_find_visible(),
                                                value.as_bool().unwrap()
                                            ),
                                            "tools" => assert_eq!(
                                                ui.get_viewer_tools_visible(),
                                                value.as_bool().unwrap()
                                            ),
                                            "mode" => assert_eq!(
                                                ui.get_viewer_source_mode().as_str(),
                                                value.as_str().unwrap()
                                            ),
                                            _ => panic!("Unknown viewer assertion"),
                                        }
                                    }
                                }
                                "viewer-find" => ui.invoke_focus_viewer_search(),
                                "viewer-tools" => ui.invoke_show_viewer_tools(),
                                "native-viewer" => {
                                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                                    {
                                        let (id, value): (String, String) = serde_json::from_str(
                                            &value,
                                        )
                                        .expect("Native viewer smoke needs a control/value pair");
                                        windows::native_viewer_smoke(&id, &value);
                                    }
                                }
                                "resize" => {
                                    let (width, height): (f32, f32) = serde_json::from_str(&value)
                                        .expect("Screenshot resize must be a width/height pair");
                                    // Honor the screenshot scale override on Retina displays.
                                    let scale = ui.window().scale_factor();
                                    ui.window().set_size(slint::PhysicalSize::new(
                                        (width * scale).round() as u32,
                                        (height * scale).round() as u32,
                                    ));
                                }
                                "sort" => {
                                    let (side, column): (i32, i32) = serde_json::from_str(&value)
                                        .expect("Screenshot sort must be a pane/column pair");
                                    ui.invoke_sort(side, column);
                                }
                                "parent" => {
                                    let (side, open): (i32, bool) = serde_json::from_str(&value)
                                        .expect("Screenshot parent must be a pane/open pair");
                                    ui.invoke_parent_entry(side, open);
                                }
                                "native-field"
                                | "native-field-return"
                                | "native-action"
                                | "native-check" => {
                                    #[cfg(target_os = "macos")]
                                    windows::native_extract_smoke(&callback, &value);
                                    #[cfg(any(target_os = "windows", target_os = "linux"))]
                                    {
                                        if !field_entered {
                                            if !windows::native_form_smoke(
                                                if callback == "native-field-return" {
                                                    "native-field"
                                                } else {
                                                    &callback
                                                },
                                                &value,
                                            )
                                            .expect("Native form must be active")
                                            {
                                                return false;
                                            }
                                            field_entered = true;
                                        }
                                        if callback == "native-field-return"
                                            && !windows::native_form_smoke(
                                                "native-action",
                                                "return",
                                            )
                                            .expect("Native form must be active")
                                        {
                                            return false;
                                        }
                                    }
                                }
                                #[cfg(target_os = "macos")]
                                "native-key"
                                | "native-check-field"
                                | "native-check-focus"
                                | "native-check-closed" => {
                                    windows::native_extract_smoke(&callback, &value);
                                }
                                "field" => {
                                    let (id, value): (String, String) =
                                        serde_json::from_str(&value)
                                            .expect("Screenshot field must be an id/value pair");
                                    ui.invoke_dialog_field(id.into(), value.into());
                                }
                                _ => panic!("Unsupported screenshot callback"),
                            }
                        }
                        payload.take();
                        true
                    }),
                });
            }
            sequence_done.set(false);
            smoke_steps(scheduled, sequence_done.clone());
        }
        if let Ok(action) = std::env::var("RUST_COMMANDER_SCREENSHOT_VIEWER_ACTION") {
            let viewer_ui = smoke_ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(1250), move || {
                if let Some(ui) = viewer_ui.upgrade() {
                    ui.invoke_viewer_action(action.into());
                }
            });
        }
        let capture_timer = Rc::downgrade(&screenshot_timer);
        let capture_at = std::time::Instant::now()
            + Duration::from_millis(
                std::env::var("RUST_COMMANDER_SCREENSHOT_DELAY_MS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(2000)
                    .clamp(500, 30_000),
            );
        screenshot_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                if !sequence_done.get() || std::time::Instant::now() < capture_at {
                    return;
                }
                if let Some(ui) = weak.upgrade() {
                    #[cfg(any(target_os = "windows", target_os = "linux"))]
                    if let Some(complete) = windows::native_form_snapshot(Path::new(&path)) {
                        if complete {
                            if let Some(timer) = capture_timer.upgrade() {
                                timer.stop();
                            }
                            if std::env::var_os("RUST_COMMANDER_SMOKE_KEEP_OPEN").is_none() {
                                let _ = slint::quit_event_loop();
                            }
                        }
                        return;
                    }
                    if let Some(timer) = capture_timer.upgrade() {
                        timer.stop();
                    }
                    eprintln!(
                        "Location snapshot: {} · {} rows · {}",
                        ui.get_left_protocol(),
                        ui.get_left_rows().row_count(),
                        if ui.get_breadcrumbs_mode() {
                            "breadcrumbs"
                        } else {
                            "address"
                        }
                    );
                    eprintln!(
                        "Progress snapshot: indeterminate={} value={} text={} speed={}",
                        ui.get_progress_indeterminate(),
                        ui.get_progress(),
                        ui.get_progress_text(),
                        ui.get_transfer_speed()
                    );
                    if ui.get_tree_visible() {
                        let rows = ui.get_tree_rows();
                        let selected = rows
                            .iter()
                            .find(|r| r.selected)
                            .map(|r| (r.index, r.title.to_string()));
                        eprintln!(
                            "Tree snapshot: {} rows, selected {selected:?}, scroll {}",
                            rows.row_count(),
                            ui.get_tree_scroll_position()
                        );
                    }
                    #[cfg(target_os = "macos")]
                    if windows::native_extract_snapshot(Path::new(&path)) {
                        eprintln!("Native Extract sheet snapshot saved");
                        if std::env::var_os("RUST_COMMANDER_SMOKE_KEEP_OPEN").is_none() {
                            let _ = slint::quit_event_loop();
                        }
                        return;
                    }
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    if windows::native_viewer_snapshot(Path::new(&path)) {
                        if std::env::var_os("RUST_COMMANDER_SMOKE_KEEP_OPEN").is_none() {
                            let _ = slint::quit_event_loop();
                        }
                        return;
                    }
                    let result = ui
                        .window()
                        .take_snapshot()
                        .map_err(anyhow::Error::from)
                        .and_then(|buffer| {
                            ::image::save_buffer(
                                &path,
                                buffer.as_bytes(),
                                buffer.width(),
                                buffer.height(),
                                ::image::ColorType::Rgba8,
                            )
                            .map_err(anyhow::Error::from)
                        });
                    if let Err(error) = result {
                        eprintln!("Could not save Slint snapshot: {error:#}");
                    }
                }
                if std::env::var_os("RUST_COMMANDER_SMOKE_KEEP_OPEN").is_none() {
                    let _ = slint::quit_event_loop();
                }
            },
        );
    }
    let result = slint::run_event_loop_until_quit();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    windows::shutdown_native_forms();
    result?;
    Ok(())
}

fn wire(ui: &CommanderWindow, state: Rc<RefCell<Adapter>>) {
    ui.set_menu_titles(
        Rc::new(VecModel::from(
            action_menu_definitions()
                .into_iter()
                .map(|menu| SharedString::from(menu.title))
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    ui.set_system_menubar(cfg!(target_os = "macos"));
    let drag_ui = ui.as_weak();
    ui.on_window_drag(move || {
        use slint::winit_030::WinitWindowAccessor;
        if let Some(ui) = drag_ui.upgrade() {
            ui.window().with_winit_window(|window| {
                let _ = window.drag_window();
            });
        }
    });
    ui.global::<Words>()
        .on_translate(|text, _version| tr(&text).into_owned().into());
    drag::wire(ui, state.clone());
    macro_rules! callback {
        ($method:ident, |$adapter:ident, $window:ident $(, $arg:ident)*| $body:block) => {{
            let state=state.clone(); let weak=ui.as_weak();
            ui.$method(move |$($arg),*| {
                let Some($window)=weak.upgrade() else {return Default::default();};
                windows::with_state(&state,|$adapter| {
                  $adapter.ctx.request_repaint();
                  let result=$body;
                  $adapter.sync(&$window);
                  result
                })
            });
        }};
    }
    callback!(on_preview_focus_open, |a, w| {
        a.native_preview.focus();
    });
    callback!(on_open_preview_image, |a, w| {
        if !a.blocked()
            && !a.app.exiting
            && a.app.preferences.preview
            && let Some((location, entry)) = a.app.preview.image_target().cloned()
        {
            a.app
                .view_as(entry, false, location, crate::viewer::Mode::Auto, &a.ctx);
        }
    });
    callback!(on_action, |a, w, id| {
        if matches!(id.as_str(), "FocusNext" | "FocusPrevious") && w.get_focused_control() >= 0 {
            a.extra.focus_index = w.get_focused_control() as usize;
        }
        a.action(&id);
    });
    callback!(on_tree_key, |a, w, index, event| {
        a.tree_key(index, event)
    });
    callback!(on_tree_action, |a, w, index, toggle| {
        a.tree_action(index, toggle);
    });
    callback!(on_toggle_place_section, |a, w, section| {
        if let Some(index) = place_section_index(section.as_str()) {
            a.place_sections_expanded[index] = !a.place_sections_expanded[index];
        }
    });
    callback!(on_place, |a, w, id| {
        if !a.blocked() {
            if let Some((_, location)) =
                a.places.iter().find(|(key, _)| key == id.as_str()).cloned()
            {
                a.app.tab_mut().navigate(location, &a.ctx);
            } else {
                a.action(&id);
            }
        }
    });
    callback!(on_remove_drive, |a, w, id| {
        a.remove_drive(&id);
    });
    callback!(on_place_menu, |a, w, id| {
        let commands = if a.blocked() {
            Vec::new()
        } else if let Some(action) = a
            .drive_for_place(&id)
            .and_then(|drive| drive.removal.as_ref())
        {
            vec![MenuEntry {
                id: format!("RemoveDrive:{id}").into(),
                title: tr(action.label()).into_owned().into(),
                enabled: a.drive_operation.is_none() && a.app.job.is_none(),
                ..Default::default()
            }]
        } else if let Some(index) = id.strip_prefix("bookmark:") {
            vec![MenuEntry {
                id: format!("RemoveBookmark:{index}").into(),
                title: tr("Remove bookmark").into_owned().into(),
                enabled: true,
                ..Default::default()
            }]
        } else if let Some(index) = id.strip_prefix("connection:") {
            vec![
                MenuEntry {
                    id: format!("EditConnection:{index}").into(),
                    title: tr("Edit").into_owned().into(),
                    enabled: true,
                    ..Default::default()
                },
                MenuEntry {
                    id: format!("ForgetCredentials:{index}").into(),
                    title: tr("Forget credentials").into_owned().into(),
                    enabled: true,
                    ..Default::default()
                },
            ]
        } else {
            Vec::new()
        };
        let show = !commands.is_empty();
        w.set_menu_items(Rc::new(VecModel::from(commands)).into());
        show
    });
    callback!(on_menu, |a, w, title| {
        if let Some(items) = a.context_commands(&title) {
            w.set_menu_items(Rc::new(VecModel::from(items)).into());
            return;
        }
        if let Some(index) = w.get_menu_titles().iter().position(|name| name == title) {
            w.set_menu_heading_index(index as i32);
        }
        let entries = action_menu_definitions()
            .into_iter()
            .find(|menu| menu.title == title.as_str())
            .map(|menu| menu.entries().collect::<Vec<_>>())
            .unwrap_or_default();
        let items = entries
            .into_iter()
            .map(|entry| {
                let Some((title, action)) = entry else {
                    return MenuEntry {
                        separator: true,
                        ..Default::default()
                    };
                };
                let id = format!("{action:?}");
                MenuEntry {
                    title: tr(title).into_owned().into(),
                    shortcut: a
                        .app
                        .preferences
                        .shortcuts
                        .get(&id)
                        .map(|binding| parity::display_binding(binding))
                        .unwrap_or_default()
                        .into(),
                    enabled: !a.blocked() && a.action_available(&id),
                    id: id.into(),
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        w.set_menu_items(Rc::new(VecModel::from(items)).into());
    });
    callback!(on_tab, |a, w, side, index| {
        if !a.blocked()
            && (0..2).contains(&side)
            && index >= 0
            && (index as usize) < a.app.panes[side as usize].tabs.len()
        {
            a.app.active = side as usize;
            a.app.panes[side as usize].active = index as usize;
            w.invoke_focus_files(side);
        }
    });
    callback!(on_context_target, |a, w, side, kind| {
        if !a.blocked() && (0..2).contains(&side) {
            a.context_target(side as usize, &kind);
            w.invoke_focus_files(side);
        }
    });
    callback!(on_close_tab, |a, w, side, index| {
        if !a.blocked()
            && (0..2).contains(&side)
            && index >= 0
            && (index as usize) < a.app.panes[side as usize].tabs.len()
        {
            a.app.panes[side as usize].close_tab(index as usize);
        }
    });
    callback!(on_menu_key, |a, w, event| { a.menu_key(&w, &event) });
    ui.on_menu_start({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                let mut offset = 0;
                let items = ui
                    .get_menu_items()
                    .iter()
                    .map(|mut item| {
                        item.offset = offset;
                        offset += if item.separator { 9 } else { 28 };
                        item
                    })
                    .collect::<Vec<_>>();
                ui.set_menu_content_height(offset);
                ui.set_menu_items(Rc::new(VecModel::from(items)).into());
                ui.set_menu_index(
                    ui.get_menu_items()
                        .iter()
                        .position(|item| item.enabled)
                        .map_or(-1, |index| index as i32),
                );
            }
        }
    });
    callback!(on_address_edited, |a, w, side, text| {
        if !a.blocked() && (0..2).contains(&side) {
            a.app.panes[side as usize].tab_mut().address = text.to_string();
        }
    });
    callback!(on_breadcrumb, |a, w, side, index| {
        if !a.blocked()
            && (0..2).contains(&side)
            && index >= 0
            && let Some(location) = a.breadcrumbs[side as usize].get(index as usize).cloned()
        {
            a.app.active = side as usize;
            a.app.tab_mut().navigate(location, &a.ctx);
        }
    });
    callback!(on_navigate, |a, w, side, text| {
        if side >= 0 {
            a.navigate(side as usize, &text);
        }
    });
    callback!(on_filter, |a, w, side, text| {
        if !a.blocked() && (0..2).contains(&side) {
            a.app.panes[side as usize].tab_mut().filter = text.to_string();
        }
    });
    callback!(on_selected, |a, w, side, id, toggle, range| {
        if side >= 0 {
            a.select(side as usize, &id, toggle, range);
        }
    });
    callback!(on_clicked_file, |a, w, side, id| {
        if !a.blocked() && (0..2).contains(&side) && a.entry(side as usize, &id).is_some() {
            a.select(side as usize, &id, false, false);
        }
    });
    callback!(on_rename_file, |a, w, side, id| {
        if !a.blocked()
            && side as usize == a.app.active
            && a.action_available("Rename")
            && let Some(entry) = a.entry(side as usize, &id)
            && a.app.tab().cursor.as_ref() == Some(&entry.path)
        {
            a.app.act(Action::Rename, &a.ctx);
        }
    });
    let edits = state.clone();
    ui.on_rename_edited(move |side, id, text| {
        let mut a = edits.borrow_mut();
        if a.current_rename(side as usize, &id).is_some() {
            let edit = a.app.rename_edit.as_mut().unwrap();
            edit.draft = text.to_string();
            if edit.error.take().is_some() {
                a.ctx.request_repaint();
            }
        }
    });
    callback!(on_rename_finished, |a, w, side, id, text, accept| {
        if a.current_rename(side as usize, &id).is_some() {
            if accept {
                a.app.finish_rename(&text, &a.ctx);
            } else {
                a.app.rename_edit = None;
            }
            if a.app.rename_edit.is_none() {
                w.invoke_focus_files(side);
            }
        }
    });
    callback!(on_opened, |a, w, side, id| {
        if side >= 0 {
            a.open(side as usize, &id);
        }
    });
    callback!(on_parent_entry, |a, w, side, open| {
        if side >= 0 {
            a.parent_entry(side as usize, open);
        }
    });
    callback!(on_resize_column, |a, w, index, width, finished| {
        if !a.blocked()
            && index >= 0
            && width.is_finite()
            && (40.0..=800.0).contains(&width)
            && let Some(column) = a.app.preferences.columns.get_mut(index as usize)
        {
            column.width = width;
            if finished {
                a.app.save_settings();
            }
        }
    });
    callback!(on_sort, |a, w, side, index| {
        if !a.blocked()
            && (0..2).contains(&side)
            && index >= 0
            && let Some(column) = a.app.preferences.columns.get(index as usize)
            && let Some(sort) = column.kind.sort()
        {
            a.app.active = side as usize;
            w.invoke_focus_files(side);
            let tab = a.app.panes[side as usize].tab_mut();
            tab.descending = tab.sort == sort && !tab.descending;
            tab.sort = sort;
            let sort = tab.listing_sort();
            filesystem::sort_entries_with_options(
                &mut tab.entries,
                sort,
                tab.descending,
                tab.folders_first,
            );
        }
    });
    callback!(on_resize_panes, |a, w, ratio, finished| {
        a.app.preferences.layout.set_ratio(ratio);
        if finished {
            a.app.save_settings();
        }
    });
    callback!(on_resize_side_panel, |a, w, panel, width, finished| {
        let target = match panel {
            0 => Some((&mut a.app.preferences.sidebar_width, 120.0, 360.0)),
            1 => Some((&mut a.app.preferences.tree_width, 160.0, 480.0)),
            2 => Some((&mut a.app.preferences.preview_width, 180.0, 640.0)),
            _ => None,
        };
        if let Some((target, minimum, maximum)) = target
            && width.is_finite()
        {
            *target = width.clamp(minimum, maximum);
            if finished {
                a.app.save_settings();
            }
        }
    });
    callback!(on_dropped, |a, w, side, data| {
        if side >= 0 {
            a.drop_files(side as usize, data)
        } else {
            false
        }
    });
    callback!(on_global_key, |a, w, event| { a.global_key(&w, event) });
    callback!(on_pane_key, |a, w, side, event| {
        a.pane_key(&w, side, event)
    });
    callback!(on_dialog_field, |a, w, id, value| {
        a.edit_field(&id, &value);
    });
    callback!(on_dialog_action, |a, w, id| {
        a.dialog_action(&id);
    });
    callback!(on_dialog_select, |a, w, id| {
        a.dialog_select(&id);
    });
    callback!(on_viewer_edit, |a, w, text| {
        if let Some(editor) = &mut a.app.editor
            && editor.editable
            && editor.navigation.presentation.mode == crate::source_view::Mode::Plain
        {
            editor.text = text.to_string();
            editor.navigation.draft_revision = editor.navigation.draft_revision.wrapping_add(1);
            editor.navigation.draft_due = std::time::Instant::now() + Duration::from_millis(500);
        }
    });
    callback!(on_viewer_action, |a, w, id| {
        a.viewer_action(&id);
    });
    callback!(on_preview_source_mode_selected, |a, w, label| {
        a.app.preview.presentation.select(&label);
    });
    callback!(on_toggle_preview_svg, |a, w| {
        if a.app.preferences.preview && a.app.preview.svg.is_some() {
            a.app.preview.svg_xml = !a.app.preview.svg_xml;
        }
    });
    callback!(on_viewer_pdf_select, |a, w, x, y, begin| {
        a.pdf_select(x, y, begin);
    });
    let key_state = state.clone();
    ui.on_terminal_key(move |event| windows::with_state(&key_state, |a| a.terminal_key(event)));
    let terminal_state = state.clone();
    let terminal_ui = ui.as_weak();
    ui.on_refresh_terminal(move || {
        if let Some(ui) = terminal_ui.upgrade()
            && let Ok(mut adapter) = terminal_state.try_borrow_mut()
        {
            if let Some(terminal) = &mut adapter.app.terminal {
                terminal.poll();
            }
            adapter.sync_terminal(&ui);
        }
    });
    let terminal_ui = ui.as_weak();
    let refresh_pending = Arc::new(AtomicBool::new(false));
    state.borrow_mut().ctx.on_terminal_output(move || {
        if refresh_pending.swap(true, Ordering::Relaxed) {
            return;
        }
        let pending = refresh_pending.clone();
        if terminal_ui
            .upgrade_in_event_loop(move |ui| {
                // Allow another wakeup before draining the queue so new output
                // can schedule a refresh even if it arrives during this one.
                pending.store(false, Ordering::Relaxed);
                ui.invoke_refresh_terminal();
            })
            .is_err()
        {
            refresh_pending.store(false, Ordering::Relaxed);
        }
    });
    use slint::winit_030::WinitWindowAccessor;
    let event_state = state.clone();
    let weak = ui.as_weak();
    let modifiers = std::cell::Cell::new([false; 4]);
    ui.window().on_winit_window_event(move |window, event| {
        use slint::winit_030::winit::event::WindowEvent;
        if let Some(ui) = weak.upgrade() {
            match event {
                WindowEvent::ModifiersChanged(next) => {
                    let pressed_modifiers = next.state();
                    event_state.borrow_mut().drag.move_modifier = (pressed_modifiers.shift_key()
                        || cfg!(target_os = "macos") && pressed_modifiers.super_key())
                        && !pressed_modifiers.control_key()
                        && !pressed_modifiers.alt_key();
                    sync_modifiers(&ui, &modifiers, next.state());
                    return slint::winit_030::EventResult::Propagate;
                }
                WindowEvent::Focused(false) => sync_modifiers(&ui, &modifiers, Default::default()),
                _ => {}
            }
            if matches!(
                event,
                WindowEvent::MouseInput {
                    state: slint::winit_030::winit::event::ElementState::Released,
                    button: slint::winit_030::winit::event::MouseButton::Left,
                    ..
                }
            ) {
                drag::prime_release(&event_state, &ui);
            }
            let leaving = matches!(event, WindowEvent::CursorLeft { .. }) || matches!(event,
                WindowEvent::CursorMoved { position, .. } if position.x < 0.0 || position.y < 0.0 || position.x >= f64::from(window.size().width) || position.y >= f64::from(window.size().height));
            if leaving { drag::prime_exit(&event_state, &ui); }
            let mut a = event_state.borrow_mut();
            if matches!(event, WindowEvent::Resized(_) | WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. } | WindowEvent::ThemeChanged(_) | WindowEvent::Focused(_) | WindowEvent::HoveredFileCancelled | WindowEvent::DroppedFile(_)) {
                a.ctx.request_repaint();
            }
            match event {
                WindowEvent::MouseInput {
                    state,
                    button: slint::winit_030::winit::event::MouseButton::Left,
                    ..
                } => {
                    a.drag.pressed =
                        *state == slint::winit_030::winit::event::ElementState::Pressed;
                    drag::trace(if a.drag.pressed {
                        "winit press"
                    } else {
                        "winit release"
                    });
                }
                WindowEvent::CursorLeft { .. } => {
                    drag::trace(&format!("cursor left held={} pending={}", a.drag.pressed, a.drag.pending.is_some()));
                    a.drag.outside = true;
                },
                WindowEvent::CursorEntered { .. } => a.drag.outside = false,
                WindowEvent::CursorMoved { position, .. } => {
                    if a.drag.pressed { drag::trace(&format!("held pointer {},{}", position.x, position.y)); }
                    let size = window.size();
                    a.drag.cursor = Some(slint::LogicalPosition::new(
                        (position.x / f64::from(window.scale_factor())) as f32,
                        (position.y / f64::from(window.scale_factor())) as f32,
                    ));
                    a.drag.outside = position.x < 0.0
                        || position.y < 0.0
                        || position.x >= f64::from(size.width)
                        || position.y >= f64::from(size.height);
                }
                WindowEvent::HoveredFile(path) => {
                    drag::trace("native hover");
                    if a.drag.hovered.is_empty() {
                        a.drag.last_hit = None;
                        a.drag.hits.borrow_mut().clear();
                    }
                    if !a.drag.hovered.contains(path) {
                        a.drag.hovered.push(path.clone());
                    }
                }
                WindowEvent::HoveredFileCancelled if a.pending_drops.is_empty() => {
                    a.drag.hovered.clear();
                }
                _ => {}
            }
            if let WindowEvent::DroppedFile(path) = event
                && !a.blocked()
            {
                drag::trace("native drop");
                if a.pending_drops.is_empty() {
                    use raw_window_handle::HasWindowHandle;
                    let position = window
                        .window_handle()
                        .window_handle()
                        .ok()
                        .and_then(|handle| {
                            crate::native_files::drop_position(
                                handle.as_raw(),
                                f64::from(window.scale_factor()),
                            )
                        });
                    a.drag.position = position;
                    a.drag.drop_action = Some(if a.drag.buttons().1 {
                        slint::private_unstable_api::re_exports::DragAction::Move
                    } else {
                        slint::private_unstable_api::re_exports::DragAction::Copy
                    });
                    a.pending_drop_side = match position {
                        Some((x, y)) => usize::try_from(ui.invoke_drop_side(x, y))
                            .ok()
                            .filter(|&side| side < 2),
                        // Compositors that prohibit pointer queries use an explicit
                        // confirmation for the active pane, never a stale position.
                        None => Some(a.app.active),
                    }
                    .or(Some(a.app.active));
                }
                if a.pending_drop_side.is_some() {
                    a.pending_drops.push(path.clone());
                    a.drop_deadline = Some(std::time::Instant::now() + Duration::from_millis(80));
                }
            }
            let handoff = a.drag.outside
                && a.drag.pressed
                && a.drag.finished.is_none()
                && a.drag.preparation.is_none()
                && matches!(
                    event,
                    WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. }
                );
            let cursor = a.drag.cursor;
            drop(a);
            if handoff {
                // The native pointer may release before the 50 ms UI timer.
                // Let Slint establish its immutable payload, then hand off while
                // this actual button gesture is still held, outside all borrows.
                if let Some(position) = cursor {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
                }
                drag::dispatch(&event_state, &ui);
                if event_state.borrow().drag.finished.is_some() {
                    return slint::winit_030::EventResult::PreventDefault;
                }
            }
        }
        slint::winit_030::EventResult::Propagate
    });
    let weak = ui.as_weak();
    let close_state = state.clone();
    ui.window().on_close_requested(move || {
        windows::with_state(&close_state, |a| {
            a.request_close();
            if let Some(ui) = weak.upgrade() {
                a.sync(&ui);
            }
        });
        slint::CloseRequestResponse::KeepWindowShown
    });
}

// Slint 1.18's winit backend tracks modifiers through key press events.
// macOS synthesized shortcuts can provide only ModifiersChanged plus the
// character key. Reconcile that state before dispatching the character, for
// both standard text widgets and our commands. Do this without borrowing the
// controller: dispatch_event can synchronously call back into it.
fn sync_modifiers(
    ui: &CommanderWindow,
    previous: &std::cell::Cell<[bool; 4]>,
    state: slint::winit_030::winit::keyboard::ModifiersState,
) {
    let (command, meta) = if cfg!(target_os = "macos") {
        (state.super_key(), state.control_key())
    } else {
        (state.control_key(), state.super_key())
    };
    let next = [command, meta, state.shift_key(), state.alt_key()];
    let old = previous.replace(next);
    for (index, key) in [
        slint::platform::Key::Control,
        slint::platform::Key::Meta,
        slint::platform::Key::Shift,
        slint::platform::Key::Alt,
    ]
    .into_iter()
    .enumerate()
    {
        if old[index] != next[index] {
            let text = key.into();
            ui.window().dispatch_event(if next[index] {
                slint::platform::WindowEvent::KeyPressed { text }
            } else {
                slint::platform::WindowEvent::KeyReleased { text }
            });
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod context_menus;
#[cfg(test)]
mod interaction_tests;
#[cfg(test)]
mod tests;

fn dispatch_native_drag(state: &Rc<RefCell<Adapter>>, ui: &CommanderWindow) {
    let paths = { state.borrow_mut().pending_native_drag.take() };
    let Some(paths) = paths else {
        return;
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let handle = state
            .borrow()
            .app
            .native_window
            .as_ref()
            .map(|window| window.0);
        let result = handle
            .ok_or_else(|| anyhow::anyhow!("Native window handle unavailable."))
            .and_then(|handle| {
                crate::native_files::drag_out(&crate::native_files::Window(handle), paths)
            });
        if let Err(error) = result {
            state.borrow_mut().app.fail(error);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    state.borrow_mut().app.native_drag(paths);
    ui.invoke_reset_native_drag();
    windows::with_state(state, |a| a.sync(ui));
}

fn location_breadcrumbs(location: &Location) -> Vec<(String, Location)> {
    match location {
        Location::Containers => vec![(tr("Containers").into_owned(), Location::Containers)],
        Location::Network { server } => {
            let mut crumbs = vec![(
                tr("Network").into_owned(),
                Location::Network { server: None },
            )];
            if server.is_some() {
                crumbs.push((location.title(), location.clone()));
            }
            crumbs
        }
        Location::Local(path) => crate::native_files::breadcrumbs(path)
            .into_iter()
            .map(|(name, path)| (name, Location::Local(path)))
            .collect(),
        Location::Archive { file, prefix } => {
            let mut crumbs = vec![(
                file.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                Location::Archive {
                    file: file.clone(),
                    prefix: PathBuf::new(),
                },
            )];
            let mut at = PathBuf::new();
            for component in prefix.components() {
                at.push(component.as_os_str());
                crumbs.push((
                    component.as_os_str().to_string_lossy().into_owned(),
                    Location::Archive {
                        file: file.clone(),
                        prefix: at.clone(),
                    },
                ));
            }
            crumbs
        }
        Location::Remote { connection, path } => {
            let mut crumbs = match crate::remote::profile(connection) {
                Some(profile) if profile.docker.is_some() => {
                    location_breadcrumbs(&Location::Containers)
                }
                Some(profile) => profile
                    .network_parent
                    .map(|id| location_breadcrumbs(&Location::Network { server: Some(id) }))
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            crumbs.push((
                crate::remote::connection_name(connection),
                Location::Remote {
                    connection: connection.clone(),
                    path: PathBuf::new(),
                },
            ));
            let mut at = PathBuf::new();
            for component in path.components() {
                at.push(component.as_os_str());
                crumbs.push((
                    component.as_os_str().to_string_lossy().into_owned(),
                    Location::Remote {
                        connection: connection.clone(),
                        path: at.clone(),
                    },
                ));
            }
            crumbs
        }
    }
}

#[cfg(test)]
mod packing_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod viewer_tests;

/// Internal entry point for the isolated native UI host; it never loads app state.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn run_native_form_helper() -> i32 {
    dialogs::native_host::run_helper()
}
