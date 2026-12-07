//! Rendering a `View` into an `NSMenu`: titles, subtitles, states, images, key equivalents and
//! submenus, updated in place while the menu is open.
//!
//! Every `NSMenuItem` carries its row's `ItemId` as its `identifier`, so a later view
//! finds the same item and changes it in place instead of rebuilding the menu: rows keep their
//! highlight and keyboard position while the menu is open. Headers and separators, which have no
//! id, are keyed by their position among their own kind.
//!
//! Rows that changed order move as few items as possible: the longest run already in order
//! stays, and only the others are taken out and put back. Taking out the row whose submenu is
//! open would close that submenu under the pointer, so that row (the menu's highlighted one)
//! always stays; only a row that is gone from the view is ever removed regardless.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::{AllocAnyThread as _, MainThreadMarker};
use objc2_app_kit::{
    NSControlStateValueOff, NSControlStateValueOn, NSImage, NSMenu, NSMenuItem,
    NSUserInterfaceItemIdentification as _, NSWorkspace,
};

use objc2_core_graphics::CGImage;
use objc2_foundation::{NSInteger, NSSize, NSString, ns_string};

use super::app::{self, Delegate};
use super::ffi;
use crate::core::{Check, Cmd, Image, Item};
use caffeinate2_sys::clock::monotonic;

/// The row id an item carries, if any.
#[must_use]
pub fn id_of(item: &NSMenuItem) -> Option<String> {
    item.identifier().map(|id| id.to_string())
}

/// The command of every row, nested ones included, by row id.
#[must_use]
pub fn commands(items: &[Item]) -> HashMap<String, Cmd> {
    let mut out = HashMap::new();
    collect(items, &mut out);
    out
}

fn collect(items: &[Item], out: &mut HashMap<String, Cmd>) {
    for item in items {
        if let Item::Row {
            id, cmd, submenu, ..
        } = item
        {
            if let Some(cmd) = cmd {
                out.insert(id.0.clone(), cmd.clone());
            }
            if let Some(sub) = submenu {
                collect(sub, out);
            }
        }
    }
}

/// Makes the icon of an app row off the main thread: called with the icon's key and its
/// [`Image`]. It runs [`app_icon`] elsewhere, leaves the answer in the [`Inbox`] under the key,
/// and has the main thread call [`Renderer::resolved`] with the key.
pub type Resolve = Box<dyn Fn(String, Image)>;

/// App icons made off the main thread, by key, until the main thread takes them; `None` for an
/// app that was not found.
pub type Inbox = Arc<Mutex<HashMap<String, Option<Retained<CGImage>>>>>;

/// Renders views into menus, remembering what it applied so an unchanged row is left alone.
#[derive(Default)]
pub struct Renderer {
    /// The image last set on each row id.
    images: HashMap<String, Option<Image>>,
    icons: Icons,
    /// Where app icons are made; `None` makes them at once, on this thread (tests).
    resolve: Option<Resolve>,
    inbox: Inbox,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("rows", &self.images.len())
            .field("icons", &self.icons.entries.len())
            .finish_non_exhaustive()
    }
}

/// App icons in menu rows are 16 pt.
const APP_ICON: NSSize = NSSize::new(16.0, 16.0);
/// Their bitmaps are drawn for a 2x display (a 1x one scales them down).
const APP_ICON_PIXELS: NSSize = NSSize::new(32.0, 32.0);
/// At most this many icons are kept; the least recently used goes first.
const ICONS_MAX: usize = 64;
/// An icon that could not be found is looked for again after this long (an app installed
/// meanwhile).
const ICON_RETRY: Duration = Duration::from_mins(1);

/// Loaded app icons, by app path or bundle id: a small LRU whose misses expire.
#[derive(Default)]
struct Icons {
    entries: HashMap<String, Icon>,
    /// Keys of the icons being made.
    pending: HashSet<String>,
    /// Use counter, for the LRU.
    tick: u64,
}

struct Icon {
    image: Option<Retained<NSImage>>,
    used: u64,
    /// A miss: monotonic time it may be looked for again.
    retry_at: Option<Duration>,
}

impl Icons {
    /// The entry for `key`, marked as just used.
    fn get(&mut self, key: &str) -> Option<&Icon> {
        self.tick += 1;
        let tick = self.tick;
        let icon = self.entries.get_mut(key)?;
        icon.used = tick;
        Some(icon)
    }

