use std::cell::RefCell;

use anyhow::{Result, ensure};
use gtk4::{self as gtk, gdk, prelude::*};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl From<gdk::Rectangle> for Geometry {
    fn from(rectangle: gdk::Rectangle) -> Self {
        Self {
            x: rectangle.x(),
            y: rectangle.y(),
            width: rectangle.width(),
            height: rectangle.height(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Display {
    name: String,
    x11_output: Option<u32>,
    geometry: Geometry,
    scale_factor: i32,
}

pub(super) struct Selection {
    displays: Vec<Display>,
    index: usize,
}

impl Selection {
    pub(super) fn x11_monitor(&self) -> Result<crate::x11::Monitor> {
        let display = &self.displays[self.index];
        let scale = display.scale_factor;
        ensure!(
            scale > 0 && self.displays.iter().all(|d| d.scale_factor == scale),
            "Cannot map this display layout to a single X11 pixel scale."
        );
        let Geometry {
            x,
            y,
            width,
            height,
        } = display.geometry;
        ensure!(
            x >= 0 && y >= 0 && width > 0 && height > 0,
            "Invalid X11 monitor geometry."
        );
        self.verify(Some((x, y)), Some((width, height)))?;
        let pixels = |value: i32| {
            value
                .checked_mul(scale)
                .ok_or_else(|| anyhow::anyhow!("X11 monitor geometry exceeds the supported range."))
        };
        let output = display
            .x11_output
            .filter(|id| *id != 0)
            .ok_or_else(|| anyhow::anyhow!("Cannot identify the selected X11 monitor output."))?;
        Ok(crate::x11::Monitor {
            output,
            geometry: crate::x11::Geometry {
                x: pixels(x)?,
                y: pixels(y)?,
                width: pixels(width)?,
                height: pixels(height)?,
            },
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.displays[self.index].name
    }

    pub(super) fn verify(
        &self,
        position: Option<(i32, i32)>,
        size: Option<(i32, i32)>,
    ) -> Result<()> {
        let mut candidates = self
            .displays
            .iter()
            .enumerate()
            .filter(|(_, display)| {
                let Geometry {
                    x,
                    y,
                    width,
                    height,
                } = display.geometry;
                position.is_none_or(|position| position == (x, y))
                    && size.is_none_or(|size| size == (width, height))
            })
            .map(|(index, _)| index);
        let Some(index) = candidates.next() else {
            anyhow::bail!(
                "The system did not confirm the selected display. Check the display layout and try again."
            );
        };
        ensure!(
            candidates.next().is_none(),
            "The system could not distinguish the selected display. No screen was shared."
        );
        ensure!(
            index == self.index,
            "The system granted a different display. Start again and confirm {}.",
            self.name()
        );
        Ok(())
    }
}

#[derive(Default)]
struct Tiles {
    displays: Vec<Display>,
    buttons: Vec<gtk::ToggleButton>,
}

#[derive(Clone)]
pub(super) struct Picker {
    display: gdk::Display,
    tiles: std::rc::Rc<RefCell<Tiles>>,
    map: gtk::Box,
    instruction: gtk::Label,
}

impl Picker {
    pub(super) fn new(display: gdk::Display, container: &gtk::Box) -> Self {
        let heading = gtk::Label::new(Some("Display to share"));
        heading.set_xalign(0.0);
        let map = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let instruction = gtk::Label::new(None);
        instruction.set_xalign(0.0);
        instruction.set_wrap(true);
        container.append(&heading);
        container.append(&map);
        container.append(&instruction);
        Self {
            display,
            tiles: Default::default(),
            map,
            instruction,
        }
    }

    pub(super) fn refresh(&self, enabled: bool, awaiting_portal: bool) -> bool {
        let displays = self.snapshot().unwrap_or_default();
        if self.tiles.borrow().displays != displays {
            self.rebuild(displays);
        }
        self.map.set_sensitive(enabled);
        let tiles = self.tiles.borrow();
        let selected = tiles.buttons.iter().position(gtk::ToggleButton::is_active);
        let message = match selected {
            Some(index) if self.display.type_().name() == "GdkX11Display" && enabled => format!(
                "Start sharing to allow access to {}.",
                tiles.displays[index].name
            ),
            Some(_) if self.display.type_().name() == "GdkX11Display" => String::new(),
            Some(index) if enabled || awaiting_portal => format!(
                "Confirm {} in the system sharing prompt.",
                tiles.displays[index].name
            ),
            Some(_) => String::new(),
            None if tiles.displays.is_empty() => "No displays were reported by the desktop.".into(),
            None => "Click a display, then start sharing.".into(),
        };
        self.instruction.set_visible(!message.is_empty());
        if self.instruction.text() != message {
            self.instruction.set_text(&message);
        }
        selected.is_some()
    }

    pub(super) fn selection(&self) -> Result<Selection> {
        let tiles = self.tiles.borrow();
        ensure!(
            self.snapshot().as_ref() == Some(&tiles.displays),
            "The display layout changed. Select a display again."
        );
        let Some(index) = tiles.buttons.iter().position(gtk::ToggleButton::is_active) else {
            anyhow::bail!("Choose a display to share.");
        };
        Ok(Selection {
            displays: tiles.displays.clone(),
            index,
        })
    }

    fn snapshot(&self) -> Option<Vec<Display>> {
        self.display
            .monitors()
            .iter::<gdk::Monitor>()
            .enumerate()
            .map(|(index, monitor)| {
                let monitor = monitor.ok()?;
                let geometry = Geometry::from(monitor.geometry());
                if !monitor.is_valid() || geometry.width <= 0 || geometry.height <= 0 {
                    return None;
                }
                let name = format!(
                    "Display {}{}{}",
                    index + 1,
                    monitor
                        .model()
                        .filter(|s| !s.is_empty())
                        .map_or(String::new(), |model| format!(" · {model}")),
                    monitor
                        .connector()
                        .filter(|s| !s.is_empty())
                        .map_or(String::new(), |connector| format!(" ({connector})")),
                );
                Some(Display {
                    x11_output: monitor
                        .downcast_ref::<gdk4_x11::X11Monitor>()
                        .and_then(|monitor| u32::try_from(monitor.output()).ok()),
                    name,
                    geometry,
                    scale_factor: monitor.scale_factor(),
                })
            })
            .collect()
    }

    fn rebuild(&self, displays: Vec<Display>) {
        while let Some(child) = self.map.first_child() {
            self.map.remove(&child);
        }
        let chart = gtk::Fixed::new();
        let layout = tile_layout(&displays);
        if layout.is_some() {
            chart.set_halign(gtk::Align::Start);
            self.map.append(&chart);
        }
        let mut buttons = Vec::with_capacity(displays.len());
        for (index, display) in displays.iter().enumerate() {
            let button = gtk::ToggleButton::new();
            let details = format!(
                "{} · {} × {} logical pixels",
                display.name, display.geometry.width, display.geometry.height
            );
            button.set_tooltip_text(Some(&details));
            button.update_property(&[gtk::accessible::Property::Label(&details)]);
            if let Some(group) = buttons.first() {
                button.set_group(Some(group));
            }
            if let Some(tiles) = &layout {
                let tile = tiles[index];
                button.set_label(&(index + 1).to_string());
                button.set_size_request(tile.width, tile.height);
                chart.put(&button, f64::from(tile.x), f64::from(tile.y));
                let label = gtk::Label::new(Some(&details));
                label.set_xalign(0.0);
                label.set_wrap(true);
                self.map.append(&label);
            } else {
                button.set_label(&details);
                if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                    label.set_wrap(true);
                }
                self.map.append(&button);
            }
            buttons.push(button);
        }
        self.tiles.replace(Tiles { displays, buttons });
    }
}

fn tile_layout(displays: &[Display]) -> Option<Vec<Geometry>> {
    let left = f64::from(displays.iter().map(|d| d.geometry.x).min()?);
    let top = f64::from(displays.iter().map(|d| d.geometry.y).min()?);
    let right = displays
        .iter()
        .map(|d| f64::from(d.geometry.x) + f64::from(d.geometry.width))
        .fold(left, f64::max);
    let bottom = displays
        .iter()
        .map(|d| f64::from(d.geometry.y) + f64::from(d.geometry.height))
        .fold(top, f64::max);
    let scale = (330.0 / (right - left)).min(105.0 / (bottom - top));
    let mut tiles: Vec<Geometry> = Vec::with_capacity(displays.len());
    for display in displays {
        let Geometry {
            x,
            y,
            width,
            height,
        } = display.geometry;
        let tile = Geometry {
            x: ((f64::from(x) - left) * scale).round() as i32,
            y: ((f64::from(y) - top) * scale).round() as i32,
            width: ((f64::from(width) * scale).floor() as i32 - 4).max(52),
            height: ((f64::from(height) * scale).floor() as i32 - 4).max(44),
        };
        // Mirrored or extremely small layout regions need individually clickable rows.
        if tiles.iter().any(|other| {
            tile.x < other.x + other.width
                && other.x < tile.x + tile.width
                && tile.y < other.y + other.height
                && other.y < tile.y + tile.height
        }) {
            return None;
        }
        tiles.push(tile);
    }
    Some(tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: i32, y: i32, width: i32, height: i32) -> Display {
        Display {
            name: "Identical monitor model".into(),
            x11_output: Some(31),
            scale_factor: 1,
            geometry: Geometry {
                x,
                y,
                width,
                height,
            },
        }
    }

    #[test]
    fn x11_uses_native_pixels_and_rejects_ambiguous_layouts() {
        let mut monitor = display(800, 0, 800, 450);
        monitor.scale_factor = 2;
        let mut selection = Selection {
            displays: vec![monitor.clone()],
            index: 0,
        };
        let selected = selection.x11_monitor().unwrap();
        assert_eq!(selected.output, 31);
        let area = selected.geometry;
        assert_eq!(
            (area.x, area.y, area.width, area.height),
            (1600, 0, 1600, 900)
        );
        selection.displays.push(monitor);
        assert!(selection.x11_monitor().is_err());
        selection.displays[1] = display(0, 0, 800, 450);
        assert!(selection.x11_monitor().is_err());
    }

    #[test]
    fn selects_one_of_two_identical_models_by_its_position() {
        let left = display(-1920, 0, 1920, 1080);
        let right = display(0, 0, 1920, 1080);
        let selection = Selection {
            displays: vec![left, right],
            index: 1,
        };
        assert!(selection.verify(Some((0, 0)), Some((1920, 1080))).is_ok());
        assert!(
            selection
                .verify(Some((-1920, 0)), Some((1920, 1080)))
                .is_err()
        );
        assert!(selection.verify(None, Some((1920, 1080))).is_err());
        assert!(selection.verify(Some((0, 0)), Some((2560, 1440))).is_err());
    }

    #[test]
    fn missing_metadata_is_safe_only_when_it_identifies_one_display() {
        let main = display(0, 0, 1920, 1080);
        let portrait = display(1920, -200, 900, 1600);
        let selection = Selection {
            displays: vec![main.clone(), portrait],
            index: 1,
        };
        assert!(selection.verify(None, Some((900, 1600))).is_ok());
        assert!(selection.verify(None, None).is_err());
        let single = Selection {
            displays: vec![main],
            index: 0,
        };
        assert!(single.verify(None, None).is_ok());
        assert!(single.verify(Some((-1920, 0)), None).is_err());
    }

    #[test]
    fn maps_arrangement_and_portrait_orientation_and_keeps_mirrored_displays_clickable() {
        let portrait = display(-900, -200, 900, 1600);
        let main = display(0, 0, 1920, 1080);
        let tiles = tile_layout(&[portrait.clone(), main]).unwrap();
        assert_eq!((tiles[0].x, tiles[0].y), (0, 0));
        assert!(tiles[1].x >= tiles[0].width && tiles[1].y > 0);
        assert!(tiles[0].height > tiles[0].width && tiles[1].width > tiles[1].height);
        assert!(tile_layout(&[portrait.clone(), portrait.clone()]).is_none());
        let mirrored = Selection {
            displays: vec![portrait.clone(), portrait],
            index: 0,
        };
        assert!(
            mirrored
                .verify(Some((-900, -200)), Some((900, 1600)))
                .is_err()
        );
    }
}
