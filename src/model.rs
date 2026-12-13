use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::gio;
use gtk::gio::prelude::*;
use gtk::glib;

use crate::persist::SortMode;

const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::content-type,standard::icon,standard::is-hidden,standard::size,standard::type,time::modified,time::modified-usec,thumbnail::path,thumbnail::is-valid";
const RELOAD_DEBOUNCE_MS: u64 = 100;

type ChangeListener = (u64, Rc<dyn Fn()>);

#[derive(Clone)]
pub struct DesktopItem {
    pub file: gio::File,
    pub filename: String,
    pub name: String,
    pub sort_key: String,
    pub content_type: String,
    pub icon: gio::Icon,
    pub is_hidden: bool,
    pub is_dir: bool,
    pub size: i64,
    pub modified: i64,
    pub modified_usec: i64,
    pub thumbnail_path: Option<PathBuf>,
    pub thumbnail_valid: bool,
    pub is_image: bool,
}

pub struct DesktopModel {
    dir: PathBuf,
    items: RefCell<Vec<DesktopItem>>,
    item_index: RefCell<HashMap<String, usize>>,
    loaded: Cell<bool>,
    listeners: RefCell<Vec<ChangeListener>>,
    next_listener: Cell<u64>,
    generation: Cell<u64>,
    reload_source: RefCell<Option<glib::SourceId>>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    started: Cell<bool>,
}

pub fn desktop_dir() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Desktop)
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| glib::home_dir().join("Desktop"))
}

impl DesktopModel {
    pub fn new(dir: PathBuf) -> Rc<Self> {
        if !dir.exists() {
            match std::fs::create_dir_all(&dir) {
                Ok(()) => println!("hypr-desk: created desktop directory {}", dir.display()),
                Err(err) => eprintln!(
                    "hypr-desk: desktop directory {} does not exist and could not be created: {err}",
                    dir.display()
                ),
            }
        }
        Rc::new(Self {
            dir,
            items: RefCell::new(Vec::new()),
            item_index: RefCell::new(HashMap::new()),
            loaded: Cell::new(false),
            listeners: RefCell::new(Vec::new()),
            next_listener: Cell::new(0),
            generation: Cell::new(0),
            reload_source: RefCell::new(None),
            monitor: RefCell::new(None),
            started: Cell::new(false),
        })
    }

    pub fn start(self: &Rc<Self>) {
        if self.started.replace(true) {
            return;
        }

        let file = gio::File::for_path(&self.dir);
        match file.monitor_directory(gio::FileMonitorFlags::NONE, None::<&gio::Cancellable>) {
            Ok(monitor) => {
                let weak = Rc::downgrade(self);
                monitor.connect_changed(move |_, _, _, _| {
                    if let Some(model) = weak.upgrade() {
                        model.schedule_reload();
                    }
                });
                *self.monitor.borrow_mut() = Some(monitor);
            }
            Err(err) => eprintln!("hypr-desk: cannot watch {}: {err}", self.dir.display()),
        }

        self.reload();
    }

    pub fn reload(self: &Rc<Self>) {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.loaded.set(false);

        let model = Rc::clone(self);
        let file = gio::File::for_path(&self.dir);
        file.enumerate_children_async(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT_IDLE,
            None::<&gio::Cancellable>,
            move |result| {
                if model.generation.get() != generation {
                    return;
                }
                match result {
                    Ok(enumerator) => model.next_batch(enumerator, generation, Vec::new()),
                    Err(err) => {
                        eprintln!("hypr-desk: cannot enumerate {}: {err}", model.dir.display())
                    }
                }
            },
        );
    }

