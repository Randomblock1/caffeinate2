//! The `NSStatusItem` and its button: image, countdown title, tooltip and accessibility label.
//! The button's target and action are wired by `app`, which owns the class they go to.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::{AllocAnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSAccessibility as _, NSAccessibilityCustomAction, NSCellImagePosition, NSEventMask,
    NSStatusBar, NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSArray, NSString, ns_string};

use super::icon::Icons;
use crate::core::Icon;

/// The status item, and what it shows, so only changes reach AppKit.
#[derive(Debug)]
pub struct StatusItem {
    item: Retained<NSStatusItem>,
    button: Retained<NSStatusBarButton>,
    icon: Option<Icon>,
    title: String,
    label: String,
}

impl StatusItem {
    /// Adds the item to the menu bar. Its button sends its action on left and right mouse-up;
    /// VoiceOver's Show Menu action runs `show_menu`. `None` if the item has no button.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, show_menu: impl Fn() + 'static) -> Option<StatusItem> {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let button = item.button(mtm)?;
        button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        // The countdown title sits right of the cup.
        button.setImagePosition(NSCellImagePosition::ImageLeft);
        let handler = RcBlock::new(move || {
            show_menu();
            Bool::YES
        });
        let show = NSAccessibilityCustomAction::initWithName_handler(
            NSAccessibilityCustomAction::alloc(),
            ns_string!("Show Menu"),
            Some(&handler),
        );
        button.setAccessibilityCustomActions(Some(&NSArray::from_retained_slice(&[show])));
        Some(StatusItem {
            item,
            button,
            icon: None,
            title: String::new(),
            label: String::new(),
        })
    }

    #[must_use]
    pub fn item(&self) -> &NSStatusItem {
        &self.item
    }

    #[must_use]
    pub fn button(&self) -> &NSStatusBarButton {
        &self.button
    }

    /// Shows the icon, countdown title, and tooltip (also the accessibility label), setting only
    /// what changed, so a running countdown touches the button once a minute.
    pub fn apply(&mut self, icon: Icon, title: &str, tooltip: &str, icons: &mut Icons) {
        if self.icon != Some(icon) {
            self.button.setImage(Some(&icons.image(icon)));
            self.icon = Some(icon);
        }
        if self.title != title {
            self.button.setTitle(&NSString::from_str(title));
            title.clone_into(&mut self.title);
        }
        if self.label != tooltip {
            let label = NSString::from_str(tooltip);
            self.button.setToolTip(Some(&label));
            self.button.setAccessibilityLabel(Some(&label));
            tooltip.clone_into(&mut self.label);
        }
    }
}
