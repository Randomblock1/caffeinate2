//! One table of what the apps call each assertion kind: the flag letter (`caffeinate -i` and
//! `caff -i`), the drop-in's flag bit, `caff`'s long option, the `[options]` key that turns it on
//! in the tray, the JSON name, and the human labels of `caff status`. libcaff's [`Kind`] holds
//! the IOKit side (type strings, aliases); everything an app prints or parses is here, so adding
//! a kind is one row.
//!
//! The apps list kinds in three orders, all kept as they were: Apple's creation order
//! ([`Kind::ALL`], the drop-in's), `caff`'s creation order ([`CAFF_ORDER`]) and the order of
//! `caff status` ([`STATUS_ORDER`]).

pub use libcaff::Kind;

/// What the apps call one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindInfo {
    /// The kind.
    pub kind: Kind,
    /// The flag letter, the same in `caffeinate` and `caff` (`b'i'`).
    pub flag: u8,
    /// The bit of the drop-in's flag set, in Apple's `assertionMap` order.
    pub dropin_bit: u8,
    /// `caff`'s long option, without the dashes (`"idle"`).
    pub long: &'static str,
    /// The JSON name: `prevented` keys and `assertions[].kind` (`"idle_system_sleep"`).
    pub json: &'static str,
    /// The label of an assertion row in `caff status` (`"display"`).
    pub row_label: &'static str,
    /// The label in the `Sleep` line's `prevented:` list (`"display sleep"`).
    pub sleep_label: &'static str,
    /// What `caff`'s banner adds when the flag is given; `None` for the default kind.
    pub banner: Option<&'static str>,
    /// The `[options]` key that adds the kind to the tray's session, if one does.
    pub config_key: Option<&'static str>,
}

/// One row per kind, in [`Kind::ALL`] order.
pub const KINDS: [KindInfo; 5] = [
    KindInfo {
        kind: Kind::IdleSystemSleep,
        flag: b'i',
        dropin_bit: 1,
        long: "idle",
        json: "idle_system_sleep",
        row_label: "idle sleep",
        sleep_label: "idle sleep",
        banner: None,
        config_key: None,
    },
    KindInfo {
        kind: Kind::IdleDisplaySleep,
        flag: b'd',
        dropin_bit: 2,
        long: "display",
        json: "display_sleep",
        row_label: "display",
        sleep_label: "display sleep",
        banner: Some("display on"),
        config_key: Some("screen_on"),
    },
    KindInfo {
        kind: Kind::SystemSleep,
        flag: b's',
        dropin_bit: 4,
        long: "system",
        json: "system_sleep",
        row_label: "system sleep",
        sleep_label: "system sleep",
        banner: Some("system sleep on AC"),
        config_key: Some("plugged_in_only"),
    },
    KindInfo {
        kind: Kind::UserActive,
        flag: b'u',
        dropin_bit: 8,
        long: "user-active",
        json: "user_active",
        row_label: "user active",
        sleep_label: "user active",
        banner: Some("user active"),
        config_key: Some("screen_unlocked"),
    },
    KindInfo {
        kind: Kind::DiskIdle,
        flag: b'm',
        dropin_bit: 16,
        long: "disk",
        json: "disk_idle",
        row_label: "disk idle",
        sleep_label: "disk idle",
        banner: Some("disks awake"),
        config_key: Some("disks"),
    },
];

/// The order `caff` creates its assertions in (and lists its banner extras).
pub const CAFF_ORDER: [Kind; 5] = [
    Kind::IdleSystemSleep,
    Kind::IdleDisplaySleep,
    Kind::DiskIdle,
    Kind::SystemSleep,
    Kind::UserActive,
];

/// The order of `caff status`: the `prevented` object and the `prevented:` list.
pub const STATUS_ORDER: [Kind; 5] = [
    Kind::IdleSystemSleep,
    Kind::IdleDisplaySleep,
    Kind::SystemSleep,
    Kind::DiskIdle,
    Kind::UserActive,
];

/// The JSON name of an assertion whose type is not one of the five.
pub const OTHER_JSON: &str = "other";

/// The row of `kind`.
///
/// # Panics
/// For a kind libcaff adds after this table was written (`Kind` is `#[non_exhaustive]`); the
/// `every_kind_has_one_row` test catches that first.
#[must_use]
pub const fn info(kind: Kind) -> &'static KindInfo {
    match kind {
        Kind::IdleSystemSleep => &KINDS[0],
        Kind::IdleDisplaySleep => &KINDS[1],
        Kind::SystemSleep => &KINDS[2],
        Kind::UserActive => &KINDS[3],
        Kind::DiskIdle => &KINDS[4],
        _ => panic!("a libcaff Kind without a row in caffeinate2_sys::kind::KINDS"),
    }
}

/// The kind of a flag letter (`b'i'`, `b'd'`, `b's'`, `b'u'`, `b'm'`).
#[must_use]
pub fn from_flag(flag: u8) -> Option<Kind> {
    KINDS.iter().find(|k| k.flag == flag).map(|k| k.kind)
}

/// The kind of one of `caff`'s long options, without the dashes.
#[must_use]
pub fn from_long(name: &[u8]) -> Option<Kind> {
    KINDS
        .iter()
        .find(|k| k.long.as_bytes() == name)
        .map(|k| k.kind)
}

/// The JSON name of an assertion's kind: [`OTHER_JSON`] for a type that is none of the five.
#[must_use]
pub fn json_name(kind: Option<Kind>) -> &'static str {
    kind.map_or(OTHER_JSON, |k| info(k).json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_one_row() {
        assert_eq!(
            KINDS.iter().map(|k| k.kind).collect::<Vec<_>>(),
            Kind::ALL,
            "rows in Kind::ALL order"
        );
        for kind in Kind::ALL {
            assert_eq!(info(*kind).kind, *kind);
            assert_eq!(from_flag(info(*kind).flag), Some(*kind));
            assert_eq!(from_long(info(*kind).long.as_bytes()), Some(*kind));
        }
        let mut orders = [CAFF_ORDER, STATUS_ORDER];
        for order in &mut orders {
            order.sort();
            let mut all = Kind::ALL.to_vec();
            all.sort();
            assert_eq!(order.as_slice(), all, "each order lists every kind once");
        }
    }

    #[test]
    fn dropin_bits_are_apples() {
        let bits: Vec<u8> = KINDS.iter().map(|k| k.dropin_bit).collect();
        assert_eq!(bits, [1, 2, 4, 8, 16]);
        let flags: Vec<u8> = KINDS.iter().map(|k| k.flag).collect();
        assert_eq!(flags, *b"idsum");
    }

    #[test]
    fn unknown_names() {
        assert_eq!(from_flag(b'e'), None);
        assert_eq!(from_long(b"entirely"), None);
        assert_eq!(from_long(b"user"), None);
        assert_eq!(json_name(None), "other");
        assert_eq!(json_name(Some(Kind::DiskIdle)), "disk_idle");
    }
}