    pub fn visible_items(
        &self,
        show_hidden: bool,
        sort: SortMode,
        descending: bool,
    ) -> Vec<DesktopItem> {
        let mut items: Vec<DesktopItem> = self
            .items
            .borrow()
            .iter()
            .filter(|item| show_hidden || !item.is_hidden)
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            let order = match sort {
                SortMode::Name => a
                    .sort_key
                    .cmp(&b.sort_key)
                    .then_with(|| a.filename.cmp(&b.filename)),
                SortMode::Kind => (a.is_dir, &a.content_type, &a.sort_key, &a.filename).cmp(&(
                    b.is_dir,
                    &b.content_type,
                    &b.sort_key,
                    &b.filename,
                )),
                SortMode::Modified => (a.modified, a.modified_usec)
                    .cmp(&(b.modified, b.modified_usec))
                    .then_with(|| a.sort_key.cmp(&b.sort_key))
                    .then_with(|| a.filename.cmp(&b.filename)),
                SortMode::Size => a
                    .size
                    .cmp(&b.size)
                    .then_with(|| a.sort_key.cmp(&b.sort_key))
                    .then_with(|| a.filename.cmp(&b.filename)),
            };
            if descending { order.reverse() } else { order }
        });
        items
    }

    pub fn filenames(&self) -> Vec<String> {
        self.items
            .borrow()
            .iter()
            .map(|item| item.filename.clone())
            .collect()
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.get()
    }

    pub fn contains(&self, filename: &str) -> bool {
        self.item_index.borrow().contains_key(filename)
    }

    pub fn item(&self, filename: &str) -> Option<DesktopItem> {
        let index = *self.item_index.borrow().get(filename)?;
        self.items.borrow().get(index).cloned()
    }

    pub fn items_by_filenames(&self, filenames: &[String]) -> Vec<DesktopItem> {
        let index = self.item_index.borrow();
        let items = self.items.borrow();
        filenames
            .iter()
            .filter_map(|filename| {
                index
                    .get(filename)
                    .and_then(|index| items.get(*index))
                    .cloned()
            })
            .collect()
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn connect_changed(&self, callback: impl Fn() + 'static) -> u64 {
        let id = self.next_listener.get().wrapping_add(1);
        self.next_listener.set(id);
        self.listeners.borrow_mut().push((id, Rc::new(callback)));
        id
    }

    pub fn disconnect_changed(&self, id: u64) {
        self.listeners
            .borrow_mut()
            .retain(|(listener, _)| *listener != id);
    }

    fn schedule_reload(self: &Rc<Self>) {
        if self.reload_source.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id =
            glib::timeout_add_local_once(Duration::from_millis(RELOAD_DEBOUNCE_MS), move || {
                if let Some(model) = weak.upgrade() {
                    *model.reload_source.borrow_mut() = None;
                    model.reload();
                }
            });
        *self.reload_source.borrow_mut() = Some(id);
    }

    fn next_batch(
        self: &Rc<Self>,
        enumerator: gio::FileEnumerator,
        generation: u64,
        mut items: Vec<DesktopItem>,
    ) {
        if self.generation.get() != generation {
            return;
        }

        let model = Rc::clone(self);
        let next = enumerator.clone();
        next.next_files_async(
            64,
            glib::Priority::DEFAULT_IDLE,
            None::<&gio::Cancellable>,
            move |result| {
                if model.generation.get() != generation {
                    return;
                }
                match result {
                    Ok(files) if files.is_empty() => {
                        enumerator.close_async(
                            glib::Priority::DEFAULT,
                            None::<&gio::Cancellable>,
                            |_| {},
                        );
                        model.finish(generation, items);
                    }
                    Ok(files) => {
                        for info in files {
                            if let Some(item) = item_from_info(&model.dir, &info) {
                                items.push(item);
                            }
                        }
                        model.next_batch(enumerator, generation, items);
                    }
                    Err(err) => eprintln!("hypr-desk: cannot read directory batch: {err}"),
                }
            },
        );
    }

    fn finish(self: &Rc<Self>, generation: u64, items: Vec<DesktopItem>) {
        if self.generation.get() != generation {
            return;
        }
        let count = items.len();
        if count > 500 {
            eprintln!("hypr-desk: warning: {count} items in Desktop");
        }
        println!(
            "hypr-desk: enumerated {count} entries from {}",
            self.dir.display()
        );
        let item_index = items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.filename.clone(), index))
            .collect();
        *self.items.borrow_mut() = items;
        *self.item_index.borrow_mut() = item_index;
        self.loaded.set(true);
        self.notify();
    }

    fn notify(&self) {
        let listeners: Vec<Rc<dyn Fn()>> = self
            .listeners
            .borrow()
            .iter()
            .map(|(_, callback)| Rc::clone(callback))
            .collect();
        for listener in listeners {
            listener();
        }
    }
}

