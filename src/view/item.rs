use std::cell::Cell;
use std::path::{Path, PathBuf};

use gtk::prelude::*;
use gtk::{Align, gdk, gio, pango};

use super::ItemWidget;
use super::geometry::{GridGeometry, item_fingerprint};
use crate::model::DesktopItem;
use crate::persist::NameEllipsis;
use crate::transfer::path_exists;

pub(super) fn make_icon_theme() -> gtk::IconTheme {
    let theme = gtk::IconTheme::new();
    let Some(display) = gdk::Display::default() else {
        return theme;
    };
    let display_theme = gtk::IconTheme::for_display(&display);
    let paths = display_theme.search_path();
    let path_refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    theme.set_search_path(&path_refs);
    theme.set_theme_name(Some(display_theme.theme_name().as_str()));
    theme
}

pub(super) fn apply_icon_image(
    image: &gtk::Image,
    icon: &gio::Icon,
    size: i32,
    scale: i32,
    theme: &gtk::IconTheme,
) {
    let paintable = theme.lookup_by_gicon(
        icon,
        size,
        scale,
        gtk::TextDirection::None,
        gtk::IconLookupFlags::empty(),
    );
    image.set_paintable(Some(&paintable));
    image.set_pixel_size(size);
}

pub(super) fn label_attributes(font_size: i32) -> pango::AttrList {
    let attributes = pango::AttrList::new();
    attributes.insert(pango::AttrSize::new(font_size * pango::SCALE));
    attributes
}

pub(super) fn item_widget(
    item: &DesktopItem,
    geometry: &GridGeometry,
    icon_theme: &gtk::IconTheme,
    attributes: &pango::AttrList,
) -> ItemWidget {
    let image = gtk::Image::new();
    apply_icon_image(
        &image,
        &item.icon,
        geometry.icon_size,
        geometry.scale,
        icon_theme,
    );
    image.set_halign(Align::Center);
    image.set_valign(if geometry.show_labels {
        Align::End
    } else {
        Align::Center
    });

    let inner_width = (geometry.cell_w - geometry.selection_padding * 2).max(32);
    let char_width = ((geometry.font_size * 7) / 12).max(6);
    let line_chars = ((inner_width - 20) / char_width).max(4);
    let effective_max_chars = if geometry.name_max_chars > 0 {
        geometry.name_max_chars.min((line_chars * 2 - 4).max(8))
    } else {
        0
    };
    let display_name = shorten_display_name(
        &item.name,
        &item.filename,
        item.is_dir,
        item.content_type == "application/x-desktop",
        effective_max_chars,
        geometry.name_ellipsis,
    );
    let label = gtk::Label::new(Some(&display_name));
    label.add_css_class("desk-label");
    label.set_attributes(Some(attributes));
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_lines(2);
    label.set_ellipsize(pango::EllipsizeMode::None);
    label.set_justify(gtk::Justification::Center);
    label.set_halign(Align::Center);
    label.set_valign(Align::Start);
    label.set_max_width_chars(line_chars);
    label.set_size_request(inner_width - 10, geometry.label_height);
    label.set_visible(geometry.show_labels);

    let label_slot_size = (inner_width - 10, geometry.label_height);
    let label_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
    label_slot.set_size_request(label_slot_size.0, label_slot_size.1);
    label_slot.set_halign(Align::Center);
    label_slot.set_valign(Align::Start);
    label_slot.set_overflow(gtk::Overflow::Hidden);
    label_slot.set_visible(geometry.show_labels);
    label_slot.append(&label);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_size_request(
        (geometry.cell_w - geometry.selection_padding * 2).max(32),
        (geometry.cell_h - geometry.selection_padding * 2).max(32),
    );
    content.set_halign(Align::Center);
    content.set_valign(Align::Start);
    content.append(&image);
    content.append(&label_slot);
    content.set_margin_start(geometry.selection_padding);
    content.set_margin_end(geometry.selection_padding);
    content.set_margin_top(geometry.selection_padding);
    content.set_margin_bottom(geometry.selection_padding);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("desk-item");
    root.set_size_request(geometry.cell_w, geometry.cell_h);
    root.set_halign(Align::Start);
    root.set_valign(Align::Start);
    root.append(&content);

    ItemWidget {
        root,
        image,
        label,
        label_slot,
        label_slot_size,
        labels_visible: geometry.show_labels,
        full_name: item.name.clone(),
        content_type: item.content_type.clone(),
        fingerprint: item_fingerprint(item, geometry),
        is_image: item.is_image,
        selected: Cell::new(false),
        thumbnail_applied: Cell::new(false),
    }
}

