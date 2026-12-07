//! `caffeinate2_tray::appkit`: the AppKit shell over the reducer. Only `app` (the tray's
//! Objective-C class and the target-action calls), `ffi` (bitmaps, PNG, VoiceOver
//! announcements and the pasteboard) and `service` (`SMAppService`) contain unsafe code; all three are listed in
//! `crates/unsafe-allowlist.txt`.

pub mod about;
pub mod app;
pub mod click;
pub mod ffi;
pub mod icon;
pub mod menu;
pub mod notify;
pub mod popover;
pub mod service;
pub mod status_item;
