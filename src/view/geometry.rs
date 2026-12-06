use std::collections::{HashMap, HashSet};

use crate::model::DesktopItem;
use crate::persist::{CleanupAlignment, NameEllipsis};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ItemFingerprint {
    is_dir: bool,
    is_image: bool,
    size: i64,
    modified: i64,
    modified_usec: i64,
    icon_size: i32,
    font_size: i32,
    cell_w: i32,
    cell_h: i32,
    selection_padding: i32,
    name_max_chars: i32,
    name_ellipsis: NameEllipsis,
    show_labels: bool,
    scale: i32,
}

#[derive(Clone, Copy)]
pub(super) struct GridGeometry {
    pub(super) cell_w: i32,
    pub(super) cell_h: i32,
    pub(super) columns: usize,
    pub(super) rows: usize,
    pub(super) icon_size: i32,
    pub(super) label_height: i32,
    pub(super) font_size: i32,
    pub(super) padding: i32,
    pub(super) selection_padding: i32,
    pub(super) name_max_chars: i32,
    pub(super) name_ellipsis: NameEllipsis,
    pub(super) show_labels: bool,
    pub(super) scale: i32,
}

impl GridGeometry {
    pub(super) fn new(
        width: i32,
        height: i32,
        icon_size: i32,
        font_size: i32,
        padding: i32,
    ) -> Self {
        let pad_x = (icon_size / 4).max(12);
        let pad_y = (icon_size / 8).max(8);
        let label_height = (font_size * 2 + 10).max(24);
        let cell_w = icon_size + pad_x * 2;
        let cell_h = icon_size + 6 + label_height + pad_y * 2;
        let usable_w = (width - padding * 2).max(cell_w);
        let usable_h = (height - padding * 2).max(cell_h);
        let columns = (usable_w / cell_w).max(1) as usize;
        let rows = (usable_h / cell_h).max(1) as usize;
        Self {
            cell_w,
            cell_h,
            columns,
            rows,
            icon_size,
            label_height,
            font_size,
            padding,
            selection_padding: 8,
            name_max_chars: 24,
            name_ellipsis: NameEllipsis::End,
            show_labels: true,
            scale: 1,
        }
    }

    pub(super) fn set_labels_hidden(&mut self, height: i32, padding: i32) {
        self.show_labels = false;
        self.label_height = 0;
        self.cell_h = self.icon_size + 6 + (self.icon_size / 8).max(8) * 2;
        let usable_h = (height - padding * 2).max(self.cell_h);
        self.rows = (usable_h / self.cell_h).max(1) as usize;
    }

    pub(super) fn position(&self, column: usize, row: usize) -> (i32, i32) {
        (
            self.padding + column as i32 * self.cell_w,
            self.padding + row as i32 * self.cell_h,
        )
    }

    pub(super) fn cell_for_index(
        &self,
        index: usize,
        alignment: CleanupAlignment,
    ) -> (usize, usize) {
        let capacity = (self.columns * self.rows).max(1);
        let page = index / capacity;
        let slot = index % capacity;
        let (column, row) = match alignment {
            CleanupAlignment::Top => (slot % self.columns, slot / self.columns),
            CleanupAlignment::Bottom => (slot % self.columns, self.rows - 1 - slot / self.columns),
            CleanupAlignment::Left => (slot / self.rows, slot % self.rows),
            CleanupAlignment::Right => (self.columns - 1 - slot / self.rows, slot % self.rows),
        };
        (column, page * self.rows + row)
    }

    pub(super) fn page_of(&self, row: usize) -> usize {
        row / self.rows
    }

    pub(super) fn page_position(
        &self,
        column: usize,
        row: usize,
        page: usize,
    ) -> Option<(i32, i32)> {
        if column >= self.columns || self.page_of(row) != page {
            return None;
        }
        Some(self.position(column, row % self.rows))
    }
}

pub(super) type AssignmentMap = HashMap<String, (usize, usize)>;
pub(super) type FixedPositionList = Vec<(String, [i32; 2])>;

