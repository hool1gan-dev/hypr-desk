use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gtk::glib;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DEFAULT_ICON_SIZE: i32 = 64;
pub const MIN_ICON_SIZE: i32 = 32;
pub const MAX_ICON_SIZE: i32 = 160;
pub const DEFAULT_LABEL_FONT_SIZE: i32 = 12;
pub const MIN_LABEL_FONT_SIZE: i32 = 8;
pub const MAX_LABEL_FONT_SIZE: i32 = 24;
pub const DEFAULT_GRID_PADDING: i32 = 16;
pub const MIN_GRID_PADDING: i32 = 0;
pub const MAX_GRID_PADDING: i32 = 64;
pub const DEFAULT_MENU_TRANSPARENCY: i32 = 50;
pub const MIN_MENU_TRANSPARENCY: i32 = 0;
pub const MAX_MENU_TRANSPARENCY: i32 = 90;
pub const DEFAULT_PREVIEW_DIM: i32 = 58;
pub const MIN_PREVIEW_DIM: i32 = 0;
pub const MAX_PREVIEW_DIM: i32 = 100;
pub const DEFAULT_PREVIEW_MAX_WIDTH: i32 = 1100;
pub const MIN_PREVIEW_MAX_WIDTH: i32 = 520;
pub const MAX_PREVIEW_MAX_WIDTH: i32 = 4096;
pub const DEFAULT_PREVIEW_MAX_HEIGHT: i32 = 820;
pub const MIN_PREVIEW_MAX_HEIGHT: i32 = 360;
pub const MAX_PREVIEW_MAX_HEIGHT: i32 = 4096;
pub const DEFAULT_MENU_BORDER_OPACITY: i32 = 100;
pub const MIN_MENU_BORDER_OPACITY: i32 = 0;
pub const MAX_MENU_BORDER_OPACITY: i32 = 100;
pub const DEFAULT_MENU_BORDER_WIDTH: i32 = 1;
pub const MIN_MENU_BORDER_WIDTH: i32 = 0;
pub const MAX_MENU_BORDER_WIDTH: i32 = 4;
pub const DEFAULT_SELECTION_PADDING: i32 = 8;
pub const MIN_SELECTION_PADDING: i32 = 0;
pub const MAX_SELECTION_PADDING: i32 = 24;
pub const DEFAULT_NAME_MAX_CHARS: i32 = 24;
pub const MAX_NAME_MAX_CHARS: i32 = 64;
pub const DEFAULT_LABEL_MIN_ICON_SIZE: i32 = 48;
pub const MAX_LABEL_MIN_ICON_SIZE: i32 = 160;

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_LAYOUT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_BACKUPS: usize = 3;
const CONFIG_MODE: u32 = 0o600;
const LAYOUT_MODE: u32 = 0o600;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortMode {
    #[default]
    Name,
    Kind,
    Modified,
    Size,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    #[default]
    Auto,
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NameEllipsis {
    #[default]
    End,
    Middle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CleanupAlignment {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Monitors {
    #[default]
    Primary,
    All,
    List(Vec<String>),
}

impl Serialize for Monitors {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Primary => serializer.serialize_str("primary"),
            Self::All => serializer.serialize_str("all"),
            Self::List(list) => list.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            One(String),
            Many(Vec<String>),
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::One(value) if value.eq_ignore_ascii_case("primary") => Self::Primary,
            Repr::One(value) if value.eq_ignore_ascii_case("all") => Self::All,
            Repr::One(value) => Self::List(vec![value]),
            Repr::Many(values) if values.is_empty() => Self::Primary,
            Repr::Many(values) => Self::List(values),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_icon_size")]
    pub icon_size: i32,
    #[serde(default = "default_label_font_size")]
    pub label_font_size: i32,
    #[serde(default)]
    pub show_hidden: bool,
    #[serde(default)]
    pub sort: SortMode,
    #[serde(default)]
    pub sort_direction: SortDirection,
    #[serde(default = "default_auto_cleanup")]
    pub auto_cleanup: bool,
    #[serde(default)]
    pub monitors: Monitors,
    #[serde(default = "default_grid_padding")]
    pub grid_padding: i32,
    #[serde(default = "default_menu_transparency")]
    pub menu_transparency: i32,
    #[serde(default = "default_preview_dim")]
    pub preview_dim: i32,
    #[serde(default = "default_preview_max_width")]
    pub preview_max_width: i32,
    #[serde(default = "default_preview_max_height")]
    pub preview_max_height: i32,
    #[serde(default = "default_menu_border_opacity")]
    pub menu_border_opacity: i32,
    #[serde(default = "default_menu_border_width")]
    pub menu_border_width: i32,
    #[serde(default = "default_selection_padding")]
    pub selection_padding: i32,
    #[serde(default = "default_name_max_chars")]
    pub name_max_chars: i32,
    #[serde(default)]
    pub name_ellipsis: NameEllipsis,
    #[serde(default)]
    pub cleanup_alignment: CleanupAlignment,
    #[serde(default = "default_label_min_icon_size")]
    pub label_min_icon_size: i32,
    #[serde(default)]
    pub hide_labels: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            icon_size: DEFAULT_ICON_SIZE,
            label_font_size: DEFAULT_LABEL_FONT_SIZE,
            show_hidden: false,
            sort: SortMode::Name,
            sort_direction: SortDirection::Auto,
            auto_cleanup: true,
            monitors: Monitors::Primary,
            grid_padding: DEFAULT_GRID_PADDING,
            menu_transparency: DEFAULT_MENU_TRANSPARENCY,
            preview_dim: DEFAULT_PREVIEW_DIM,
            preview_max_width: DEFAULT_PREVIEW_MAX_WIDTH,
            preview_max_height: DEFAULT_PREVIEW_MAX_HEIGHT,
            menu_border_opacity: DEFAULT_MENU_BORDER_OPACITY,
            menu_border_width: DEFAULT_MENU_BORDER_WIDTH,
            selection_padding: DEFAULT_SELECTION_PADDING,
            name_max_chars: DEFAULT_NAME_MAX_CHARS,
            name_ellipsis: NameEllipsis::End,
            cleanup_alignment: CleanupAlignment::Top,
            label_min_icon_size: DEFAULT_LABEL_MIN_ICON_SIZE,
            hide_labels: false,
        }
    }
}

impl Config {
    pub fn normalize(&mut self) {
        self.icon_size = Settings::clamp_icon_size(self.icon_size);
        self.label_font_size = self
            .label_font_size
            .clamp(MIN_LABEL_FONT_SIZE, MAX_LABEL_FONT_SIZE);
        self.grid_padding = self.grid_padding.clamp(MIN_GRID_PADDING, MAX_GRID_PADDING);
        self.menu_transparency = self
            .menu_transparency
            .clamp(MIN_MENU_TRANSPARENCY, MAX_MENU_TRANSPARENCY);
        self.preview_dim = self.preview_dim.clamp(MIN_PREVIEW_DIM, MAX_PREVIEW_DIM);
        self.preview_max_width = self
            .preview_max_width
            .clamp(MIN_PREVIEW_MAX_WIDTH, MAX_PREVIEW_MAX_WIDTH);
        self.preview_max_height = self
            .preview_max_height
            .clamp(MIN_PREVIEW_MAX_HEIGHT, MAX_PREVIEW_MAX_HEIGHT);
        self.menu_border_opacity = self
            .menu_border_opacity
            .clamp(MIN_MENU_BORDER_OPACITY, MAX_MENU_BORDER_OPACITY);
        self.menu_border_width = self
            .menu_border_width
            .clamp(MIN_MENU_BORDER_WIDTH, MAX_MENU_BORDER_WIDTH);
        self.selection_padding = self
            .selection_padding
            .clamp(MIN_SELECTION_PADDING, MAX_SELECTION_PADDING);
        self.name_max_chars = self.name_max_chars.clamp(0, MAX_NAME_MAX_CHARS);
        self.label_min_icon_size = self.label_min_icon_size.clamp(0, MAX_LABEL_MIN_ICON_SIZE);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Layout {
    /// monitor connector -> file name -> [column, row]
    #[serde(default)]
    positions: HashMap<String, HashMap<String, [i32; 2]>>,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub icon_size: i32,
    pub label_font_size: i32,
    pub show_hidden: bool,
    pub sort: SortMode,
    pub sort_direction: SortDirection,
    pub auto_cleanup: bool,
    pub monitors: Monitors,
    pub grid_padding: i32,
    pub menu_transparency: i32,
    pub preview_dim: i32,
    pub preview_max_width: i32,
    pub preview_max_height: i32,
    pub menu_border_opacity: i32,
    pub menu_border_width: i32,
    pub selection_padding: i32,
    pub name_max_chars: i32,
    pub name_ellipsis: NameEllipsis,
    pub cleanup_alignment: CleanupAlignment,
    pub label_min_icon_size: i32,
    pub hide_labels: bool,
    pub positions: HashMap<String, HashMap<String, [i32; 2]>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_parts(Config::default(), Layout::default())
    }
}

impl Settings {
    fn from_parts(config: Config, layout: Layout) -> Self {
        Self {
            icon_size: config.icon_size,
            label_font_size: config.label_font_size,
            show_hidden: config.show_hidden,
            sort: config.sort,
            sort_direction: config.sort_direction,
            auto_cleanup: config.auto_cleanup,
            monitors: config.monitors,
            grid_padding: config.grid_padding,
            menu_transparency: config.menu_transparency,
            preview_dim: config.preview_dim,
            preview_max_width: config.preview_max_width,
            preview_max_height: config.preview_max_height,
            menu_border_opacity: config.menu_border_opacity,
            menu_border_width: config.menu_border_width,
            selection_padding: config.selection_padding,
            name_max_chars: config.name_max_chars,
            name_ellipsis: config.name_ellipsis,
            cleanup_alignment: config.cleanup_alignment,
            label_min_icon_size: config.label_min_icon_size,
            hide_labels: config.hide_labels,
            positions: layout.positions,
        }
    }

    pub fn config(&self) -> Config {
        Config {
            icon_size: self.icon_size,
            label_font_size: self.label_font_size,
            show_hidden: self.show_hidden,
            sort: self.sort,
            sort_direction: self.sort_direction,
            auto_cleanup: self.auto_cleanup,
            monitors: self.monitors.clone(),
            grid_padding: self.grid_padding,
            menu_transparency: self.menu_transparency,
            preview_dim: self.preview_dim,
            preview_max_width: self.preview_max_width,
            preview_max_height: self.preview_max_height,
            menu_border_opacity: self.menu_border_opacity,
            menu_border_width: self.menu_border_width,
            selection_padding: self.selection_padding,
            name_max_chars: self.name_max_chars,
            name_ellipsis: self.name_ellipsis,
            cleanup_alignment: self.cleanup_alignment,
            label_min_icon_size: self.label_min_icon_size,
            hide_labels: self.hide_labels,
        }
    }

    pub fn clamp_icon_size(size: i32) -> i32 {
        size.clamp(MIN_ICON_SIZE, MAX_ICON_SIZE)
    }

    pub fn sort_descending(&self) -> bool {
        match self.sort_direction {
            SortDirection::Ascending => false,
            SortDirection::Descending => true,
            SortDirection::Auto => matches!(self.sort, SortMode::Modified | SortMode::Size),
        }
    }
}

fn default_menu_transparency() -> i32 {
    DEFAULT_MENU_TRANSPARENCY
}

fn default_auto_cleanup() -> bool {
    true
}

fn default_preview_dim() -> i32 {
    DEFAULT_PREVIEW_DIM
}

fn default_preview_max_width() -> i32 {
    DEFAULT_PREVIEW_MAX_WIDTH
}

fn default_preview_max_height() -> i32 {
    DEFAULT_PREVIEW_MAX_HEIGHT
}

fn default_menu_border_opacity() -> i32 {
    DEFAULT_MENU_BORDER_OPACITY
}

fn default_menu_border_width() -> i32 {
    DEFAULT_MENU_BORDER_WIDTH
}

fn default_selection_padding() -> i32 {
    DEFAULT_SELECTION_PADDING
}

fn default_name_max_chars() -> i32 {
    DEFAULT_NAME_MAX_CHARS
}

fn default_label_min_icon_size() -> i32 {
    DEFAULT_LABEL_MIN_ICON_SIZE
}

fn default_icon_size() -> i32 {
    DEFAULT_ICON_SIZE
}

fn default_label_font_size() -> i32 {
    DEFAULT_LABEL_FONT_SIZE
}

fn default_grid_padding() -> i32 {
    DEFAULT_GRID_PADDING
}

#[derive(Deserialize)]
struct LegacySettings {
    #[serde(default = "default_icon_size")]
    icon_size: i32,
    #[serde(default)]
    show_hidden: bool,
    #[serde(default)]
    sort: SortMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileState {
    Missing,
    Loaded,
    Unreadable,
}

type ErrorSink = Rc<RefCell<Option<Rc<dyn Fn(String)>>>>;

pub struct Persistence {
    config_path: PathBuf,
    layout_path: PathBuf,
    pending_config: Rc<RefCell<Option<glib::SourceId>>>,
    pending_layout: Rc<RefCell<Option<glib::SourceId>>>,
    last_config: Rc<RefCell<Option<Config>>>,
    last_layout: Rc<RefCell<Option<Layout>>>,
    config_revision: Rc<Cell<u64>>,
    layout_revision: Rc<Cell<u64>>,
    config_state: Rc<Cell<FileState>>,
    layout_state: Rc<Cell<FileState>>,
    error_sink: ErrorSink,
}

impl Persistence {
    pub fn new() -> (Rc<Self>, Settings) {
        Self::from_dir(glib::user_config_dir().join("hypr-desk"))
    }

    fn from_dir(dir: PathBuf) -> (Rc<Self>, Settings) {
        let config_path = dir.join("config.toml");
        let layout_path = dir.join("layout.json");

        let (mut config, config_state) = load_config(&config_path);
        let config_missing = config_state == FileState::Missing;
        let (mut layout, layout_state) = load_layout(&layout_path);
        if config_missing && let Some(legacy) = load_legacy_settings(&layout_path) {
            config.icon_size = legacy.icon_size;
            config.show_hidden = legacy.show_hidden;
            config.sort = legacy.sort;
        }
        if layout_state == FileState::Missing
            && layout.positions.is_empty()
            && let Some(legacy_layout) = load_legacy_layout(&layout_path)
        {
            layout = legacy_layout;
        }
        config.normalize();

        let last_config = if config_state == FileState::Loaded {
            Some(config.clone())
        } else {
            None
        };
        let last_layout = if layout_state == FileState::Unreadable {
            None
        } else {
            // Treat a missing/empty layout as already at its default so an
            // unchanged shutdown does not create an empty layout file.
            Some(layout.clone())
        };

        let persistence = Rc::new(Self {
            config_path,
            layout_path,
            pending_config: Rc::new(RefCell::new(None)),
            pending_layout: Rc::new(RefCell::new(None)),
            last_config: Rc::new(RefCell::new(last_config)),
            last_layout: Rc::new(RefCell::new(last_layout)),
            config_revision: Rc::new(Cell::new(0)),
            layout_revision: Rc::new(Cell::new(0)),
            config_state: Rc::new(Cell::new(config_state)),
            layout_state: Rc::new(Cell::new(layout_state)),
            error_sink: Rc::new(RefCell::new(None)),
        });

        if config_missing {
            // A missing config is initialized with defaults; an unreadable one
            // is deliberately left alone.
            if let Err(err) = write_config_file(
                &persistence.config_path,
                &config,
                &persistence.last_config,
                &persistence.config_state,
            ) {
                persistence.report_error(format!("could not write default config: {err}"));
            }
        }

        (persistence, Settings::from_parts(config, layout))
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn set_error_sink(&self, sink: Rc<dyn Fn(String)>) {
        *self.error_sink.borrow_mut() = Some(sink);
    }

    pub fn reload_config(&self) -> Option<Config> {
        let data = match read_limited_regular(&self.config_path, MAX_CONFIG_BYTES) {
            Ok(Some(data)) => data,
            Ok(None) => {
                self.config_state.set(FileState::Missing);
                return None;
            }
            Err(err) => {
                self.config_state.set(FileState::Unreadable);
                self.report_error(format!("cannot read {}: {err}", self.config_path.display()));
                return None;
            }
        };
        let data = match String::from_utf8(data) {
            Ok(data) => data,
            Err(err) => {
                self.config_state.set(FileState::Unreadable);
                self.report_error(format!(
                    "cannot read {} as UTF-8: {err}",
                    self.config_path.display()
                ));
                return None;
            }
        };
        match toml::from_str::<Config>(&data) {
            Ok(mut config) => {
                config.normalize();
                if let Some(id) = self.pending_config.borrow_mut().take() {
                    id.remove();
                }
                self.config_revision
                    .set(self.config_revision.get().wrapping_add(1));
                *self.last_config.borrow_mut() = Some(config.clone());
                self.config_state.set(FileState::Loaded);
                Some(config)
            }
            Err(err) => {
                self.report_error(format!("invalid {}: {err}", self.config_path.display()));
                None
            }
        }
    }

    pub fn save_config_debounced(&self, config: &Config) {
        if self.config_state.get() == FileState::Unreadable {
            self.report_error(format!(
                "config is unreadable; not saving {}",
                self.config_path.display()
            ));
            return;
        }
        if self.last_config.borrow().as_ref() == Some(config) {
            if let Some(id) = self.pending_config.borrow_mut().take() {
                id.remove();
            }
            return;
        }
        if let Some(id) = self.pending_config.borrow_mut().take() {
            id.remove();
        }

        let config = config.clone();
        let path = self.config_path.clone();
        let pending = Rc::clone(&self.pending_config);
        let last_config = Rc::clone(&self.last_config);
        let state = Rc::clone(&self.config_state);
        let revision = Rc::clone(&self.config_revision);
        let expected_revision = revision.get();
        let sink = Rc::clone(&self.error_sink);
        let id = glib::timeout_add_local_once(Duration::from_millis(500), move || {
            *pending.borrow_mut() = None;
            if revision.get() != expected_revision {
                return;
            }
            if let Err(err) = write_config_file(&path, &config, &last_config, &state) {
                report_to(&sink, format!("failed to save config: {err}"));
            }
        });
        *self.pending_config.borrow_mut() = Some(id);
    }

    pub fn save_layout_debounced(&self, positions: &HashMap<String, HashMap<String, [i32; 2]>>) {
        if self.layout_state.get() == FileState::Unreadable {
            self.report_error(format!(
                "layout is unreadable; not saving {}",
                self.layout_path.display()
            ));
            return;
        }
        let layout = Layout {
            positions: positions.clone(),
        };
        if self.last_layout.borrow().as_ref() == Some(&layout) {
            if let Some(id) = self.pending_layout.borrow_mut().take() {
                id.remove();
            }
            return;
        }
        if let Some(id) = self.pending_layout.borrow_mut().take() {
            id.remove();
        }

        let path = self.layout_path.clone();
        let pending = Rc::clone(&self.pending_layout);
        let last_layout = Rc::clone(&self.last_layout);
        let state = Rc::clone(&self.layout_state);
        let revision = Rc::clone(&self.layout_revision);
        let expected_revision = revision.get();
        let sink = Rc::clone(&self.error_sink);
        let id = glib::timeout_add_local_once(Duration::from_millis(500), move || {
            *pending.borrow_mut() = None;
            if revision.get() != expected_revision {
                return;
            }
            if let Err(err) = write_layout_file(&path, &layout, &last_layout, &state) {
                report_to(&sink, format!("failed to save layout: {err}"));
            }
        });
        *self.pending_layout.borrow_mut() = Some(id);
    }

    pub fn flush(&self, settings: &Settings) {
        if let Some(id) = self.pending_config.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.pending_layout.borrow_mut().take() {
            id.remove();
        }

        let config = settings.config();
        if let Err(err) = write_config_file(
            &self.config_path,
            &config,
            &self.last_config,
            &self.config_state,
        ) {
            self.report_error(format!("failed to save config: {err}"));
        }

        let layout = Layout {
            positions: settings.positions.clone(),
        };
        if let Err(err) = write_layout_file(
            &self.layout_path,
            &layout,
            &self.last_layout,
            &self.layout_state,
        ) {
            self.report_error(format!("failed to save layout: {err}"));
        }
    }

    fn report_error(&self, message: String) {
        report_to(&self.error_sink, message);
    }
}

fn report_to(sink: &ErrorSink, message: String) {
    eprintln!("hypr-desk: {message}");
    if let Some(sink) = sink.borrow().as_ref() {
        sink(message);
    }
}

fn write_config_file(
    path: &Path,
    config: &Config,
    last_config: &Rc<RefCell<Option<Config>>>,
    state: &Rc<Cell<FileState>>,
) -> std::io::Result<()> {
    if state.get() == FileState::Unreadable {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "config is unreadable",
        ));
    }
    if last_config.borrow().as_ref() == Some(config) {
        return Ok(());
    }
    let data = toml::to_string_pretty(config)
        .map_err(|err| std::io::Error::other(format!("encode config: {err}")))?;
    write_atomic(path, data.as_bytes(), CONFIG_MODE)?;
    *last_config.borrow_mut() = Some(config.clone());
    state.set(FileState::Loaded);
    Ok(())
}

fn write_layout_file(
    path: &Path,
    layout: &Layout,
    last_layout: &Rc<RefCell<Option<Layout>>>,
    state: &Rc<Cell<FileState>>,
) -> std::io::Result<()> {
    if state.get() == FileState::Unreadable {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "layout is unreadable",
        ));
    }
    if last_layout.borrow().as_ref() == Some(layout) {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(layout)
        .map_err(|err| std::io::Error::other(format!("encode layout: {err}")))?;
    write_atomic(path, &json, LAYOUT_MODE)?;
    *last_layout.borrow_mut() = Some(layout.clone());
    state.set(FileState::Loaded);
    Ok(())
}

fn load_config(path: &Path) -> (Config, FileState) {
    let data = match read_limited_regular(path, MAX_CONFIG_BYTES) {
        Ok(Some(data)) => data,
        Ok(None) => return (Config::default(), FileState::Missing),
        Err(err) => {
            eprintln!("hypr-desk: cannot read {}: {err}", path.display());
            return (Config::default(), FileState::Unreadable);
        }
    };
    let data = match String::from_utf8(data) {
        Ok(data) => data,
        Err(err) => {
            eprintln!("hypr-desk: cannot read {} as UTF-8: {err}", path.display());
            return (Config::default(), FileState::Unreadable);
        }
    };
    match toml::from_str::<Config>(&data) {
        Ok(config) => (config, FileState::Loaded),
        Err(err) => {
            eprintln!("hypr-desk: invalid {}: {err}", path.display());
            match backup_bad_file(path) {
                Ok(backup) => {
                    eprintln!("hypr-desk: moved invalid config to {}", backup.display());
                    (Config::default(), FileState::Missing)
                }
                Err(backup_err) => {
                    eprintln!(
                        "hypr-desk: could not back up invalid config {}: {backup_err}",
                        path.display()
                    );
                    (Config::default(), FileState::Unreadable)
                }
            }
        }
    }
}

fn load_layout(path: &Path) -> (Layout, FileState) {
    let data = match read_limited_regular(path, MAX_LAYOUT_BYTES) {
        Ok(Some(data)) => data,
        Ok(None) => return (Layout::default(), FileState::Missing),
        Err(err) => {
            eprintln!("hypr-desk: cannot read {}: {err}", path.display());
            return (Layout::default(), FileState::Unreadable);
        }
    };
    match serde_json::from_slice::<Layout>(&data) {
        Ok(layout) => (layout, FileState::Loaded),
        Err(err) => {
            eprintln!("hypr-desk: invalid {}: {err}", path.display());
            match backup_bad_file(path) {
                Ok(backup) => {
                    eprintln!("hypr-desk: moved invalid layout to {}", backup.display());
                    (Layout::default(), FileState::Missing)
                }
                Err(backup_err) => {
                    eprintln!(
                        "hypr-desk: could not back up invalid layout {}: {backup_err}",
                        path.display()
                    );
                    (Layout::default(), FileState::Unreadable)
                }
            }
        }
    }
}

fn load_legacy_settings(path: &Path) -> Option<LegacySettings> {
    let data = read_limited_regular(path, MAX_LAYOUT_BYTES).ok()??;
    let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
    serde_json::from_value(value).ok()
}

fn load_legacy_layout(path: &Path) -> Option<Layout> {
    let data = read_limited_regular(path, MAX_LAYOUT_BYTES).ok()??;
    let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
    let positions = value.get("positions")?.clone();
    serde_json::from_value(positions)
        .ok()
        .map(|positions| Layout { positions })
}

fn backup_bad_file(path: &Path) -> std::io::Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let backup = parent.join(format!("{name}.bad-{nanos}"));
    std::fs::rename(path, &backup)?;
    prune_backups(parent, &name);
    Ok(backup)
}

