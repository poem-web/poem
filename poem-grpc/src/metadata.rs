//! Metadata related types

use std::{slice::Split, str::FromStr};

use base64::{
    alphabet,
    engine::{
        DecodePaddingMode, Engine,
        general_purpose::{GeneralPurpose, NO_PAD},
    },
};
use http::HeaderName;
use poem::http::{HeaderMap, HeaderValue};

/// The encoding of binary values: sent without padding, and accepted with or
/// without it, as the gRPC spec requires.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    NO_PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The encoded values joined in a binary header.
type BinaryValues<'a> = Split<'a, u8, fn(&u8) -> bool>;

/// Splits the value of a binary header into its encoded values, since a peer
/// or proxy may join several with `,`.
fn split_binary_value(value: &HeaderValue) -> BinaryValues<'_> {
    value.as_bytes().split(|byte| *byte == b',')
}

fn decode_binary_value(value: &[u8]) -> Option<Vec<u8>> {
    BASE64.decode(value.trim_ascii()).ok()
}

/// A metadata map
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub(crate) headers: HeaderMap,
}

impl Metadata {
    /// Create an new `Metadata`
    #[inline]
    pub fn new() -> Self {
        Self {
            headers: Default::default(),
        }
    }

    /// Create an empty `Metadata` with the specified capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            headers: HeaderMap::with_capacity(capacity),
        }
    }

    /// Returns the number of entries stored in the map.
    #[inline]
    pub fn len(&self) -> usize {
        self.headers.len()
    }

    /// Returns the number of keys stored in the metadata.
    #[inline]
    pub fn keys_len(&self) -> usize {
        self.headers.keys_len()
    }

    /// Returns `true` if the metadata contains no elements.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }

    /// Clears the metadata, removing all entries.
    #[inline]
    pub fn clear(&mut self) {
        self.headers.clear();
    }

    /// Returns the number of entries the map can hold without reallocating.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.headers.capacity()
    }

    /// Reserves capacity for at least additional more entries to be inserted
    /// into the `Metadata`.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.headers.reserve(additional);
    }

    /// Returns a reference to the ascii value associated with the key.
    pub fn get(&self, key: impl AsRef<str>) -> Option<&str> {
        self.headers
            .get(key.as_ref())
            .and_then(|value| value.to_str().ok())
    }

    /// Returns a decoded binary value associated with the key.
    pub fn get_bin(&self, key: impl AsRef<str>) -> Option<Vec<u8>> {
        self.headers
            .get(format!("{}-bin", key.as_ref()))
            .and_then(|value| split_binary_value(value).next())
            .and_then(decode_binary_value)
    }

    /// Returns a view of all ascii values associated with a key.
    #[inline]
    pub fn get_all(&self, key: impl AsRef<str>) -> GetAll<'_> {
        GetAll {
            iter: self.headers.get_all(key.as_ref()).into_iter(),
        }
    }

    /// Returns a view of all binary values associated with a key.
    #[inline]
    pub fn get_bin_all(&self, key: impl AsRef<str>) -> GetBinaryAll<'_> {
        GetBinaryAll {
            iter: self
                .headers
                .get_all(format!("{}-bin", key.as_ref()))
                .into_iter(),
            joined: None,
        }
    }

    /// Returns `true` if the metadata contains a ascii value for the specified
    /// key.
    #[inline]
    pub fn contains_key(&self, key: impl AsRef<str>) -> bool {
        self.headers.contains_key(key.as_ref())
    }

    /// Returns `true` if the metadata contains a ascii value for the specified
    /// key.
    #[inline]
    pub fn contains_bin_key(&self, key: impl AsRef<str>) -> bool {
        self.headers.contains_key(format!("{}-bin", key.as_ref()))
    }

    /// Appends a ascii entry into the metadata.
    pub fn append(&mut self, key: impl AsRef<str>, value: impl Into<String>) {
        self.headers.append(
            HeaderName::from_str(key.as_ref()).expect("valid name"),
            HeaderValue::from_maybe_shared(value.into()).expect("valid value"),
        );
    }

    /// Appends a binary entry into the metadata.
    pub fn append_bin(&mut self, key: impl AsRef<str>, value: impl AsRef<[u8]>) {
        self.headers.append(
            HeaderName::from_str(&format!("{}-bin", key.as_ref())).expect("valid name"),
            HeaderValue::from_maybe_shared(BASE64.encode(value)).expect("valid value"),
        );
    }

    /// Inserts a ascii entry into the metadata.
    pub fn insert(&mut self, key: impl AsRef<str>, value: impl Into<String>) {
        self.headers.insert(
            HeaderName::from_str(key.as_ref()).expect("valid name"),
            HeaderValue::from_maybe_shared(value.into()).expect("valid value"),
        );
    }

    /// Inserts a binary entry into the metadata.
    pub fn insert_bin(&mut self, key: impl AsRef<str>, value: impl AsRef<[u8]>) {
        self.headers.insert(
            HeaderName::from_str(&format!("{}-bin", key.as_ref())).expect("valid name"),
            HeaderValue::from_maybe_shared(BASE64.encode(value)).expect("valid value"),
        );
    }
}