    fn put(&mut self, key: String, image: Option<Retained<NSImage>>) {
        self.tick += 1;
        let retry_at = image.is_none().then(|| monotonic() + ICON_RETRY);
        self.entries.insert(
            key,
            Icon {
                image,
                used: self.tick,
                retry_at,
            },
        );
        while self.entries.len() > ICONS_MAX {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, i)| i.used)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.entries.remove(&k);
            }
        }
    }

    /// Drops the misses whose wait is over; returns their keys.
    fn expire(&mut self) -> Vec<String> {
        let now = monotonic();
        let due: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, i)| i.retry_at.is_some_and(|t| now >= t))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &due {
            self.entries.remove(k);
        }
        due
    }
}

impl Renderer {
    #[must_use]
    pub fn new() -> Renderer {
        Renderer::default()
    }

    /// Has `resolve` make app icons off this thread; it leaves them in `inbox`.
    #[must_use]
    pub fn with_resolver(resolve: Resolve, inbox: Inbox) -> Renderer {
        Renderer {
            resolve: Some(resolve),
            inbox,
            ..Renderer::default()
        }
    }

    /// The icon with this key is in the inbox (or was not found). The rows showing it get it at
    /// the next render.
    pub fn resolved(&mut self, key: &str) {
        let Some(bits) = self
            .inbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
        else {
            return;
        };
        self.icons.pending.remove(key);
        self.icons.put(key.to_owned(), bits.map(|b| icon_image(&b)));
        self.images
            .retain(|_, image| image.as_ref().is_none_or(|i| key_of(i) != key));
    }

    /// Makes `menu` show `items`: rows whose id is still present are updated in place, the rest
    /// are inserted or removed. Rows with a command send `menuItemClicked:` to `target`.
    pub fn render(
        &mut self,
        mtm: MainThreadMarker,
        menu: &NSMenu,
        items: &[Item],
        target: Option<&Delegate>,
    ) {
        menu.setAutoenablesItems(false);
        // Rows whose icon was missing look for it again.
        let expired = self.icons.expire();
        if !expired.is_empty() {
            self.images
                .retain(|_, image| image.as_ref().is_none_or(|i| !expired.contains(&key_of(i))));
        }
        let keys = keys(items);
        let position: HashMap<&str, usize> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        for i in (0..menu.numberOfItems()).rev() {
            let stale = menu
                .itemAtIndex(i)
                .is_none_or(|it| id_of(&it).is_none_or(|k| !position.contains_key(k.as_str())));
            if stale {
                menu.removeItemAtIndex(i);
            }
        }
        // The kept items, by their place in the new view; the ones out of order come out.
        let open = menu
            .highlightedItem()
            .filter(|it| it.hasSubmenu())
            .and_then(|it| id_of(&it));
        let kept: Vec<(usize, bool)> = (0..menu.numberOfItems())
            .filter_map(|i| {
                let key = id_of(&*menu.itemAtIndex(i)?)?;
                Some((
                    position[key.as_str()],
                    open.as_deref() == Some(key.as_str()),
                ))
            })
            .collect();
        let stays = in_order(&kept);
        let mut moved: HashMap<String, Retained<NSMenuItem>> = HashMap::new();
        for i in (0..menu.numberOfItems()).rev() {
            let index = usize::try_from(i).unwrap_or(usize::MAX);
            if stays.get(index) == Some(&false)
                && let Some(it) = menu.itemAtIndex(i)
            {
                menu.removeItemAtIndex(i);
                moved.extend(id_of(&it).map(|k| (k, it)));
            }
        }
        for (i, (item, key)) in items.iter().zip(&keys).enumerate() {
            let index = NSInteger::try_from(i).unwrap_or(NSInteger::MAX);
            // `itemAtIndex:` raises past the end.
            let here = (index < menu.numberOfItems())
                .then(|| menu.itemAtIndex(index))
                .flatten()
                .filter(|it| id_of(it).as_deref() == Some(key));
            let ns = here.unwrap_or_else(|| {
                let ns = moved.remove(key).unwrap_or_else(|| {
                    // A new item has no image, whatever an earlier item for this id had.
                    self.images.remove(key);
                    new_item(mtm, item, key)
                });
                menu.insertItem_atIndex(&ns, index);
                ns
            });
            self.apply(mtm, &ns, item, key, target);
        }
    }