fn prune_backups(parent: &Path, name: &str) {
    let prefix = format!("{name}.bad-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    backups.sort();
    while backups.len() > MAX_BACKUPS {
        let oldest = backups.remove(0);
        let _ = std::fs::remove_file(oldest);
    }
}

/// Read a regular file through a single descriptor with a hard byte limit.
/// `O_NONBLOCK` prevents a FIFO from blocking the GTK main thread.
pub(crate) fn read_limited_regular(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut data = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} byte limit"),
        ));
    }
    Ok(Some(data))
}

pub(crate) fn write_atomic(path: &Path, data: &[u8], default_mode: u32) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let mode = std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o777)
        .unwrap_or(default_mode);
    let filename = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = OsString::from(".");
    temp_name.push(filename);
    temp_name.push(format!(".tmp-{}-{counter}-{nanos}", std::process::id()));
    let temp = parent.join(temp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hypr-desk-persist-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn preview_dim_defaults_and_clamps() {
        let config: Config = toml::from_str("icon_size = 48").unwrap();
        assert_eq!(config.preview_dim, DEFAULT_PREVIEW_DIM);
        assert_eq!(config.preview_max_width, DEFAULT_PREVIEW_MAX_WIDTH);
        assert_eq!(config.preview_max_height, DEFAULT_PREVIEW_MAX_HEIGHT);
        assert_eq!(config.sort_direction, SortDirection::Auto);
        assert!(config.auto_cleanup);

        let mut config = Config {
            preview_dim: MAX_PREVIEW_DIM + 1,
            preview_max_width: MAX_PREVIEW_MAX_WIDTH + 1,
            preview_max_height: MIN_PREVIEW_MAX_HEIGHT - 1,
            ..Config::default()
        };
        config.normalize();
        assert_eq!(config.preview_dim, MAX_PREVIEW_DIM);
        assert_eq!(config.preview_max_width, MAX_PREVIEW_MAX_WIDTH);
        assert_eq!(config.preview_max_height, MIN_PREVIEW_MAX_HEIGHT);

        config.preview_dim = MIN_PREVIEW_DIM - 1;
        config.preview_max_width = MIN_PREVIEW_MAX_WIDTH - 1;
        config.preview_max_height = MAX_PREVIEW_MAX_HEIGHT + 1;
        config.normalize();
        assert_eq!(config.preview_dim, MIN_PREVIEW_DIM);
        assert_eq!(config.preview_max_width, MIN_PREVIEW_MAX_WIDTH);
        assert_eq!(config.preview_max_height, MAX_PREVIEW_MAX_HEIGHT);
    }

    #[test]
    fn unchanged_config_is_not_rewritten() {
        let dir = temp_dir("config-comments");
        let config_path = dir.join("config.toml");
        let original = "# keep this comment\nicon-size = 48\n";
        std::fs::write(&config_path, original).unwrap();
        let (persistence, settings) = Persistence::from_dir(dir.clone());
        persistence.flush(&settings);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_layout_is_not_overwritten() {
        let dir = temp_dir("layout-unreadable");
        let layout_path = dir.join("layout.json");
        let original = br#"{"positions":{"eDP-1":{"a.txt":[1,2]}}}"#;
        std::fs::write(&layout_path, original).unwrap();
        let mut permissions = std::fs::metadata(&layout_path).unwrap().permissions();
        permissions.set_mode(0o000);
        std::fs::set_permissions(&layout_path, permissions).unwrap();

        let (persistence, mut settings) = Persistence::from_dir(dir.clone());
        settings
            .positions
            .entry("eDP-1".into())
            .or_default()
            .insert("b.txt".into(), [3, 4]);
        persistence.flush(&settings);

        let mut permissions = std::fs::metadata(&layout_path).unwrap().permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(&layout_path, permissions).unwrap();
        assert_eq!(std::fs::read(&layout_path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_writes_are_private_and_leave_no_temp_files() {
        let dir = temp_dir("atomic");
        let path = dir.join("config.toml");
        write_atomic(&path, b"first", CONFIG_MODE).unwrap();
        write_atomic(&path, b"second", CONFIG_MODE).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            CONFIG_MODE
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fifo_is_rejected_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = temp_dir("fifo");
        let fifo = dir.join("fifo");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(result, 0);
        assert!(read_limited_regular(&fifo, 1024).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transient_geometry_is_not_written_by_shutdown() {
        let dir = temp_dir("empty-layout");
        let (persistence, settings) = Persistence::from_dir(dir.clone());
        persistence.flush(&settings);
        assert!(!dir.join("layout.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
