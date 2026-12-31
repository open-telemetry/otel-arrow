// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::str::CharIndices;

use arrow::buffer::Buffer;
use otel_arrow_contrib_data_engine_expressions::*;

use crate::*;

#[derive(Debug, Clone)]
pub enum StringValueOrRef<'a> {
    Empty,
    Ref(&'a str),
    Buffer(Utf8Buffer),
    Owned(Rc<String>),
    Slice(StringValueOrRefSlice<'a>),
}

impl StringValueOrRef<'_> {
    pub fn new_owned(value: String) -> StringValueOrRef<'static> {
        StringValueOrRef::Owned(value.into())
    }

    pub fn new_utf8(buffer: Buffer) -> StringValueOrRef<'static> {
        assert!(std::str::from_utf8(&buffer).is_ok(), "invalid UTF-8");
        StringValueOrRef::Buffer(Utf8Buffer { buffer })
    }

    /// # Safety
    ///
    /// The bytes passed in must be valid UTF-8.
    pub unsafe fn new_utf8_unvalidated(buffer: Buffer) -> StringValueOrRef<'static> {
        // Note: Debug assert here exists as a sanity check not enforcement
        debug_assert!(std::str::from_utf8(&buffer).is_ok(), "invalid UTF-8");
        StringValueOrRef::Buffer(Utf8Buffer { buffer })
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        match self {
            StringValueOrRef::Empty => 0,
            StringValueOrRef::Ref(s) => s.len(),
            StringValueOrRef::Buffer(b) => b.buffer.len(),
            StringValueOrRef::Owned(s) => s.len(),
            StringValueOrRef::Slice(s) => s.len(),
        }
    }

    pub fn char_len(&self) -> usize {
        match self {
            StringValueOrRef::Empty => 0,
            StringValueOrRef::Ref(s) => s.chars().count(),
            StringValueOrRef::Buffer(b) => unsafe { std::str::from_utf8_unchecked(&b.buffer) }
                .chars()
                .count(),
            StringValueOrRef::Owned(s) => s.chars().count(),
            StringValueOrRef::Slice(s) => s.char_len(),
        }
    }

    pub fn char_indices(&self) -> CharIndices<'_> {
        match self {
            StringValueOrRef::Empty => "".char_indices(),
            StringValueOrRef::Ref(s) => s.char_indices(),
            StringValueOrRef::Buffer(b) => {
                unsafe { std::str::from_utf8_unchecked(&b.buffer) }.char_indices()
            }
            StringValueOrRef::Owned(s) => s.char_indices(),
            StringValueOrRef::Slice(s) => s.char_indices(),
        }
    }

    pub fn append_to(self, value: &mut String) {
        match self {
            StringValueOrRef::Empty => {}
            StringValueOrRef::Ref(s) => value.push_str(s),
            StringValueOrRef::Buffer(b) => {
                value.push_str(unsafe { std::str::from_utf8_unchecked(&b.buffer) })
            }
            StringValueOrRef::Owned(s) => value.push_str(&s),
            StringValueOrRef::Slice(s) => s.append_to(value),
        }
    }
}

