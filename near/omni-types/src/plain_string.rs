use std::fmt;
use std::io;
use std::ops::Deref;
use std::str::FromStr;

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::serde::{Deserialize, Serialize};
use near_sdk::BoundedString;

use crate::errors::TypesError;

/// Returns `true` for bytes that `serde_json` emits verbatim inside a string literal.
///
/// Printable ASCII minus `"` and `\` — exactly the bytes that are neither escaped as a
/// two-character sequence (`\"`, `\\`, `\n`, …) nor as a six-character `\u00XX` escape.
/// A string made only of these bytes JSON-encodes to its own byte length plus the two
/// surrounding quotes, which is what makes [`PlainString`]'s log bound tight.
const fn is_json_plain(b: u8) -> bool {
    b >= 0x20 && b <= 0x7E && b != b'"' && b != b'\\'
}

/// [`BoundedString`] additionally restricted to characters that JSON never escapes.
///
/// [`BoundedString`] bounds the *input* length, but a string of `MAX` control characters
/// JSON-encodes to `6 * MAX + 2` bytes, so a generous input bound still implies a huge log
/// bound. `PlainString` rejects anything outside printable ASCII (and `"`/`\`), pinning the
/// JSON expansion factor at exactly 1 — so its log bound is `MAX + 2`.
///
/// Use it for identifiers drawn from a known alphabet: base58/bech32 chain addresses,
/// hex transaction hashes. Use [`BoundedString`] for free-form user payloads.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, BorshSerialize,
)]
#[serde(transparent)]
pub struct PlainString<const MAX: usize>(BoundedString<MAX>);

impl<const MAX: usize> PlainString<MAX> {
    pub const MAX_LEN: usize = MAX;

    pub fn new(s: impl Into<String>) -> Result<Self, TypesError> {
        let s = BoundedString::new(s).map_err(|_| TypesError::StringTooLong)?;
        Self::from_bounded(s)
    }

    fn from_bounded(s: BoundedString<MAX>) -> Result<Self, TypesError> {
        if !s.bytes().all(is_json_plain) {
            return Err(TypesError::NonPlainString);
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl<const MAX: usize> Deref for PlainString<MAX> {
    type Target = str;

    fn deref(&self) -> &str {
        self.0.as_str()
    }
}

impl<const MAX: usize> fmt::Display for PlainString<MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<const MAX: usize> AsRef<str> for PlainString<MAX> {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl<const MAX: usize> From<PlainString<MAX>> for String {
    fn from(value: PlainString<MAX>) -> Self {
        value.0.into_inner()
    }
}

impl<const MAX: usize> FromStr for PlainString<MAX> {
    type Err = TypesError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl<const MAX: usize> PartialEq<str> for PlainString<MAX> {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl<const MAX: usize> PartialEq<&str> for PlainString<MAX> {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl<const MAX: usize> PartialEq<String> for PlainString<MAX> {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for PlainString<MAX> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = <BoundedString<MAX> as Deserialize>::deserialize(deserializer)?;
        Self::from_bounded(s).map_err(serde::de::Error::custom)
    }
}

impl<const MAX: usize> BorshDeserialize for PlainString<MAX> {
    fn deserialize_reader<R: io::Read>(reader: &mut R) -> io::Result<Self> {
        let s = BoundedString::<MAX>::deserialize_reader(reader)?;
        Self::from_bounded(s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}

/// Schema impls delegate to `String`, so ABI generation produces exactly the schema it did
/// before these fields were bounded. `BorshSchema` is gated on non-wasm to match what
/// `#[near]` emits.
impl<const MAX: usize> schemars::JsonSchema for PlainString<MAX> {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        <String as schemars::JsonSchema>::schema_name()
    }

    fn json_schema(gen: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        <String as schemars::JsonSchema>::json_schema(gen)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<const MAX: usize> borsh::BorshSchema for PlainString<MAX> {
    fn declaration() -> borsh::schema::Declaration {
        <String as borsh::BorshSchema>::declaration()
    }

    fn add_definitions_recursively(
        definitions: &mut std::collections::BTreeMap<
            borsh::schema::Declaration,
            borsh::schema::Definition,
        >,
    ) {
        <String as borsh::BorshSchema>::add_definitions_recursively(definitions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Ps8 = PlainString<8>;

    #[test]
    fn plain_string_accepts_printable_ascii() {
        assert_eq!(Ps8::new("abc-123").unwrap().as_str(), "abc-123");
        assert_eq!(Ps8::new("12345678").unwrap().as_str(), "12345678");
        assert_eq!(Ps8::new("").unwrap().as_str(), "");
    }

    #[test]
    fn plain_string_rejects_escaped_and_oversize() {
        assert_eq!(Ps8::new("a\"b").unwrap_err(), TypesError::NonPlainString);
        assert_eq!(Ps8::new("a\\b").unwrap_err(), TypesError::NonPlainString);
        assert_eq!(Ps8::new("a\nb").unwrap_err(), TypesError::NonPlainString);
        assert_eq!(Ps8::new("a\u{1}b").unwrap_err(), TypesError::NonPlainString);
        assert_eq!(Ps8::new("é").unwrap_err(), TypesError::NonPlainString);
        assert_eq!(
            Ps8::new("123456789").unwrap_err(),
            TypesError::StringTooLong
        );
    }

    #[test]
    fn plain_string_json_roundtrips_and_enforces_limit() {
        let ps = Ps8::new("abc").unwrap();
        let json = near_sdk::serde_json::to_string(&ps).unwrap();
        assert_eq!(json, "\"abc\"");
        assert_eq!(near_sdk::serde_json::from_str::<Ps8>(&json).unwrap(), ps);

        let err = near_sdk::serde_json::from_str::<Ps8>("\"123456789\"").unwrap_err();
        assert!(err.to_string().contains("ERR_TOO_LONG"), "{err}");
        let err = near_sdk::serde_json::from_str::<Ps8>("\"a\\nb\"").unwrap_err();
        assert!(err.to_string().contains("ERR_NON_PLAIN_STRING"), "{err}");
    }

    #[test]
    fn plain_string_borsh_roundtrips_and_enforces_limit() {
        let ps = Ps8::new("abc").unwrap();
        let bytes = borsh::to_vec(&ps).unwrap();
        assert_eq!(bytes, borsh::to_vec("abc").unwrap());
        assert_eq!(borsh::from_slice::<Ps8>(&bytes).unwrap(), ps);

        let oversized = borsh::to_vec("123456789").unwrap();
        assert!(borsh::from_slice::<Ps8>(&oversized).is_err());
        let escaped = borsh::to_vec("a\nb").unwrap();
        assert!(borsh::from_slice::<Ps8>(&escaped).is_err());
    }

    /// The property [`PlainString`]'s log bound rests on: JSON encoding never expands it.
    #[test]
    fn plain_string_json_never_expands() {
        for b in 0x20u8..=0x7E {
            if b == b'"' || b == b'\\' {
                continue;
            }
            let s = PlainString::<8>::new(String::from(b as char)).unwrap();
            let json = near_sdk::serde_json::to_string(&s).unwrap();
            assert_eq!(json.len(), s.len() + 2, "byte {b:#04x} expanded under JSON");
        }
    }
}
