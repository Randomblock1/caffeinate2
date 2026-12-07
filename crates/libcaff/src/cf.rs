//! CoreFoundation casts and dictionary helpers that objc2-core-foundation's typed API cannot
//! replace (`cast_unchecked` on the untyped dictionaries IOKit returns), each with a SAFETY proof.
//! One of the two files of the library allowed to contain unsafe code.

#![allow(
    unsafe_code,
    reason = "FFI module: listed in crates/unsafe-allowlist.txt"
)]

use objc2_core_foundation::{
    CFArray, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType,
    ConcreteType, Type,
};

use crate::assertion::Prop;

/// A CoreFoundation property-list object, read-only.
#[derive(Debug)]
pub(crate) struct Plist(
    // Safety invariant: the object is a property-list object (a `CFString`, `CFNumber`,
    // `CFBoolean`, `CFDate` or `CFData`, or a `CFArray` or `CFDictionary` whose every element, key
    // and value is itself a property-list object), and nothing mutates it or any container
    // reachable from it while this `Plist` lives.
    CFRetained<CFType>,
);

impl Plist {
    /// Wrap an object as a property list.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `value` satisfies the field invariant of [`Plist`] for as long
    /// as the returned `Plist`, or any `Plist` taken from it, lives.
    pub(crate) unsafe fn new(value: CFRetained<CFType>) -> Plist {
        Plist(value)
    }

    /// The object as `T`, when it is one.
    pub(crate) fn as_type<T: ConcreteType>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }

    /// The dictionary's keys and values, or `None` if this is not a dictionary.
    pub(crate) fn entries(&self) -> Option<Vec<(Plist, Plist)>> {
        let dict = self.typed_dictionary()?;
        let (keys, values) = dict.to_vecs();
        Some(
            keys.into_iter()
                .map(Plist)
                .zip(values.into_iter().map(Plist))
                .collect(),
        )
    }

    /// The value under the string `key`, or `None` if absent or this is not a dictionary.
    #[cfg(test)]
    pub(crate) fn get(&self, key: &str) -> Option<Plist> {
        self.dictionary()?.get(&CFString::from_str(key))
    }

    /// The dictionary, for several lookups, or `None` if this is not a dictionary.
    pub(crate) fn dictionary(&self) -> Option<PlistDictionary> {
        self.typed_dictionary().map(PlistDictionary)
    }

    // The two casts below share one argument. `CFArray<T>` and `CFDictionary<K, V>` are the same
    // CF objects as the untyped `CFArray` and `CFDictionary`, with the invariant that every
    // element (key, value) is a valid `T` (`K`, `V`). By the `Plist` field invariant, everything
    // reachable from `self.0` is a property-list object that nothing mutates while `self` lives:
    // a CF object, hence a valid `CFType`, and the `Plist`s made from them keep the invariant.

    /// The array's elements, or `None` if this is not an array.
    pub(crate) fn elements(&self) -> Option<Vec<Plist>> {
        let array = self.0.downcast_ref::<CFArray>()?.retain();
        // SAFETY:
        // Operation: `CFRetained::cast_unchecked::<CFArray<CFType>>`.
        // Contract (objc2-core-foundation 0.3.2 `CFRetained::cast_unchecked`): the object must be
        // reinterpretable as `CFArray<CFType>`, and that type's invariants must hold.
        // Evidence:
        // - TYPE FACT: `array` is a `CFArray` (checked by `downcast_ref`, which compares CF type
        //   ids), and `CFArray` is `'static`, so no borrowed data is involved.
        // - INVARIANT (`Plist` field): every element is a valid `CFType` (the note above).
        // Postcondition: the result owns the +1 reference `retain` took.
        let array = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(array) };
        Some(array.to_vec().into_iter().map(Plist).collect())
    }

    fn typed_dictionary(&self) -> Option<CFRetained<CFDictionary<CFType, CFType>>> {
        let dict = self.0.downcast_ref::<CFDictionary>()?.retain();
        // SAFETY:
        // Operation: `CFRetained::cast_unchecked::<CFDictionary<CFType, CFType>>`.
        // Contract (objc2-core-foundation 0.3.2 `CFRetained::cast_unchecked`): the object must be
        // reinterpretable as `CFDictionary<CFType, CFType>`, and that type's invariants must hold.
        // Evidence:
        // - TYPE FACT: `dict` is a `CFDictionary` (checked by `downcast_ref`, which compares CF
        //   type ids), and `CFDictionary` is `'static`, so no borrowed data is involved.
        // - INVARIANT (`Plist` field): every key and value is a valid `CFType` (the note above).
        // Postcondition: the result owns the +1 reference `retain` took.
        Some(unsafe { CFRetained::cast_unchecked::<CFDictionary<CFType, CFType>>(dict) })
    }
}

/// A property-list dictionary, cast once for any number of lookups.
#[derive(Debug)]
pub(crate) struct PlistDictionary(
    // Every key and value is a property-list object nothing mutates: it was taken from a
    // `Plist`, whose invariant says so of everything reachable from it.
    CFRetained<CFDictionary<CFType, CFType>>,
);

impl PlistDictionary {
    /// The value under `key`, or `None` if absent.
    pub(crate) fn get(&self, key: &CFString) -> Option<Plist> {
        // The value is reachable from the `Plist` this came from, so it keeps the invariant.
        self.0.get(key).map(Plist)
    }
}

