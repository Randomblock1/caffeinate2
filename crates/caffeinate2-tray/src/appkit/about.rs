//! The About window: the version, the diagnostics a bug report needs, Copy Diagnostics (plain
//! text to the pasteboard) and a link to the project. A small panel laid out by a stack view; the
//! text comes from `core::diagnostics`, so the window holds no state of its own.

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBezelStyle, NSButton, NSFont, NSLayoutAttribute, NSPanel,
    NSStackView, NSTextField, NSUserInterfaceLayoutOrientation, NSView, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSEdgeInsets, NSPoint, NSRect, NSSize, NSString};

use super::app::{self, ButtonAction, Delegate};
use crate::core::about_title;

const MARGIN: f64 = 20.0;
const SPACING: f64 = 12.0;
/// The diagnostics wrap at this width.
const TEXT_WIDTH: f64 = 440.0;

#[derive(Debug)]
pub struct About {
    panel: Retained<NSPanel>,
    content: Retained<NSView>,
    body: Retained<NSTextField>,
    copy: Retained<NSButton>,
    github: Retained<NSButton>,
}

impl About {
    /// The window, hidden, with its buttons wired to `delegate` (none in the renderer test).
    #[must_use]
    pub fn new(mtm: MainThreadMarker, delegate: Option<&Delegate>) -> About {
        let title = NSTextField::labelWithString(&NSString::from_str(&about_title()), mtm);
        title.setFont(Some(&NSFont::boldSystemFontOfSize(
            NSFont::systemFontSize() + 2.0,
        )));
        let body = NSTextField::wrappingLabelWithString(&NSString::new(), mtm);
        // Selectable, so a line can be copied on its own.
        body.setSelectable(true);
        body.setFont(Some(&NSFont::systemFontOfSize(
            NSFont::smallSystemFontSize(),
        )));
        body.setPreferredMaxLayoutWidth(TEXT_WIDTH);
        // One width whatever the text, so the window does not change width as facts change.
        body.widthAnchor()
            .constraintEqualToConstant(TEXT_WIDTH)
            .setActive(true);
        let button = |title: &str, action: ButtonAction| {
            let b = NSButton::new(mtm);
            b.setBezelStyle(NSBezelStyle::Push);
            b.setTitle(&NSString::from_str(title));
            if let Some(delegate) = delegate {
                app::wire_button(&b, delegate, action);
            }
            b
        };
        let copy = button("Copy Diagnostics", ButtonAction::CopyDiagnostics);
        let github = button("Open GitHub Page", ButtonAction::OpenRepository);
        let buttons = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[
                Retained::into_super(Retained::into_super(copy.clone())),
                Retained::into_super(Retained::into_super(github.clone())),
            ]),
            mtm,
        );
        buttons.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        buttons.setSpacing(SPACING);
        let stack = NSStackView::stackViewWithViews(
            &NSArray::from_retained_slice(&[
                Retained::into_super(Retained::into_super(title)),
                Retained::into_super(Retained::into_super(body.clone())),
                Retained::into_super(buttons),
            ]),
            mtm,
        );
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        stack.setAlignment(NSLayoutAttribute::Leading);
        stack.setSpacing(SPACING);
        stack.setEdgeInsets(NSEdgeInsets {
            top: MARGIN,
            left: MARGIN,
            bottom: MARGIN,
            right: MARGIN,
        });
        let content: Retained<NSView> = Retained::into_super(stack);
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(TEXT_WIDTH, 200.0));
        // A panel is kept, not released, when closed, so the one window is shown again.
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            true,
        );
        panel.setTitle(&NSString::from_str("About caffeinate2"));
        // It stays when the user switches to another app to paste the diagnostics.
        panel.setHidesOnDeactivate(false);
        panel.setContentView(Some(&content));
        About {
            panel,
            content,
            body,
            copy,
            github,
        }
    }

    /// Fills in `diagnostics`, sizes the window to them and brings it to the front.
    pub fn show(&self, mtm: MainThreadMarker, diagnostics: &str) {
        self.set_text(diagnostics);
        let shown = self.panel.isVisible();
        if !shown {
            self.panel.center();
        }
        NSApplication::sharedApplication(mtm).activate();
        self.panel.makeKeyAndOrderFront(None);
    }

    /// The diagnostics, without the headline the window shows above them, and the window sized
    /// to them.
    pub fn set_text(&self, diagnostics: &str) {
        let lines = diagnostics.split_once('\n').map_or("", |(_, rest)| rest);
        self.body.setStringValue(&NSString::from_str(lines));
        self.content.layoutSubtreeIfNeeded();
        self.panel.setContentSize(self.content.fittingSize());
    }

    #[must_use]
    pub fn is_shown(&self) -> bool {
        self.panel.isVisible()
    }

    /// The live views, for the renderer test.
    #[must_use]
    pub fn parts(&self) -> (&NSPanel, &NSView, &NSTextField, &NSButton, &NSButton) {
        (
            &self.panel,
            &self.content,
            &self.body,
            &self.copy,
            &self.github,
        )
    }
}