pub(super) fn compute_assignments(
    items: &[DesktopItem],
    geometry: &GridGeometry,
    stored: &HashMap<String, [i32; 2]>,
    reserved: &HashSet<&str>,
    alignment: CleanupAlignment,
    previous: Option<&GridGeometry>,
    compact_page_zero: bool,
) -> (AssignmentMap, FixedPositionList) {
    let mut assigned = HashMap::new();
    let mut occupied = HashSet::new();

    for item in items {
        let Some(position) = stored.get(&item.filename) else {
            continue;
        };
        if position[0] < 0 || position[1] < 0 {
            continue;
        }
        let cell = (position[0] as usize, position[1] as usize);
        if cell.0 >= geometry.columns {
            continue;
        }
        if compact_page_zero
            && let Some(previous) = previous
            && cell.1 < previous.rows
            && cell.1 >= geometry.rows
        {
            continue;
        }
        if occupied.insert(cell) {
            assigned.insert(item.filename.clone(), cell);
        }
    }

    for (filename, position) in stored {
        if !reserved.contains(filename.as_str()) {
            continue;
        }
        if position[0] < 0 || position[1] < 0 {
            continue;
        }
        let cell = (position[0] as usize, position[1] as usize);
        if cell.0 < geometry.columns {
            occupied.insert(cell);
        }
    }

    let mut index = 0;
    for item in items {
        if assigned.contains_key(&item.filename) {
            continue;
        }
        loop {
            let cell = geometry.cell_for_index(index, alignment);
            index += 1;
            if occupied.insert(cell) {
                assigned.insert(item.filename.clone(), cell);
                break;
            }
        }
    }

    let mut fixes = Vec::new();
    for item in items {
        let Some(stored_position) = stored.get(&item.filename) else {
            continue;
        };
        let Some((column, row)) = assigned.get(&item.filename).copied() else {
            continue;
        };
        let position = [column as i32, row as i32];
        if *stored_position != position {
            fixes.push((item.filename.clone(), position));
        }
    }

    (assigned, fixes)
}

pub(super) fn item_fingerprint(item: &DesktopItem, geometry: &GridGeometry) -> ItemFingerprint {
    ItemFingerprint {
        is_dir: item.is_dir,
        is_image: item.is_image,
        size: item.size,
        modified: item.modified,
        modified_usec: item.modified_usec,
        icon_size: geometry.icon_size,
        font_size: geometry.font_size,
        cell_w: geometry.cell_w,
        cell_h: geometry.cell_h,
        selection_padding: geometry.selection_padding,
        name_max_chars: geometry.name_max_chars,
        name_ellipsis: geometry.name_ellipsis,
        show_labels: geometry.show_labels,
        scale: geometry.scale,
    }
}

pub(super) fn ordered_filenames(assignments: &HashMap<String, (usize, usize)>) -> Vec<String> {
    let mut placed: Vec<(&String, &(usize, usize))> = assignments.iter().collect();
    placed.sort_by_key(|(_, (column, row))| (*row, *column));
    placed
        .into_iter()
        .map(|(filename, _)| filename.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gio::prelude::*;
    use std::hint::black_box;
    use std::time::Instant;

    fn test_item(index: usize) -> DesktopItem {
        DesktopItem {
            file: gtk::gio::File::for_path(format!("/tmp/scale-{index}.txt")),
            filename: format!("scale-{index}.txt"),
            name: format!("scale-{index}.txt"),
            sort_key: format!("scale-{index}.txt"),
            content_type: "text/plain".to_string(),
            icon: gtk::gio::ThemedIcon::new("text-x-generic").upcast(),
            is_hidden: false,
            is_dir: false,
            size: index as i64,
            modified: index as i64,
            modified_usec: 0,
            thumbnail_path: None,
            thumbnail_valid: false,
            is_image: false,
        }
    }

    #[test]
    #[ignore = "scale benchmark"]
    fn benchmark_layout_scales() {
        let geometry = GridGeometry::new(1920, 1172, 96, 10, 10);
        for count in [6usize, 100, 500, 1000] {
            let items: Vec<DesktopItem> = (0..count).map(test_item).collect();
            let stored: HashMap<String, [i32; 2]> = items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    (
                        item.filename.clone(),
                        [
                            (index % geometry.columns) as i32,
                            (index / geometry.columns) as i32,
                        ],
                    )
                })
                .collect();

            let iterations = if count >= 500 { 20 } else { 50 };
            let mut layout_elapsed = std::time::Duration::ZERO;
            let mut sort_elapsed = std::time::Duration::ZERO;
            let mut fingerprint_elapsed = std::time::Duration::ZERO;

            for _ in 0..iterations {
                let start = Instant::now();
                let (assignments, fixes) = compute_assignments(
                    &items,
                    &geometry,
                    &stored,
                    &HashSet::new(),
                    CleanupAlignment::Top,
                    None,
                    false,
                );
                black_box(&fixes);
                black_box(ordered_filenames(&assignments));
                layout_elapsed += start.elapsed();

                let start = Instant::now();
                let mut visible = items.clone();
                visible.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
                black_box(&visible);
                sort_elapsed += start.elapsed();

                let start = Instant::now();
                for item in &items {
                    black_box(item_fingerprint(item, &geometry));
                }
                fingerprint_elapsed += start.elapsed();
            }

            println!(
                "items={count:4} layout={:8.3}ms sort+clone={:8.3}ms fingerprint={:8.3}ms",
                layout_elapsed.as_secs_f64() * 1000.0 / iterations as f64,
                sort_elapsed.as_secs_f64() * 1000.0 / iterations as f64,
                fingerprint_elapsed.as_secs_f64() * 1000.0 / iterations as f64,
            );
        }
    }
}