    fn apply(
        &mut self,
        mtm: MainThreadMarker,
        ns: &NSMenuItem,
        item: &Item,
        key: &str,
        target: Option<&Delegate>,
    ) {
        match item {
            Item::Separator => {}
            Item::Header(title) => set_title(ns, title),
            Item::Row {
                title,
                subtitle,
                image,
                state,
                enabled,
                key_equiv,
                submenu,
                cmd,
                ..
            } => {
                set_title(ns, title);
                let sub = subtitle.as_deref().map(NSString::from_str);
                if ns.subtitle().map(|s| s.to_string()) != subtitle.clone() {
                    ns.setSubtitle(sub.as_deref());
                }
                if self.images.get(key) != Some(image) {
                    let img = image.as_ref().and_then(|i| self.image(i));
                    ns.setImage(img.as_deref());
                    self.images.insert(key.to_owned(), image.clone());
                }
                set_state(ns, *state);
                ns.setEnabled(*enabled);
                let equiv = key_equiv.map(|k| k.0.to_string()).unwrap_or_default();
                if ns.keyEquivalent().to_string() != equiv {
                    ns.setKeyEquivalent(&NSString::from_str(&equiv));
                }
                app::wire_menu_item(ns, target.filter(|_| cmd.is_some()));
                match submenu {
                    Some(rows) => {
                        let menu = ns.submenu().unwrap_or_else(|| {
                            let m = NSMenu::new(mtm);
                            ns.setSubmenu(Some(&m));
                            m
                        });
                        self.render(mtm, &menu, rows, target);
                    }
                    None if ns.hasSubmenu() => ns.setSubmenu(None),
                    None => {}
                }
            }
        }
    }

    /// The image of a row. An app's icon, by path or by bundle id, is made by the resolver: the
    /// Launch Services lookup and the icon's decode stay off the main thread, and the row has no
    /// image until it answers.
    fn image(&mut self, image: &Image) -> Option<Retained<NSImage>> {
        let key = key_of(image);
        if let Some(hit) = self.icons.get(&key) {
            return hit.image.clone();
        }
        let found = match image {
            Image::Warning => NSImage::imageWithSystemSymbolName_accessibilityDescription(
                ns_string!("exclamationmark.triangle"),
                None,
            ),
            Image::App(_) | Image::AppId(_) => match &self.resolve {
                Some(resolve) => {
                    if self.icons.pending.insert(key.clone()) {
                        resolve(key, image.clone());
                    }
                    return None;
                }
                None => app_icon(image).map(|b| icon_image(&b)),
            },
        };
        self.icons.put(key, found.clone());
        found
    }
}

fn key_of(image: &Image) -> String {
    match image {
        Image::Warning => "\0warning".to_owned(),
        Image::App(path) => format!("path:{}", path.display()),
        Image::AppId(id) => format!("id:{id}"),
    }
}

/// The bitmap of an app's icon, by path or by bundle id; `None` for an app not found (or for
/// [`Image::Warning`], which is no app). The resolver calls it on a queue of its own.
///
/// Off the main thread: Apple documents both `URLForApplicationWithBundleIdentifier:` and
/// `iconForFile:` as safe to call "from any thread of your app". An `NSImage` may be made and
/// drawn on a secondary thread (Threading Programming Guide, "Thread Safety Summary"), but
/// objc2 lets it cross no thread, so it is drawn here into a `CGImage`, immutable and `Send`;
/// the main thread wraps that in a new `NSImage` (`icon_image`).
#[must_use]
pub fn app_icon(image: &Image) -> Option<Retained<CGImage>> {
    let path = match image {
        Image::Warning => return None,
        Image::App(path) => path.clone(),
        Image::AppId(id) => app_path(id)?,
    };
    let icon =
        NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(&path.to_string_lossy()));
    ffi::cg_image(&icon, APP_ICON_PIXELS)
}

/// The bundle path of the app with this id: a Launch Services lookup.
fn app_path(bundle_id: &str) -> Option<PathBuf> {
    let workspace = NSWorkspace::sharedWorkspace();
    let url = workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
    Some(PathBuf::from(url.path()?.to_string()))
}

/// The row image of an icon's bitmap, at the row's size.
fn icon_image(bits: &CGImage) -> Retained<NSImage> {
    NSImage::initWithCGImage_size(NSImage::alloc(), bits, APP_ICON)
}