pub(super) fn rename_editor_width(geometry: &GridGeometry) -> i32 {
    let inner = (geometry.cell_w - geometry.selection_padding * 2).max(24);
    (inner - 12).max(24).min(inner)
}

pub(super) fn rename_editor_height(geometry: &GridGeometry, labels_visible: bool) -> i32 {
    if labels_visible {
        let max_height =
            (geometry.cell_h - geometry.selection_padding - geometry.icon_size - 10).max(24);
        (geometry.label_height.max(24) + 8).min(max_height)
    } else {
        (geometry.cell_h - geometry.selection_padding * 2).max(24)
    }
}

pub(super) fn valid_new_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

pub(super) fn shorten_display_name(
    display_name: &str,
    filename: &str,
    is_dir: bool,
    is_desktop: bool,
    max_chars: i32,
    ellipsis: NameEllipsis,
) -> String {
    if max_chars <= 0 {
        return display_name.to_string();
    }
    let (display_stem, suffix) = if is_dir || is_desktop {
        (display_name.to_string(), String::new())
    } else {
        let (_, file_suffix) = split_file_name(filename);
        if !file_suffix.is_empty() && display_name.ends_with(&file_suffix) {
            (
                display_name
                    .strip_suffix(&file_suffix)
                    .unwrap_or(display_name)
                    .to_string(),
                file_suffix,
            )
        } else {
            (display_name.to_string(), String::new())
        }
    };
    let limit = max_chars as usize;
    if display_name.chars().count() <= limit {
        return display_name.to_string();
    }
    let suffix_len = suffix.chars().count();
    let dots = 1;
    let marker = '…';
    let stem_budget = limit.saturating_sub(suffix_len + dots).max(1);
    let stem_chars: Vec<char> = display_stem.chars().collect();
    match ellipsis {
        NameEllipsis::End => {
            let shortened: String = stem_chars.iter().take(stem_budget).collect();
            let suffix = suffix.strip_prefix('.').unwrap_or(&suffix);
            format!("{shortened}{marker}{suffix}")
        }
        NameEllipsis::Middle => {
            let take = stem_budget.min(stem_chars.len());
            let left = take.div_ceil(2);
            let right = take.saturating_sub(left);
            let mut text = stem_chars.iter().take(left).collect::<String>();
            text.push(marker);
            if right > 0 {
                text.extend(stem_chars.iter().skip(stem_chars.len() - right));
            }
            format!("{text}{suffix}")
        }
    }
}

pub(super) fn split_file_name(filename: &str) -> (String, String) {
    const COMPOUND: &[&str] = &[
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lz4",
    ];
    for suffix in COMPOUND {
        if filename.len() > suffix.len() && filename.ends_with(suffix) {
            let stem = &filename[..filename.len() - suffix.len()];
            return (stem.to_string(), (*suffix).to_string());
        }
    }
    if let Some((stem, suffix)) = filename.rsplit_once('.')
        && !stem.is_empty()
        && !suffix.is_empty()
    {
        return (stem.to_string(), format!(".{suffix}"));
    }
    (filename.to_string(), String::new())
}

pub(super) fn stem_range(filename: &str) -> (usize, usize) {
    let (stem, _) = split_file_name(filename);
    (0, stem.chars().count())
}

pub(super) fn unique_new_name(dir: &Path, base: &str, extension: Option<&str>) -> String {
    for number in 1.. {
        let name = match (number, extension) {
            (1, Some(extension)) => format!("{base}.{extension}"),
            (1, None) => base.to_string(),
            (number, Some(extension)) => format!("{base} {number}.{extension}"),
            (number, None) => format!("{base} {number}"),
        };
        if !path_exists(&dir.join(&name)) {
            return name;
        }
    }
    unreachable!()
}