impl<'a> StringValueOrRef<'a> {
    pub fn new_ref(value: &'a str) -> StringValueOrRef<'a> {
        StringValueOrRef::Ref(value)
    }

    /// Slices by Unicode scalar values, returning the character count if the start is invalid.
    pub(crate) fn slice(self, start: usize, length: Option<usize>) -> Result<Self, usize> {
        if self.is_empty() {
            return Err(0);
        }
        if start == 0 && length.is_none() {
            return Ok(self);
        }
        let mut chars = self.char_indices();
        let skipped = chars.by_ref().take(start).count();
        let Some((byte_start, first)) = chars.next() else {
            return Err(skipped);
        };
        let length = length.unwrap_or(usize::MAX);
        if length == 0 {
            return Ok(Self::Empty);
        }
        let mut char_len = 1;
        let mut byte_end = byte_start + first.len_utf8();
        for (index, ch) in chars.take(length - 1) {
            char_len += 1;
            byte_end = index + ch.len_utf8();
        }

        if byte_start == 0 && byte_end == self.len() {
            return Ok(self);
        }
        Ok(match self {
            Self::Ref(value) => Self::Ref(&value[byte_start..byte_end]),
            // The bounds come from char_indices, so the buffer slice remains UTF-8.
            Self::Buffer(value) => unsafe {
                Self::new_utf8_unvalidated(
                    value
                        .buffer
                        .slice_with_length(byte_start, byte_end - byte_start),
                )
            },
            Self::Owned(value) => Self::Slice(StringValueOrRefSlice {
                value: Self::Owned(value).into(),
                byte_start_inclusive: byte_start,
                byte_end_exclusive: byte_end,
                char_len,
            }),
            Self::Slice(value) => Self::Slice(StringValueOrRefSlice {
                value: value.value,
                byte_start_inclusive: value.byte_start_inclusive + byte_start,
                byte_end_exclusive: value.byte_start_inclusive + byte_end,
                char_len,
            }),
            Self::Empty => unreachable!("empty strings were rejected"),
        })
    }
}

impl AsRef<str> for StringValueOrRef<'_> {
    fn as_ref(&self) -> &str {
        match self {
            StringValueOrRef::Empty => "",
            StringValueOrRef::Ref(s) => s,
            StringValueOrRef::Buffer(b) => unsafe { std::str::from_utf8_unchecked(&b.buffer) },
            StringValueOrRef::Owned(s) => s,
            StringValueOrRef::Slice(s) => s.get_value(),
        }
    }
}

impl<'a> From<&ValueOrRef<'a>> for StringValueOrRef<'a> {
    fn from(value: &ValueOrRef<'a>) -> Self {
        match value {
            ValueOrRef::Null => StringValueOrRef::Empty,
            ValueOrRef::String(s) => s.clone(),
            v => StringValueOrRef::Owned(Rc::new(v.to_value().convert_to_string().into())),
        }
    }
}

impl From<StringValueOrRef<'_>> for String {
    fn from(value: StringValueOrRef) -> Self {
        match value {
            StringValueOrRef::Empty => String::new(),
            StringValueOrRef::Ref(s) => s.into(),
            StringValueOrRef::Buffer(b) => {
                unsafe { std::str::from_utf8_unchecked(&b.buffer) }.into()
            }
            StringValueOrRef::Owned(s) => match Rc::try_unwrap(s) {
                Ok(s) => s,
                Err(o) => (*o).clone(),
            },
            StringValueOrRef::Slice(s) => {
                let mut v = String::with_capacity(s.len());
                s.append_to(&mut v);
                v
            }
        }
    }
}

impl Hash for StringValueOrRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.get_value().hash(state);
    }
}

impl PartialEq for StringValueOrRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.get_value() == other.get_value()
    }
}

impl Eq for StringValueOrRef<'_> {}

#[derive(Debug, Clone)]
pub struct Utf8Buffer {
    pub(crate) buffer: Buffer,
}

#[derive(Debug, Clone)]
pub struct StringValueOrRefSlice<'a> {
    value: Box<StringValueOrRef<'a>>,
    byte_start_inclusive: usize,
    byte_end_exclusive: usize,
    char_len: usize,
}

impl StringValueOrRefSlice<'_> {
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        self.byte_end_exclusive - self.byte_start_inclusive
    }

    pub fn char_len(&self) -> usize {
        self.char_len
    }

    pub fn char_indices(&self) -> CharIndices<'_> {
        self.get_value().char_indices()
    }

    pub fn append_to(self, value: &mut String) {
        value.push_str(self.get_value());
    }
}