/// Each item's key: its row id, or its kind and position among that kind.
fn keys(items: &[Item]) -> Vec<String> {
    let (mut headers, mut separators) = (0, 0);
    items
        .iter()
        .map(|item| match item {
            Item::Row { id, .. } => id.0.clone(),
            Item::Header(_) => {
                headers += 1;
                format!("\0header.{headers}")
            }
            Item::Separator => {
                separators += 1;
                format!("\0separator.{separators}")
            }
        })
        .collect()
}

fn new_item(mtm: MainThreadMarker, item: &Item, key: &str) -> Retained<NSMenuItem> {
    let it = match item {
        Item::Separator => NSMenuItem::separatorItem(mtm),
        Item::Header(title) => NSMenuItem::sectionHeaderWithTitle(&NSString::from_str(title), mtm),
        Item::Row { .. } => NSMenuItem::new(mtm),
    };
    set_id(&it, key);
    it
}

/// Which of the kept items stay where they are: a longest run whose new places (`.0`, distinct)
/// increase, and that includes every pinned item (`.1`: its submenu is open) if they are in order
/// with each other. The rest are taken out and put back at their new place.
#[must_use]
pub fn in_order(kept: &[(usize, bool)]) -> Vec<bool> {
    let pinned: Vec<(usize, usize)> = kept
        .iter()
        .enumerate()
        .filter(|(_, (_, pin))| *pin)
        .map(|(i, (to, _))| (i, *to))
        .collect();
    // Only items in order with every pinned one may stay beside them.
    let fits = |i: usize, to: usize| {
        pinned
            .iter()
            .all(|&(pi, pto)| i == pi || (i < pi) == (to < pto))
    };
    let n = kept.len();
    let mut best = vec![0usize; n];
    let mut prev = vec![None; n];
    for i in 0..n {
        let (to, _) = kept[i];
        if !fits(i, to) {
            continue;
        }
        best[i] = 1;
        for j in 0..i {
            if best[j] > 0 && kept[j].0 < to && best[j] + 1 > best[i] {
                best[i] = best[j] + 1;
                prev[i] = Some(j);
            }
        }
    }
    let mut stays = vec![false; n];
    let mut at = (0..n).filter(|&i| best[i] > 0).max_by_key(|&i| best[i]);
    while let Some(i) = at {
        stays[i] = true;
        at = prev[i];
    }
    stays
}

fn set_title(ns: &NSMenuItem, title: &str) {
    if ns.title().to_string() != title {
        ns.setTitle(&NSString::from_str(title));
    }
}

fn set_id(ns: &NSMenuItem, key: &str) {
    ns.setIdentifier(Some(&NSString::from_str(key)));
}

fn set_state(ns: &NSMenuItem, state: Check) {
    let value = match state {
        Check::On => NSControlStateValueOn,
        Check::Off | Check::None => NSControlStateValueOff,
    };
    if ns.state() != value {
        ns.setState(value);
    }
}

#[cfg(test)]
mod tests {
    use super::in_order;

    fn stays(places: &[usize], pinned: Option<usize>) -> Vec<bool> {
        let kept: Vec<(usize, bool)> = places.iter().map(|&p| (p, Some(p) == pinned)).collect();
        in_order(&kept)
    }

    // Unchanged order moves nothing; one row moving up moves only that row.
    #[test]
    fn the_longest_run_in_order_stays() {
        assert_eq!(stays(&[0, 1, 2, 3], None), [true; 4]);
        assert_eq!(stays(&[1, 2, 3, 0], None), [true, true, true, false]);
        assert_eq!(stays(&[3, 0, 1, 2], None), [false, true, true, true]);
        assert_eq!(stays(&[], None), Vec::<bool>::new());
    }

    // The row whose submenu is open stays, and the rows that would have stayed instead move.
    #[test]
    fn the_open_submenu_row_never_moves() {
        // Without a pin the three in order stay and 3 moves; with 3 open, it stays and the
        // rows out of order with it move.
        assert_eq!(stays(&[3, 0, 1, 2], Some(3)), [true, false, false, false]);
        assert_eq!(stays(&[1, 2, 3, 0], Some(0)), [false, false, false, true]);
        assert_eq!(stays(&[0, 2, 1, 3], Some(2)), [true, true, false, true]);
    }
}
