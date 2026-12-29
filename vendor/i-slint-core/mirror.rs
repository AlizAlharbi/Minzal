// MINZAL: this file is new.

//! Lays all windows out from right to left, for languages that are written
//! that way.
//!
//! Every position in the program stays as it was written. Only where the
//! toolkit asks an item for its place, the place is mirrored in its parent, so
//! that drawing, the mouse and accessibility always agree.

use crate::Coord;
use crate::item_tree::{ItemRc, ItemTreeRc, ParentItemTraversalMode};
use crate::items::TextHorizontalAlignment;
use crate::lengths::{LogicalPoint, LogicalRect, LogicalVector};
use crate::properties::Property;
use alloc::boxed::Box;
use core::pin::Pin;

crate::thread_local! {
    static MIRRORED: Pin<Box<Property<bool>>> = Box::pin(Property::new(false));
}

/// Whether windows are laid out from right to left.
pub fn is_on() -> bool {
    MIRRORED.with(|m| m.as_ref().get())
}

/// Changes all windows, also those that are open.
pub fn set(on: bool) {
    MIRRORED.with(|m| m.as_ref().get_ref().set(on));
}

pub(crate) fn geometry(item: &ItemRc, mut place: LogicalRect) -> LogicalRect {
    if !is_on() || item.downcast::<crate::items::TextInput>().is_some() {
        // Input fields scroll their text by themselves, by its own direction.
        return place;
    }
    let Some(parent) = item.parent_item(ParentItemTraversalMode::StopAtPopups) else {
        return place;
    };
    place.origin.x = width_of(&parent) - place.origin.x - place.width();
    place
}

/// Where a popup of this width goes, seen from the item that opens it.
pub(crate) fn popup(parent: &ItemRc, mut at: LogicalVector, width: Coord) -> LogicalVector {
    if is_on() {
        at.x = width_of(parent) - at.x - width;
    }
    at
}

/// The place of the mouse, as a place that will be mirrored.
pub(crate) fn pointer(item: &ItemRc, mut at: LogicalPoint) -> LogicalPoint {
    if is_on() {
        at.x = width_of(item) - at.x;
    }
    at
}

pub(crate) fn alignment(a: TextHorizontalAlignment) -> TextHorizontalAlignment {
    if !is_on() {
        return a;
    }
    match a {
        TextHorizontalAlignment::Start | TextHorizontalAlignment::Left => {
            TextHorizontalAlignment::Right
        }
        TextHorizontalAlignment::End | TextHorizontalAlignment::Right => {
            TextHorizontalAlignment::Left
        }
        a => a,
    }
}

/// Addresses and other Latin text stay on the left, where they begin.
pub(crate) fn input_alignment(a: TextHorizontalAlignment, text: &str) -> TextHorizontalAlignment {
    let first = text.chars().find(|c| c.is_alphabetic());
    let is_latin = first.is_some_and(|c| !('\u{590}'..='\u{8ff}').contains(&c));
    if a == TextHorizontalAlignment::Start && is_latin { a } else { alignment(a) }
}

fn width_of(item: &ItemRc) -> Coord {
    ItemTreeRc::borrow_pin(item.item_tree()).as_ref().item_geometry(item.index()).width()
}
