use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use gliff_proto::OutputInfo;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4 as gtk;

#[derive(Default)]
pub struct Previews {
    request: Cell<u64>,
    pictures: RefCell<BTreeMap<String, (gtk::Image, gtk::Picture)>>,
}

impl Previews {
    pub fn begin(&self) -> u64 {
        let request = self.request.get().wrapping_add(1);
        self.request.set(request);
        request
    }

    pub fn clear(&self) {
        for (icon, picture) in self.pictures.borrow().values() {
            picture.set_paintable(gdk::Paintable::NONE);
            icon.set_opacity(1.0);
        }
    }

    pub fn reset(&self) {
        self.pictures.borrow_mut().clear();
    }

    pub fn show(&self, request: u64, name: &str, width: u32, height: u32, rgb: bytes::Bytes) {
        let texture = gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gdk::MemoryFormat::R8g8b8,
            &glib::Bytes::from_owned(rgb),
            width as usize * 3,
        );
        self.paint(request, name, &texture);
    }

    pub fn show_live(&self, request: u64, name: &str, frame: gliff_sw::BgraFrame) {
        let texture = gdk::MemoryTexture::new(
            frame.width as i32,
            frame.height as i32,
            gdk::MemoryFormat::B8g8r8x8,
            &glib::Bytes::from_owned(frame.pixels),
            frame.width as usize * 4,
        );
        self.paint(request, name, &texture);
    }

    fn paint(&self, request: u64, name: &str, texture: &gdk::MemoryTexture) {
        if self.request.get() != request {
            return;
        }
        if let Some((icon, picture)) = self.pictures.borrow().get(name) {
            icon.set_opacity(0.0);
            picture.set_paintable(Some(texture));
        }
    }

    pub fn tile(&self, output: &OutputInfo, current: bool) -> gtk::Box {
        let icon = gtk::Image::builder()
            .icon_name("video-display-symbolic")
            .pixel_size(32)
            .css_classes(["dim-label"])
            .build();
        let image = gtk::Overlay::builder()
            .child(&icon)
            .width_request(176)
            .height_request(110)
            .build();
        let picture = gtk::Picture::new();
        image.add_overlay(&picture);
        self.pictures
            .borrow_mut()
            .insert(output.name.clone(), (icon, picture));

        let tile = gtk::Box::new(gtk::Orientation::Vertical, 4);
        tile.append(&image);
        let title = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .build();
        if current {
            title.append(&gtk::Image::from_icon_name("object-select-symbolic"));
            title.add_css_class("accent");
        }
        title.append(
            &gtk::Label::builder()
                .label(&output.name)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(17)
                .build(),
        );
        tile.append(&title);
        let focus = if output.focused == Some(true) {
            " · Focused"
        } else {
            ""
        };
        tile.append(
            &gtk::Label::builder()
                .label(format!("{} × {}{focus}", output.width, output.height))
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        tile
    }
}

pub fn layout(outputs: &[OutputInfo]) -> Vec<(i32, i32)> {
    let mut cells = vec![(0, 0); outputs.len()];
    let mut order: Vec<_> = (0..outputs.len()).collect();
    for vertical in [false, true] {
        let start = |i: usize| if vertical { outputs[i].y } else { outputs[i].x };
        order.sort_by_key(|&i| start(i));
        let mut end = i64::MAX;
        let mut track = 0;
        for &i in &order {
            let Some(pos) = start(i) else {
                return horizontal(outputs.len());
            };
            let output = &outputs[i];
            let size = if vertical {
                output.height
            } else {
                output.width
            };
            let scale = i64::from(output.scale_milli.max(1));
            let pos = i64::from(pos);
            if pos >= end {
                track += 1;
                end = i64::MAX;
            }
            end = end.min(pos + (i64::from(size) * 1000 / scale).max(1));
            if vertical {
                cells[i].1 = track;
            } else {
                cells[i].0 = track;
            }
        }
    }
    let mut used = BTreeSet::new();
    if cells.iter().any(|&cell| !used.insert(cell)) {
        return horizontal(outputs.len());
    }
    cells
}

fn horizontal(n: usize) -> Vec<(i32, i32)> {
    (0..n as i32).map(|i| (i, 0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: i32, y: i32) -> OutputInfo {
        OutputInfo {
            name: String::new(),
            width: 1920,
            height: 1080,
            scale_milli: 1500,
            x: Some(x),
            y: Some(y),
            focused: None,
        }
    }

    #[test]
    fn scaled_screens_keep_their_relative_positions() {
        let screens = [
            screen(0, 0),
            screen(-1280, 90),
            screen(0, -720),
            screen(1280, 0),
        ];
        assert_eq!(layout(&screens), [(1, 1), (0, 1), (1, 0), (2, 1)]);
    }

    #[test]
    fn overlapping_or_unknown_positions_still_get_distinct_buttons() {
        let mut screens = [screen(0, 0), screen(0, 0)];
        assert_eq!(layout(&screens), [(0, 0), (1, 0)]);
        screens[0].x = None;
        assert_eq!(layout(&screens), [(0, 0), (1, 0)]);
    }
}
