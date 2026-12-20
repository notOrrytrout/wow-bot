use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NonEmptyText(String);

impl TryFrom<String> for NonEmptyText {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value).ok_or("text cannot be empty or whitespace-only")
    }
}

/// Return a trimmed, lowercase form for case-insensitive name matching.
pub fn normalize_name(value: &str) -> String {
    value.trim().to_lowercase()
}

impl NonEmptyText {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

pub fn valid_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deserializing_text_preserves_the_nonempty_invariant_and_wire_shape() {
        use serde::de::value::{Error, StrDeserializer};
        for bad in ["", "   ", "\n\t"] {
            assert!(NonEmptyText::deserialize(StrDeserializer::<Error>::new(bad)).is_err());
        }
        let good = NonEmptyText::deserialize(StrDeserializer::<Error>::new("  words ")).unwrap();
        assert_eq!(good.as_str(), "  words ");
    }

    #[test]
    fn utf8_truncation_preserves_boundary() {
        let s = "ab😀cd";
        assert_eq!(truncate_utf8(s, 5), "ab");
        assert_eq!(truncate_utf8(s, 6), "ab😀");
    }
    #[test]
    fn identifier_grammar_is_stable() {
        assert!(valid_identifier("bot_1-a"));
        assert!(!valid_identifier("1bot"));
        assert!(!valid_identifier("bot space"));
    }

    #[test]
    fn name_normalization_trims_and_lowercases() {
        assert_eq!(normalize_name("  Iron Ore "), "iron ore");
    }
}