impl StringValue for StringValueOrRefSlice<'_> {
    fn get_value(&self) -> &str {
        let value = self.value.get_value();

        &value[self.byte_start_inclusive..self.byte_end_exclusive]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use arrow::buffer::Buffer;

    use super::*;

    fn hash(value: &StringValueOrRef<'_>) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    /// Scenario: Equivalent text is stored as an empty, borrowed, Arrow-buffered, or owned value.
    /// Guarantees: All representations report consistent byte and character lengths and convert to the same text.
    #[test]
    fn string_representations_have_consistent_behavior() {
        let values = [
            StringValueOrRef::Empty,
            StringValueOrRef::new_ref(""),
            StringValueOrRef::new_utf8(Buffer::from("".as_bytes())),
            StringValueOrRef::new_owned(String::new()),
        ];

        for value in values {
            assert!(value.is_empty());
            assert_eq!(value.len(), 0);
            assert_eq!(value.char_len(), 0);
            assert_eq!(String::from(value), "");
        }

        let text = "h\u{e9}llo";
        let values = [
            StringValueOrRef::new_ref(text),
            StringValueOrRef::new_utf8(Buffer::from(text.as_bytes())),
            StringValueOrRef::new_owned(text.to_string()),
        ];

        for value in values {
            assert_eq!(value.len(), 6);
            assert_eq!(value.char_len(), 5);
            assert_eq!(value.char_indices().collect::<Vec<_>>()[1], (1, '\u{e9}'));
            assert_eq!(String::from(value), text);
        }
    }

    /// Scenario: Identical text uses borrowed, Arrow-buffered, owned, and sliced representations.
    /// Guarantees: Equality, hashing, string access, appending, and ownership conversion are representation-independent.
    #[test]
    fn string_equality_hash_and_conversion_are_representation_independent() {
        let expected = StringValueOrRef::new_ref("otel");
        let values = [
            StringValueOrRef::new_ref("otel"),
            StringValueOrRef::new_utf8(Buffer::from("otel".as_bytes())),
            StringValueOrRef::new_owned("otel".to_string()),
            StringValueOrRef::Slice(StringValueOrRefSlice {
                value: Box::new(StringValueOrRef::new_ref("xotelz")),
                byte_start_inclusive: 1,
                byte_end_exclusive: 5,
                char_len: 4,
            }),
        ];

        for value in values {
            assert_eq!(value, expected);
            assert_eq!(hash(&value), hash(&expected));
            assert_eq!(value.as_ref(), "otel");

            let mut appended = String::from("prefix:");
            value.clone().append_to(&mut appended);
            assert_eq!(appended, "prefix:otel");
            assert_eq!(String::from(value), "otel");
        }
    }

    /// Scenario: Owned text is converted while another Rc reference remains, and non-string values are stringified.
    /// Guarantees: Shared ownership conversion copies safely and ValueOrRef conversion preserves null, string, and integer semantics.
    #[test]
    fn string_conversion_handles_shared_ownership_and_value_types() {
        let owned = StringValueOrRef::new_owned("shared".to_string());
        let retained = owned.clone();

        assert_eq!(String::from(owned), "shared");
        assert_eq!(retained.as_ref(), "shared");

        assert!(StringValueOrRef::from(&ValueOrRef::Null).is_empty());

        let borrowed = ValueOrRef::String(StringValueOrRef::new_ref("borrowed"));
        assert_eq!(StringValueOrRef::from(&borrowed).as_ref(), "borrowed");

        let integer = ValueOrRef::Integer(42);
        assert_eq!(StringValueOrRef::from(&integer).as_ref(), "42");
    }

    /// Scenario: A slice spans multiple variable-width UTF-8 characters inside an owned string.
    /// Guarantees: Slice access, character indexes, and append operations remain relative to the slice.
    #[test]
    fn string_slice_handles_variable_width_characters() {
        let slice = StringValueOrRefSlice {
            value: Box::new(StringValueOrRef::new_owned("a\u{e9}\u{65e5}z".to_string())),
            byte_start_inclusive: 1,
            byte_end_exclusive: 6,
            char_len: 2,
        };

        assert!(!slice.is_empty());
        assert_eq!(slice.len(), 5);
        assert_eq!(slice.char_len(), 2);
        assert_eq!(slice.get_value(), "\u{e9}\u{65e5}");
        assert_eq!(
            slice.char_indices().collect::<Vec<_>>(),
            vec![(0, '\u{e9}'), (2, '\u{65e5}')]
        );

        let mut output = String::from("prefix:");
        slice.append_to(&mut output);
        assert_eq!(output, "prefix:\u{e9}\u{65e5}");
    }

    /// Scenario: Empty slices are taken at the beginning, middle, and end of a UTF-8 string.
    /// Guarantees: Character iteration is empty and appending preserves the destination at every valid boundary.
    #[test]
    fn empty_string_slices_have_no_characters_to_append() {
        for byte_index in [0, 1, 3, 6] {
            let slice = StringValueOrRefSlice {
                value: Box::new(StringValueOrRef::new_ref("a\u{e9}\u{65e5}")),
                byte_start_inclusive: byte_index,
                byte_end_exclusive: byte_index,
                char_len: 0,
            };

            assert!(slice.is_empty());
            assert_eq!(slice.char_indices().collect::<Vec<_>>(), vec![]);

            let mut output = String::from("existing");
            slice.append_to(&mut output);
            assert_eq!(output, "existing");
        }
    }

    /// Scenario: The same interior UTF-8 slice is backed by borrowed, Arrow-buffered, owned, and sliced values.
    /// Guarantees: Character indexes remain byte-relative to the outer slice and appending produces identical text.
    #[test]
    fn string_slice_behavior_is_consistent_across_backing_values() {
        let text = "a\u{e9}\u{65e5}z";
        let nested = StringValueOrRefSlice {
            value: Box::new(StringValueOrRef::new_ref(text)),
            byte_start_inclusive: 0,
            byte_end_exclusive: text.len(),
            char_len: 4,
        };
        let values = [
            StringValueOrRef::new_ref(text),
            StringValueOrRef::new_utf8(Buffer::from(text.as_bytes())),
            StringValueOrRef::new_owned(text.to_string()),
            StringValueOrRef::Slice(nested),
        ];

        for value in values {
            let slice = StringValueOrRefSlice {
                value: Box::new(value),
                byte_start_inclusive: 1,
                byte_end_exclusive: 6,
                char_len: 2,
            };

            assert_eq!(
                slice.char_indices().collect::<Vec<_>>(),
                vec![(0, '\u{e9}'), (2, '\u{65e5}')]
            );

            let mut output = String::from("prefix:");
            slice.append_to(&mut output);
            assert_eq!(output, "prefix:\u{e9}\u{65e5}");
        }
    }

    /// Scenario: A slice selects one multibyte character from another non-zero-offset slice.
    /// Guarantees: Nested character indexes reset to zero and appending excludes both inner-slice neighbors.
    #[test]
    fn nested_string_slice_indices_are_relative_to_outer_slice() {
        let inner = StringValueOrRefSlice {
            value: Box::new(StringValueOrRef::new_ref("x\u{e9}\u{65e5}y")),
            byte_start_inclusive: 1,
            byte_end_exclusive: 6,
            char_len: 2,
        };
        let outer = StringValueOrRefSlice {
            value: Box::new(StringValueOrRef::Slice(inner)),
            byte_start_inclusive: 2,
            byte_end_exclusive: 5,
            char_len: 1,
        };

        assert_eq!(
            outer.char_indices().collect::<Vec<_>>(),
            vec![(0, '\u{65e5}')]
        );

        let mut output = String::from("prefix:");
        outer.append_to(&mut output);
        assert_eq!(output, "prefix:\u{65e5}");
    }

    /// Scenario: An Arrow buffer contains bytes that are not valid UTF-8.
    /// Guarantees: The checked constructor rejects invalid text before it can be exposed as a string.
    #[test]
    #[should_panic(expected = "invalid UTF-8")]
    fn checked_utf8_constructor_rejects_invalid_bytes() {
        let _ = StringValueOrRef::new_utf8(Buffer::from(vec![0xff]));
    }
}
