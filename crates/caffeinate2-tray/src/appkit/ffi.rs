//! Safe wrappers for the few AppKit calls outside the tray's class that objc2 marks unsafe: a
//! bitmap to draw the menu bar icon into, its PNG encoding, an image drawn into a Core Graphics
//! bitmap, a VoiceOver announcement, and plain text on the pasteboard. Each
//! takes only typed arguments, so the contract of the unsafe call it makes is met by its own
//! body.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSAccessibilityAnnouncementKey, NSAccessibilityAnnouncementRequestedNotification,
    NSAccessibilityPostNotificationWithUserInfo, NSAccessibilityPriorityKey,
    NSAccessibilityPriorityLevel, NSBitmapImageFileType, NSBitmapImageRep, NSDeviceRGBColorSpace,
    NSImage, NSPasteboard, NSPasteboardTypeString,
};

use objc2_core_graphics::CGImage;
use objc2_foundation::{NSDictionary, NSInteger, NSNumber, NSPoint, NSRect, NSSize, NSString};

/// An empty 8-bit RGBA bitmap of `width` × `height` pixels that owns its memory; `None` for a size
/// AppKit refuses.
#[must_use]
pub fn bitmap(width: usize, height: usize) -> Option<Retained<NSBitmapImageRep>> {
    let width = NSInteger::try_from(width).ok()?;
    let height = NSInteger::try_from(height).ok()?;
    // SAFETY:
    // Operation: reading the extern static `NSDeviceRGBColorSpace` (AppKit).
    // Contract: initialised before the read and not written during it.
    // Evidence: DEPENDENCY LEMMA (objc2-app-kit 0.3.2): it is AppKit's `NSString * const`
    // constant, declared `&'static NSColorSpaceName`, set when AppKit loads, never written.
    let space = unsafe { NSDeviceRGBColorSpace };
    // SAFETY:
    // Operation: `-[NSBitmapImageRep initWithBitmapDataPlanes:pixelsWide:pixelsHigh:
    // bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:]`.
    // Contract (objc2-app-kit 0.3.2 `# Safety`): `planes` must be a valid pointer or null.
    // AppKit: with NULL planes the rep allocates and owns zeroed memory for the given geometry,
    // and returns nil for a geometry it cannot describe.
    // Evidence: LOCAL FACT: `planes` is null; 8 bits × 4 samples with alpha, meshed, in device
    // RGB, with 0 for bytes per row and bits per pixel ("let AppKit compute them"), is a
    // geometry AppKit documents; a nil result becomes `None`.
    unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            width,
            height,
            8,
            4,
            true,
            false,
            space,
            0,
            0,
        )
    }
}

/// The bitmap as PNG bytes.
#[must_use]
pub fn png(rep: &NSBitmapImageRep) -> Option<Vec<u8>> {
    let properties = NSDictionary::new();
    // SAFETY:
    // Operation: `-[NSBitmapImageRep representationUsingType:properties:]`.
    // Contract (objc2-app-kit 0.3.2 `# Safety`): the dictionary's generics must be of the
    // correct type: `NSDictionary<NSBitmapImageRepPropertyKey, id>`.
    // Evidence: LOCAL FACT: the dictionary is empty, so it holds no key or value of any type.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) };
    data.map(|d| d.to_vec())
}

/// `image` drawn into a Core Graphics bitmap of `pixels`, or `None` if it cannot be drawn.
/// Drawing makes AppKit load and decode the image now, on the calling thread, rather than when a
/// view first draws it; unlike `NSImage`, the result may be sent to another thread.
#[must_use]
pub fn cg_image(image: &NSImage, pixels: NSSize) -> Option<Retained<CGImage>> {
    let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), pixels);
    // SAFETY:
    // Operation: `-[NSImage CGImageForProposedRect:context:hints:]`.
    // Contract (objc2-app-kit 0.3.2 `# Safety`): `proposed_dest_rect` must be a valid pointer or
    // null; the hints dictionary's generics must be of the correct type.
    // Evidence: LOCAL FACT: the rect pointer comes from `&mut rect`, a live local, and no hints
    // dictionary is passed (`None`).
    unsafe { image.CGImageForProposedRect_context_hints(&raw mut rect, None, None) }
}

/// Asks VoiceOver to read `text` at once, interrupting what it is reading, on behalf of
/// `element` (a view in the window that is speaking).
pub fn announce(element: &AnyObject, text: &str) {
    let text = NSString::from_str(text);
    let priority = NSNumber::new_isize(NSAccessibilityPriorityLevel::High.0);
    // SAFETY:
    // Operation: reading the extern statics `NSAccessibilityAnnouncementKey`,
    // `NSAccessibilityPriorityKey` and `NSAccessibilityAnnouncementRequestedNotification`.
    // Contract: initialised before the read and not written during it.
    // Evidence: DEPENDENCY LEMMA (objc2-app-kit 0.3.2): they are AppKit's `NSString * const`
    // constants, declared `&'static`, set when AppKit loads, never written.
    let (text_key, priority_key, name) = unsafe {
        (
            NSAccessibilityAnnouncementKey,
            NSAccessibilityPriorityKey,
            NSAccessibilityAnnouncementRequestedNotification,
        )
    };
    let info: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_retained_objects(
        &[text_key, priority_key],
        &[
            Retained::into_super(Retained::into_super(text)),
            Retained::into_super(Retained::into_super(Retained::into_super(priority))),
        ],
    );
    // SAFETY:
    // Operation: `NSAccessibilityPostNotificationWithUserInfo(element, name, info)`.
    // Contract (objc2-app-kit 0.3.2 `# Safety`): `element` should be of the correct type (an
    // accessibility element), and the dictionary's generics of the correct type (keys
    // `NSAccessibilityNotificationUserInfoKey`, values objects). AppKit: for an announcement,
    // `NSAccessibilityAnnouncementKey` maps to an `NSString` and `NSAccessibilityPriorityKey` to
    // an `NSNumber` of an `NSAccessibilityPriorityLevel`.
    // Evidence: LOCAL FACT: the callers pass an `NSView` (every view is an accessibility
    // element); `info` maps exactly those two keys, which are `NSString`s, to an `NSString` and
    // an `NSNumber` holding `NSAccessibilityPriorityHigh`.
    unsafe { NSAccessibilityPostNotificationWithUserInfo(element, name, Some(&info)) };
}

/// Replaces the general pasteboard's contents with `text`, as plain text; whether it took it.
#[must_use]
pub fn copy_text(text: &str) -> bool {
    // SAFETY:
    // Operation: reading the extern static `NSPasteboardTypeString` (AppKit).
    // Contract: initialised before the read and not written during it.
    // Evidence: DEPENDENCY LEMMA (objc2-app-kit 0.3.2): it is AppKit's `NSString * const`
    // constant, declared `&'static NSPasteboardType`, set when AppKit loads, never written.
    let kind = unsafe { NSPasteboardTypeString };
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    board.setString_forType(&NSString::from_str(text), kind)
}