/// Builders for test and bench property lists. Each one keeps the `Plist` field invariant:
/// scalars are fresh `CFString`/`CFNumber`/`CFBoolean`/`CFDate` objects, and containers are new
/// immutable arrays and dictionaries (made with the CF-type callbacks) holding only other
/// `Plist`s.
#[cfg(any(test, feature = "__bench"))]
#[cfg_attr(not(test), allow(dead_code, reason = "the benches use some builders"))]
pub(crate) mod build {
    use objc2_core_foundation::{
        CFArray, CFBoolean, CFDate, CFDictionary, CFNumber, CFString, CFType, Type,
    };

    use super::Plist;

    pub(crate) fn string(s: &str) -> Plist {
        Plist(CFString::from_str(s).into())
    }

    pub(crate) fn int(n: i64) -> Plist {
        Plist(CFNumber::new_i64(n).into())
    }

    pub(crate) fn double(n: f64) -> Plist {
        Plist(CFNumber::new_f64(n).into())
    }

    pub(crate) fn boolean(b: bool) -> Plist {
        Plist(CFBoolean::new(b).retain().into())
    }

    pub(crate) fn date(absolute: f64) -> Plist {
        // CFDateCreate fails only on allocation failure; a string then stands in.
        CFDate::new(None, absolute).map_or_else(|| string("no date"), |d| Plist(d.into()))
    }

    pub(crate) fn array(items: &[Plist]) -> Plist {
        let refs: Vec<&CFType> = items.iter().map(|p| &*p.0).collect();
        let array = CFArray::from_objects(&refs);
        let array: &CFType = &array;
        Plist(array.retain())
    }

    pub(crate) fn dict(pairs: &[(Plist, Plist)]) -> Plist {
        let keys: Vec<&CFType> = pairs.iter().map(|(k, _)| &*k.0).collect();
        let values: Vec<&CFType> = pairs.iter().map(|(_, v)| &*v.0).collect();
        let dict = CFDictionary::from_slices(&keys, &values);
        let dict: &CFType = &dict;
        Plist(dict.retain())
    }

    /// A dictionary with string keys.
    pub(crate) fn object(pairs: Vec<(&str, Plist)>) -> Plist {
        let pairs: Vec<(Plist, Plist)> = pairs.into_iter().map(|(k, v)| (string(k), v)).collect();
        dict(&pairs)
    }
}

/// The dictionary one `IOPMAssertionCreateWithProperties` call sends: string keys, and each
/// [`Prop`] as a `CFString`, a `CFNumber` of `kCFNumberFloat64Type` (CF's name for
/// `kCFNumberDoubleType`) or a `CFNumber` of `kCFNumberSInt32Type` (for `kCFNumberIntType`).
/// The keys are `'static` and wrap their bytes without copying; the dictionary retains each key
/// and value, so no Rust-side list is needed.
pub(crate) fn properties_dictionary(
    props: &[(&'static str, Prop<'_>)],
) -> CFRetained<CFMutableDictionary<CFString, CFType>> {
    let dict = CFMutableDictionary::<CFString, CFType>::with_capacity(props.len());
    for (key, value) in props {
        dict.add(&CFString::from_static_str(key), &cf_value(value));
    }
    dict
}

pub(crate) fn cf_value(prop: &Prop<'_>) -> CFRetained<CFType> {
    match prop {
        Prop::Str(s) => CFString::from_str(s).into(),
        Prop::F64(n) => CFNumber::new_f64(*n).into(),
        Prop::I32(n) => CFNumber::new_i32(*n).into(),
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::CFNumberType;

    use super::*;

    #[test]
    fn properties_dictionary_has_apples_cf_types() {
        let dict = properties_dictionary(&[
            ("AssertName", Prop::Str("n")),
            ("TimeoutSeconds", Prop::F64(2.9)),
            ("AssertionOnBehalfOfPID", Prop::I32(99)),
        ]);
        assert_eq!(dict.len(), 3);
        let get = |k: &str| dict.get(&CFString::from_str(k)).unwrap();
        assert_eq!(
            get("AssertName")
                .downcast_ref::<CFString>()
                .unwrap()
                .to_string(),
            "n"
        );
        let timeout = get("TimeoutSeconds");
        let timeout = timeout.downcast_ref::<CFNumber>().unwrap();
        assert_eq!(timeout.r#type(), CFNumberType::Float64Type);
        assert_eq!(timeout.as_f64(), Some(2.9));
        let pid = get("AssertionOnBehalfOfPID");
        let pid = pid.downcast_ref::<CFNumber>().unwrap();
        assert_eq!(pid.r#type(), CFNumberType::SInt32Type);
        assert_eq!(pid.as_i32(), Some(99));
    }

    #[test]
    fn plist_navigation() {
        let p = build::object(vec![
            ("a", build::array(&[build::int(1), build::string("x")])),
            ("b", build::boolean(true)),
        ]);
        assert_eq!(p.entries().unwrap().len(), 2);
        let a = p.get("a").unwrap().elements().unwrap();
        assert_eq!(a[0].as_type::<CFNumber>().unwrap().as_i32(), Some(1));
        assert_eq!(a[1].as_type::<CFString>().unwrap().to_string(), "x");
        assert!(p.get("missing").is_none());
        assert!(p.elements().is_none());
        assert!(a[0].entries().is_none());
        assert!(a[0].get("a").is_none());
    }
}
