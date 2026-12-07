//! The caffeinate2 helper's private wire protocol (`proto`), its launchd plist (`plist`) and the
//! client `caff` and the menu bar app call (`client`). Internal: no API stability.

#[doc(hidden)]
pub mod client;
#[doc(hidden)]
pub mod plist;
#[doc(hidden)]
pub mod proto;