/// A view to all ascii values stored in a single entry.
pub struct GetAll<'a> {
    iter: poem::http::header::ValueIter<'a, HeaderValue>,
}

impl<'a> Iterator for GetAll<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        for value in &mut self.iter {
            if let Ok(value) = value.to_str() {
                return Some(value);
            }
        }
        None
    }
}

/// A view to all binary values stored in a single entry.
pub struct GetBinaryAll<'a> {
    iter: poem::http::header::ValueIter<'a, HeaderValue>,
    /// The rest of the values joined in the current header.
    joined: Option<BinaryValues<'a>>,
}

impl Iterator for GetBinaryAll<'_> {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(joined) = &mut self.joined
                && let Some(value) = joined.find_map(decode_binary_value)
            {
                return Some(value);
            }
            self.joined = Some(split_binary_value(self.iter.next()?));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(values: &[&'static str]) -> Metadata {
        let mut metadata = Metadata::new();
        for value in values {
            metadata.append("x-raw-bin", *value);
        }
        metadata
    }

    fn all(metadata: &Metadata) -> Vec<Vec<u8>> {
        metadata.get_bin_all("x-raw").collect()
    }

    #[test]
    fn binary_values() {
        let mut metadata = Metadata::new();
        for value in [&b"a"[..], b"", b"ab", b"abc"] {
            metadata.append_bin("x-raw", value);
        }
        // Sent without padding, as the gRPC spec recommends.
        assert_eq!(metadata.get("x-raw-bin"), Some("YQ"));
        assert_eq!(metadata.get_bin("x-raw"), Some(b"a".to_vec()));
        assert_eq!(all(&metadata), [&b"a"[..], b"", b"ab", b"abc"]);
        assert_eq!(metadata.get_bin("x-other"), None);
    }

    #[test]
    fn padded_binary_values() {
        let metadata = metadata(&["YQ==", "YWI=", "YWJj"]);
        assert_eq!(metadata.get_bin("x-raw"), Some(b"a".to_vec()));
        assert_eq!(all(&metadata), [&b"a"[..], b"ab", b"abc"]);
    }

    /// Several values of a key may arrive joined into one header.
    #[test]
    fn joined_binary_values() {
        let metadata = metadata(&["YQ==,YWI, YWJj", "YQ"]);
        assert_eq!(metadata.get_bin("x-raw"), Some(b"a".to_vec()));
        assert_eq!(all(&metadata), [&b"a"[..], b"ab", b"abc", b"a"]);
    }

    #[test]
    fn invalid_binary_values() {
        let metadata = metadata(&["!,YQ", "?", "YWI"]);
        assert_eq!(metadata.get_bin("x-raw"), None);
        assert_eq!(all(&metadata), [&b"a"[..], b"ab"]);
    }
}
