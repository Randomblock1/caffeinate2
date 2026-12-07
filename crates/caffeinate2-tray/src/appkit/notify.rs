//! User notifications for what happens while nobody looks at the menu: Lid-Closed Mode paused or
//! stopped by a limit, and a timed session ending.
//!
//! Only inside `caffeinate2.app`: `UNUserNotificationCenter` needs a bundle to post as, and raises
//! an Objective-C exception in a bare binary, so there every notification is dropped without a
//! word. Authorization is asked for with the first notification, not at launch; the system shows
//! its prompt once and answers at once after that.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
    UNUserNotificationCenter,
};

use super::service;

/// Posts notifications, or drops them outside the app bundle.
#[derive(Debug)]
pub struct Notifier {
    center: Option<Retained<UNUserNotificationCenter>>,
    /// Makes each request's identifier unique, so none replaces another.
    posted: u64,
}

impl Notifier {
    #[must_use]
    pub fn new() -> Notifier {
        let center =
            service::in_app_bundle().then(UNUserNotificationCenter::currentNotificationCenter);
        Notifier { center, posted: 0 }
    }

    /// Shows `title` and `body` once authorization is granted; nothing when it is not, or outside
    /// the app bundle.
    pub fn post(&mut self, title: &str, body: &str) {
        let Some(center) = self.center.clone() else {
            return;
        };
        self.posted += 1;
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        let id = NSString::from_str(&format!("caffeinate2.{}", self.posted));
        let request =
            UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        let poster = center.clone();
        // The center calls this once, on a queue of its own; the center is thread-safe, and the
        // request is immutable once made.
        let then = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            if granted.as_bool() {
                poster.addNotificationRequest_withCompletionHandler(&request, None);
            }
        });
        let options = UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound;
        center.requestAuthorizationWithOptions_completionHandler(options, &then);
    }
}

impl Default for Notifier {
    fn default() -> Notifier {
        Notifier::new()
    }
}
