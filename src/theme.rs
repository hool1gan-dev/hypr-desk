use std::cell::{Cell, RefCell};
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

/// Noctalia expands the `{{ colors.* }}` placeholders and writes `theme.css`.
const TEMPLATE: &str = include_str!("../noctalia/hypr-desk.css");

pub fn icon_theme_cache_path() -> Option<PathBuf> {
    let display = gdk::Display::default()?;
    let theme = gtk::IconTheme::for_display(&display);
    let name = theme.theme_name();
    for root in theme.search_path() {
        let path = root.join(name.as_str()).join("icon-theme.cache");
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

pub fn ensure_icon_theme() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let theme = gtk::IconTheme::for_display(&display);
    if theme.has_icon("folder") {
        return;
    }
    let current = theme.theme_name().to_string();
    let Some(preferred) = settings_ini_icon_theme() else {
        eprintln!(
            "hypr-desk: icon theme {current:?} has no folder icon and no GTK settings fallback"
        );
        return;
    };
    if preferred == current {
        return;
    }
    let Some(settings) = gtk::Settings::default() else {
        return;
    };
    settings.set_gtk_icon_theme_name(Some(&preferred));
    if theme.has_icon("folder") {
        println!("hypr-desk: icon theme {current:?} unavailable; using {preferred:?}");
    } else {
        eprintln!(
            "hypr-desk: icon theme {current:?} has no folder icon; fallback {preferred:?} also failed"
        );
    }
}

fn settings_ini_icon_theme() -> Option<String> {
    let path = glib::user_config_dir().join("gtk-4.0/settings.ini");
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(value) = line.strip_prefix("gtk-icon-theme-name=") else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

pub struct ThemeHandle {
    _provider: gtk::CssProvider,
    _monitors: Vec<gio::FileMonitor>,
}

pub fn install() -> Option<ThemeHandle> {
    let display = gdk::Display::default()?;
    let config_dir = glib::user_config_dir().join("hypr-desk");
    if let Err(err) = std::fs::create_dir_all(&config_dir) {
        eprintln!(
            "hypr-desk: cannot create theme directory {}: {err}",
            config_dir.display()
        );
        return None;
    }

    let template_path = config_dir.join("noctalia-template.css");
    write_template(&template_path);
    let theme_path = config_dir.join("theme.css");

    let provider = gtk::CssProvider::new();
    let parse_errors = Rc::new(Cell::new(0usize));
    let error_count = Rc::clone(&parse_errors);
    provider.connect_parsing_error(move |_, _, error| {
        error_count.set(error_count.get() + 1);
        eprintln!("hypr-desk: theme CSS parse error: {error}");
    });
    reload(&provider, &theme_path, true, &parse_errors);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );

    let debounce = Rc::new(RefCell::new(None));
    let monitors = watch_theme_dir(
        &config_dir,
        &theme_path,
        &provider,
        &debounce,
        &parse_errors,
    )
    .into_iter()
    .collect();

    println!(
        "hypr-desk: noctalia template={} theme={}",
        template_path.display(),
        theme_path.display()
    );
    Some(ThemeHandle {
        _provider: provider,
        _monitors: monitors,
    })
}

fn write_template(path: &Path) {
    if let Ok(Some(existing)) =
        crate::persist::read_limited_regular(path, TEMPLATE.len() as u64 + 1)
        && existing == TEMPLATE.as_bytes()
    {
        return;
    }
    if let Err(err) = crate::persist::write_atomic(path, TEMPLATE.as_bytes(), 0o644) {
        eprintln!("hypr-desk: cannot write {}: {err}", path.display());
    }
}

const MAX_THEME_BYTES: u64 = 512 * 1024;

fn reload(
    provider: &gtk::CssProvider,
    theme_path: &Path,
    initial: bool,
    parse_errors: &Rc<Cell<usize>>,
) {
    let theme = match crate::persist::read_limited_regular(theme_path, MAX_THEME_BYTES) {
        Ok(Some(data)) => String::from_utf8(data)
            .map(Some)
            .map_err(|err| format!("theme is not UTF-8: {err}")),
        Ok(None) => Ok(None),
        Err(err) => Err(err.to_string()),
    };
    match theme {
        Ok(Some(css)) if !css.trim().is_empty() => {
            parse_errors.set(0);
            provider.load_from_string(&css);
            if parse_errors.get() == 0 {
                println!("hypr-desk: theme loaded {}", theme_path.display());
            } else {
                eprintln!(
                    "hypr-desk: theme applied with {} parse error(s): {}",
                    parse_errors.get(),
                    theme_path.display()
                );
            }
        }
        Ok(Some(_)) => {
            // An editor may truncate the file before writing the replacement.
            // Clearing on every empty read avoids leaving stale theme CSS.
            provider.load_from_string("");
            if !initial {
                println!("hypr-desk: theme cleared {}", theme_path.display());
            }
        }
        Ok(None) => {
            provider.load_from_string("");
            if initial {
                println!(
                    "hypr-desk: noctalia theme not generated yet; add the user template pointing at {}",
                    theme_path.with_file_name("noctalia-template.css").display()
                );
            }
        }
        Err(err) => {
            if initial {
                provider.load_from_string("");
            }
            eprintln!(
                "hypr-desk: cannot read theme {}: {err}",
                theme_path.display()
            );
        }
    }
}

fn watch_theme_dir(
    dir: &Path,
    theme_path: &Path,
    provider: &gtk::CssProvider,
    debounce: &Rc<RefCell<Option<glib::SourceId>>>,
    parse_errors: &Rc<Cell<usize>>,
) -> Option<gio::FileMonitor> {
    if !dir.is_dir() {
        return None;
    }
    let monitor = gio::File::for_path(dir)
        .monitor_directory(
            gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gio::Cancellable>,
        )
        .map_err(|err| {
            eprintln!(
                "hypr-desk: cannot watch theme directory {}: {err}",
                dir.display()
            );
        })
        .ok()?;
    monitor.set_rate_limit(200);
    let provider = provider.clone();
    let debounce = debounce.clone();
    let parse_errors = Rc::clone(parse_errors);
    let theme_path = theme_path.to_path_buf();
    monitor.connect_changed(move |_, file, other_file, _| {
        let is_theme = |file: &gio::File| {
            file.basename()
                .map(|name| name.to_string_lossy() == "theme.css")
                .unwrap_or(false)
        };
        if is_theme(file) || other_file.as_ref().is_some_and(|other| is_theme(other)) {
            schedule_reload(&provider, &debounce, &parse_errors, theme_path.clone());
        }
    });
    Some(monitor)
}

fn schedule_reload(
    provider: &gtk::CssProvider,
    debounce: &Rc<RefCell<Option<glib::SourceId>>>,
    parse_errors: &Rc<Cell<usize>>,
    theme_path: PathBuf,
) {
    if let Some(id) = debounce.borrow_mut().take() {
        id.remove();
    }
    let provider = provider.clone();
    let debounce_for_timeout = Rc::clone(debounce);
    let parse_errors = Rc::clone(parse_errors);
    let theme_path = theme_path.clone();
    let id = glib::timeout_add_local_once(Duration::from_millis(180), move || {
        *debounce_for_timeout.borrow_mut() = None;
        reload(&provider, &theme_path, false, &parse_errors);
    });
    *debounce.borrow_mut() = Some(id);
}

#[cfg(test)]
mod tests {
    use super::TEMPLATE;

    #[test]
    fn template_has_every_placeholder_used_by_the_selectors() {
        for name in [
            "colors.primary.default.hex",
            "colors.surface.default.hex",
            "colors.on_surface.default.hex",
            "colors.surface_container.default.hex",
            "colors.on_surface_variant.default.hex",
            "colors.outline_variant.default.hex",
            "colors.error.default.hex",
        ] {
            assert!(
                TEMPLATE.contains(&format!("{{{{ {name} }}}}")),
                "missing {name}"
            );
        }
    }
}