fn item_from_info(dir: &std::path::Path, info: &gio::FileInfo) -> Option<DesktopItem> {
    let name = info.name();
    let Some(filename) = name.to_str().map(str::to_owned) else {
        eprintln!(
            "hypr-desk: skipping non-UTF-8 filename in {}",
            dir.display()
        );
        return None;
    };
    let display_name = info.display_name().to_string();
    let content_type = info
        .content_type()
        .map(|content_type| content_type.to_string())
        .unwrap_or_default();
    let is_dir = info.file_type() == gio::FileType::Directory;
    let size = info.size();
    let modified = info
        .modification_date_time()
        .map(|date_time| date_time.to_unix())
        .unwrap_or(0);
    let modified_usec = info.attribute_uint32("time::modified-usec") as i64;
    let file = gio::File::for_path(dir.join(&name));
    let thumbnail_path = info.attribute_file_path("thumbnail::path");
    let thumbnail_valid = info.boolean("thumbnail::is-valid");
    let is_image = content_type.starts_with("image/");

    let mut label = display_name;
    let mut icon = info.icon();

    if is_dir {
        icon = Some(gio::ThemedIcon::new("folder").upcast());
    } else if content_type == "application/x-desktop"
        && let Some(path) = file.path()
        && let Some(app) = gio_unix::DesktopAppInfo::from_filename(path)
    {
        let app_name = app.display_name().to_string();
        if !app_name.is_empty() {
            label = app_name;
        }
        if let Some(app_icon) = app.icon() {
            icon = Some(app_icon);
        }
    }

    let icon = icon.unwrap_or_else(|| gio::ThemedIcon::new("text-x-generic").upcast());

    Some(DesktopItem {
        file,
        filename,
        sort_key: label.to_lowercase(),
        name: label,
        content_type,
        icon,
        is_hidden: info.is_hidden(),
        is_dir,
        size,
        modified,
        modified_usec,
        thumbnail_path,
        thumbnail_valid,
        is_image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_item(filename: &str) -> DesktopItem {
        DesktopItem {
            file: gio::File::for_path(format!("/tmp/{filename}")),
            filename: filename.to_string(),
            name: filename.to_string(),
            sort_key: filename.to_string(),
            content_type: "text/plain".to_string(),
            icon: gio::ThemedIcon::new("text-x-generic").upcast(),
            is_hidden: false,
            is_dir: false,
            size: 0,
            modified: 0,
            modified_usec: 0,
            thumbnail_path: None,
            thumbnail_valid: false,
            is_image: false,
        }
    }

    #[test]
    fn sort_direction_reverses_modified_and_size() {
        let dir = std::env::temp_dir().join(format!("hypr-desk-model-sort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let model = DesktopModel::new(dir.clone());
        let mut older = test_item("older.txt");
        older.modified = 1;
        older.modified_usec = 0;
        older.size = 10;
        let mut newer = test_item("newer.txt");
        newer.modified = 2;
        newer.modified_usec = 0;
        newer.size = 20;
        model.finish(0, vec![older, newer]);

        let names = |items: Vec<DesktopItem>| {
            items
                .iter()
                .map(|item| item.filename.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(model.visible_items(false, SortMode::Modified, false)),
            vec!["older.txt", "newer.txt"]
        );
        assert_eq!(
            names(model.visible_items(false, SortMode::Modified, true)),
            vec!["newer.txt", "older.txt"]
        );
        assert_eq!(
            names(model.visible_items(false, SortMode::Size, false)),
            vec!["older.txt", "newer.txt"]
        );
        assert_eq!(
            names(model.visible_items(false, SortMode::Size, true)),
            vec!["newer.txt", "older.txt"]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn item_index_tracks_the_finished_snapshot() {
        let dir = std::env::temp_dir().join(format!("hypr-desk-model-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let model = DesktopModel::new(dir.clone());
        model.finish(0, vec![test_item("a.txt"), test_item("b.txt")]);

        assert!(model.contains("a.txt"));
        assert!(!model.contains("missing.txt"));
        assert_eq!(model.item("b.txt").unwrap().filename, "b.txt");
        let found = model.items_by_filenames(&["b.txt".to_string(), "a.txt".to_string()]);
        assert_eq!(
            found
                .iter()
                .map(|item| item.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["b.txt", "a.txt"]
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
