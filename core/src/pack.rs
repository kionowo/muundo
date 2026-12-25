//! A compact binary form of what serde writes, for the parse cache.
//!
//! Every value is written as JSON would write it — a structure as a map of
//! its field names, an enum variant by its name, `None` as null — so a type
//! reads back from it exactly as it reads back from JSON, through the same
//! `Deserialize`. Three things differ, and make it several times quicker to
//! read: each distinct string is written once and then named by its number,
//! numbers are binary, and nothing has to be unescaped.
//!
//! Each value starts with a tag byte. Strings are numbered in the order they
//! first appear; a sequence and a map run until an end tag, so neither needs
//! its length in advance.

use std::collections::HashMap;
use std::fmt;

use serde::de::{self, DeserializeSeed, IntoDeserializer, Visitor};
use serde::ser::{self, Serialize};

const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
/// A number of zero or more, as a varint.
const UNSIGNED: u8 = 3;
/// A negative number `n`, as the varint of `-(n + 1)`.
const NEGATIVE: u8 = 4;
const FLOAT: u8 = 5;
/// A string not seen before: its length, then its bytes.
const NEW_STRING: u8 = 6;
/// A string seen before, by number.
const SEEN_STRING: u8 = 7;
const SEQ: u8 = 8;
const MAP: u8 = 9;
const END: u8 = 10;

/// What went wrong writing or reading.
#[derive(Debug)]
pub(crate) struct Error(String);

impl fmt::Display for Error {
    /// The message as it was raised.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// A message from the type being written or read.
macro_rules! error_from_a_message {
    ($($side:ident),*) => {$(
        impl $side::Error for Error {
            fn custom<T: fmt::Display>(msg: T) -> Self {
                Error(msg.to_string())
            }
        }
    )*};
}
error_from_a_message!(ser, de);

type Result<T> = std::result::Result<T, Error>;

/// `value`, packed.
pub(crate) fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    let mut packer = Packer {
        bytes: Vec::new(),
        strings: HashMap::default(),
    };
    value.serialize(&mut packer)?;
    Ok(packer.bytes)
}

/// A value read back from `bytes`, which must hold it and nothing else.
pub(crate) fn from_slice<'de, T: de::Deserialize<'de>>(bytes: &'de [u8]) -> Result<T> {
    let mut unpacker = Unpacker {
        bytes,
        strings: Vec::new(),
    };
    let value = T::deserialize(&mut unpacker)?;
    if unpacker.bytes.is_empty() {
        Ok(value)
    } else {
        Err(Error("bytes after the value".into()))
    }
}

/// Writes values into `bytes`.
struct Packer {
    bytes: Vec<u8>,
    /// The number of each string already written.
    strings: HashMap<Box<str>, u32, foldhash::fast::RandomState>,
}

impl Packer {
    /// A number, seven bits a byte.
    fn var(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.bytes.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.bytes.push(v as u8);
    }

    /// A tag, then a number.
    fn tagged(&mut self, tag: u8, v: u64) {
        self.bytes.push(tag);
        self.var(v);
    }

    /// A string: its number if it was written before, else itself.
    fn string(&mut self, s: &str) {
        if let Some(&n) = self.strings.get(s) {
            self.tagged(SEEN_STRING, u64::from(n));
            return;
        }
        let n = self.strings.len() as u32;
        self.strings.insert(s.into(), n);
        self.tagged(NEW_STRING, s.len() as u64);
        self.bytes.extend_from_slice(s.as_bytes());
    }

    /// A whole number, by its sign.
    fn signed(&mut self, v: i64) {
        if v >= 0 {
            self.tagged(UNSIGNED, v as u64);
        } else {
            self.tagged(NEGATIVE, !(v as u64));
        }
    }

    /// Eight bytes, or null where JSON would write null.
    fn float(&mut self, v: f64) {
        // JSON has no NaN and no infinity, and serde_json writes them null.
        if v.is_finite() {
            self.bytes.push(FLOAT);
            self.bytes.extend_from_slice(&v.to_le_bytes());
        } else {
            self.bytes.push(NULL);
        }
    }

    /// `{variant: ...}`, the form JSON gives a variant that holds something.
    fn variant(&mut self, variant: &str) {
        self.bytes.push(MAP);
        self.string(variant);
    }
}

impl<'a> ser::Serializer for &'a mut Packer {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;

    /// A truth value.
    fn serialize_bool(self, v: bool) -> Result<()> {
        self.bytes.push(if v { TRUE } else { FALSE });
        Ok(())
    }
    /// As an `i64`.
    fn serialize_i8(self, v: i8) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }
    /// As an `i64`.
    fn serialize_i16(self, v: i16) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }
    /// As an `i64`.
    fn serialize_i32(self, v: i32) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }
    /// Unsigned when it is not negative, as JSON reads it back.
    fn serialize_i64(self, v: i64) -> Result<()> {
        self.signed(v);
        Ok(())
    }
    /// As a `u64`.
    fn serialize_u8(self, v: u8) -> Result<()> {
        self.serialize_u64(u64::from(v))
    }
    /// As a `u64`.
    fn serialize_u16(self, v: u16) -> Result<()> {
        self.serialize_u64(u64::from(v))
    }
    /// As a `u64`.
    fn serialize_u32(self, v: u32) -> Result<()> {
        self.serialize_u64(u64::from(v))
    }
    /// A number of zero or more.
    fn serialize_u64(self, v: u64) -> Result<()> {
        self.tagged(UNSIGNED, v);
        Ok(())
    }
    /// As an `f64`, which holds every `f32` exactly.
    fn serialize_f32(self, v: f32) -> Result<()> {
        self.serialize_f64(f64::from(v))
    }
    /// Eight bytes, or null where JSON would write null.
    fn serialize_f64(self, v: f64) -> Result<()> {
        self.float(v);
        Ok(())
    }
    /// A string of one character.
    fn serialize_char(self, v: char) -> Result<()> {
        self.string(v.encode_utf8(&mut [0; 4]));
        Ok(())
    }
    /// A string, numbered.
    fn serialize_str(self, v: &str) -> Result<()> {
        self.string(v);
        Ok(())
    }
    /// A sequence of numbers, as JSON writes bytes.
    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        self.bytes.push(SEQ);
        for &b in v {
            self.tagged(UNSIGNED, u64::from(b));
        }
        self.bytes.push(END);
        Ok(())
    }
    /// Null.
    fn serialize_none(self) -> Result<()> {
        self.bytes.push(NULL);
        Ok(())
    }
    /// The value itself, as JSON writes it.
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        value.serialize(self)
    }
    /// Null.
    fn serialize_unit(self) -> Result<()> {
        self.bytes.push(NULL);
        Ok(())
    }
    /// Null.
    fn serialize_unit_struct(self, _: &'static str) -> Result<()> {
        self.serialize_unit()
    }
    /// The variant's name.
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<()> {
        self.string(variant);
        Ok(())
    }
    /// The value it wraps.
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }
    /// `{variant: value}`.
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        self.variant(variant);
        value.serialize(&mut *self)?;
        self.bytes.push(END);
        Ok(())
    }
    /// A sequence, closed by its end tag.
    fn serialize_seq(self, _: Option<usize>) -> Result<Compound<'a>> {
        self.bytes.push(SEQ);
        Ok(Compound {
            packer: self,
            ends: 1,
        })
    }
    /// A sequence.
    fn serialize_tuple(self, _: usize) -> Result<Compound<'a>> {
        self.serialize_seq(None)
    }
    /// A sequence.
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Compound<'a>> {
        self.serialize_seq(None)
    }
    /// `{variant: [..]}`.
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Compound<'a>> {
        self.variant(variant);
        self.bytes.push(SEQ);
        Ok(Compound {
            packer: self,
            ends: 2,
        })
    }
    /// A map, closed by its end tag.
    fn serialize_map(self, _: Option<usize>) -> Result<Compound<'a>> {
        self.bytes.push(MAP);
        Ok(Compound {
            packer: self,
            ends: 1,
        })
    }
    /// A map of the field names.
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Compound<'a>> {
        self.serialize_map(None)
    }
    /// `{variant: {..}}`.
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Compound<'a>> {
        self.variant(variant);
        self.bytes.push(MAP);
        Ok(Compound {
            packer: self,
            ends: 2,
        })
    }
}

/// A sequence or a map being written, and how many end tags close it.
struct Compound<'a> {
    packer: &'a mut Packer,
    ends: usize,
}

impl Compound<'_> {
    /// One value of it.
    fn value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.packer)
    }

    /// One field, its name first.
    fn field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<()> {
        self.packer.string(key);
        value.serialize(&mut *self.packer)
    }

    /// Its end tags.
    fn close(self) -> Result<()> {
        for _ in 0..self.ends {
            self.packer.bytes.push(END);
        }
        Ok(())
    }
}

/// The parts of a sequence, each a value.
macro_rules! pack_parts {
    ($($part:ident :: $element:ident),*) => {$(
        impl ser::$part for Compound<'_> {
            type Ok = ();
            type Error = Error;
            fn $element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
                self.value(value)
            }
            fn end(self) -> Result<()> {
                self.close()
            }
        }
    )*};
}
pack_parts!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field,
    SerializeTupleVariant::serialize_field
);

/// The fields of a structure, each after its name.
macro_rules! pack_fields {
    ($($part:ident),*) => {$(
        impl ser::$part for Compound<'_> {
            type Ok = ();
            type Error = Error;
            fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<()> {
                self.field(key, value)
            }
            fn end(self) -> Result<()> {
                self.close()
            }
        }
    )*};
}
pack_fields!(SerializeStruct, SerializeStructVariant);

impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;
    /// A key, as any value.
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        self.value(key)
    }
    /// The value under the key just written.
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.value(value)
    }
    /// Its end tag.
    fn end(self) -> Result<()> {
        self.close()
    }
}

/// Reads values back from `bytes`.
struct Unpacker<'de> {
    bytes: &'de [u8],
    /// Every string read so far, by number.
    strings: Vec<&'de str>,
}

impl<'de> Unpacker<'de> {
    /// The next tag, left in place.
    fn peek(&self) -> Result<u8> {
        self.bytes
            .first()
            .copied()
            .ok_or_else(|| Error("unexpected end".into()))
    }

    /// The next byte.
    fn byte(&mut self) -> Result<u8> {
        let (&b, rest) = self
            .bytes
            .split_first()
            .ok_or_else(|| Error("unexpected end".into()))?;
        self.bytes = rest;
        Ok(b)
    }

    /// A number written by [`Packer::var`].
    fn var(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err(Error("a number too long".into()))
    }

    /// The string a string tag just read starts.
    fn string(&mut self, tag: u8) -> Result<&'de str> {
        if tag == SEEN_STRING {
            let n = usize::try_from(self.var()?).map_err(|_| Error("string number".into()))?;
            return self
                .strings
                .get(n)
                .copied()
                .ok_or_else(|| Error("unknown string".into()));
        }
        let len = usize::try_from(self.var()?).map_err(|_| Error("string length".into()))?;
        let (head, rest) = self
            .bytes
            .split_at_checked(len)
            .ok_or_else(|| Error("unexpected end".into()))?;
        self.bytes = rest;
        let s = std::str::from_utf8(head).map_err(|e| Error(e.to_string()))?;
        self.strings.push(s);
        Ok(s)
    }

    /// A sequence or a map whose tag was just read, through its end tag.
    fn parts<V: Visitor<'de>>(&mut self, map: bool, visitor: V) -> Result<V::Value> {
        let mut parts = Parts {
            unpacker: self,
            ended: false,
        };
        let value = if map {
            visitor.visit_map(&mut parts)?
        } else {
            visitor.visit_seq(&mut parts)?
        };
        parts.close()?;
        Ok(value)
    }

    /// Consume the end tag, which must come next.
    fn end(&mut self) -> Result<()> {
        match self.byte()? {
            END => Ok(()),
            _ => Err(Error("expected the end of a map".into())),
        }
    }
}

impl<'de> de::Deserializer<'de> for &mut Unpacker<'de> {
    type Error = Error;

    /// Whatever the tag says is there.
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.byte()? {
            NULL => visitor.visit_unit(),
            FALSE => visitor.visit_bool(false),
            TRUE => visitor.visit_bool(true),
            UNSIGNED => visitor.visit_u64(self.var()?),
            NEGATIVE => visitor.visit_i64(!self.var()? as i64),
            FLOAT => {
                let (head, rest) = self
                    .bytes
                    .split_first_chunk::<8>()
                    .ok_or_else(|| Error("unexpected end".into()))?;
                self.bytes = rest;
                visitor.visit_f64(f64::from_le_bytes(*head))
            }
            tag @ (NEW_STRING | SEEN_STRING) => visitor.visit_borrowed_str(self.string(tag)?),
            tag @ (SEQ | MAP) => self.parts(tag == MAP, visitor),
            tag => Err(Error(format!("unknown tag {tag}"))),
        }
    }

    /// Null is none; anything else is the value.
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        if self.peek()? == NULL {
            self.bytes = &self.bytes[1..];
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    /// The value it wraps.
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_newtype_struct(self)
    }

    /// A variant's name, or `{variant: value}`.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        match self.byte()? {
            tag @ (NEW_STRING | SEEN_STRING) => {
                visitor.visit_enum(self.string(tag)?.into_deserializer())
            }
            MAP => {
                let value = visitor.visit_enum(Variant { unpacker: self })?;
                self.end()?;
                Ok(value)
            }
            tag => Err(Error(format!("an enum cannot start with tag {tag}"))),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

/// The elements of a sequence, or the entries of a map, up to the end tag.
struct Parts<'a, 'de> {
    unpacker: &'a mut Unpacker<'de>,
    /// Whether the end tag was read.
    ended: bool,
}

impl Parts<'_, '_> {
    /// Whether the end tag comes next; read it if so.
    fn at_end(&mut self) -> Result<bool> {
        if self.ended || self.unpacker.peek()? == END {
            if !self.ended {
                self.unpacker.bytes = &self.unpacker.bytes[1..];
            }
            self.ended = true;
        }
        Ok(self.ended)
    }

    /// Once the visitor is done: the end tag must be what follows, as JSON
    /// refuses a sequence longer than the type it is read as.
    fn close(&mut self) -> Result<()> {
        if self.at_end()? {
            Ok(())
        } else {
            Err(Error("more values than the type holds".into()))
        }
    }
}

impl<'de> de::SeqAccess<'de> for &mut Parts<'_, 'de> {
    type Error = Error;

    /// The next element, or none at the end tag.
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        if self.at_end()? {
            return Ok(None);
        }
        seed.deserialize(&mut *self.unpacker).map(Some)
    }
}

impl<'de> de::MapAccess<'de> for &mut Parts<'_, 'de> {
    type Error = Error;

    /// The next key, or none at the end tag.
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        if self.at_end()? {
            return Ok(None);
        }
        seed.deserialize(&mut *self.unpacker).map(Some)
    }

    /// The value under the key just read.
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        seed.deserialize(&mut *self.unpacker)
    }
}

/// A variant written `{variant: value}`.
struct Variant<'a, 'de> {
    unpacker: &'a mut Unpacker<'de>,
}

impl<'a, 'de> de::EnumAccess<'de> for Variant<'a, 'de> {
    type Error = Error;
    type Variant = Self;

    /// The variant's name.
    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self)> {
        let value = seed.deserialize(&mut *self.unpacker)?;
        Ok((value, self))
    }
}

impl<'de> de::VariantAccess<'de> for Variant<'_, 'de> {
    type Error = Error;

    /// What the variant holds, read as the unit it is.
    fn unit_variant(self) -> Result<()> {
        de::Deserialize::deserialize(&mut *self.unpacker)
    }

    /// The one value the variant holds.
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value> {
        seed.deserialize(&mut *self.unpacker)
    }

    /// The values the variant holds, as a sequence.
    fn tuple_variant<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value> {
        de::Deserializer::deserialize_any(&mut *self.unpacker, visitor)
    }

    /// The fields the variant holds, as a map.
    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        de::Deserializer::deserialize_any(&mut *self.unpacker, visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Shape {
        Point,
        Circle(f64),
        Pair(i32, String),
        Rect { w: u32, h: u32 },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Everything {
        name: String,
        again: String,
        count: u32,
        delta: i64,
        ratio: f32,
        flag: bool,
        letter: char,
        maybe: Option<Box<Everything>>,
        nothing: Option<u8>,
        shapes: Vec<Shape>,
        by_number: BTreeMap<u32, String>,
        pair: (u8, String),
        unit: (),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skipped: Option<String>,
        loose: serde_json::Value,
    }

    fn sample() -> Everything {
        Everything {
            name: "a.py::f".into(),
            again: "a.py::f".into(),
            count: 7,
            delta: -12,
            ratio: 0.25,
            flag: true,
            letter: 'é',
            maybe: Some(Box::new(Everything {
                maybe: None,
                shapes: vec![],
                ..empty()
            })),
            nothing: None,
            shapes: vec![
                Shape::Point,
                Shape::Circle(1.5),
                Shape::Pair(-3, "x".into()),
                Shape::Rect { w: 2, h: 3 },
            ],
            by_number: [(3, "three".to_string()), (40, "forty".to_string())].into(),
            pair: (1, "one".into()),
            unit: (),
            skipped: None,
            loose: serde_json::json!({"k": [1, -2, 2.5, null, "s", {"n": true}]}),
        }
    }

    fn empty() -> Everything {
        Everything {
            name: String::new(),
            again: String::new(),
            count: 0,
            delta: 0,
            ratio: 0.0,
            flag: false,
            letter: 'a',
            maybe: None,
            nothing: None,
            shapes: Vec::new(),
            by_number: BTreeMap::new(),
            pair: (0, String::new()),
            unit: (),
            skipped: None,
            loose: serde_json::Value::Null,
        }
    }

    #[test]
    fn a_value_reads_back_as_it_was_written() {
        let value = sample();
        let packed = to_vec(&value).expect("packs");
        assert_eq!(from_slice::<Everything>(&packed).expect("unpacks"), value);
    }

    #[test]
    fn it_reads_back_as_json_reads_back() {
        // What a type makes of JSON, it makes of this: the same value, read
        // as another type, gives the same answer both ways. A key keeps its
        // type here where JSON makes it a string, so the keys are strings.
        let value = Everything {
            by_number: BTreeMap::new(),
            ..sample()
        };
        let packed = to_vec(&value).expect("packs");
        let json = serde_json::to_vec(&value).expect("json");
        let from_pack: serde_json::Value = from_slice(&packed).expect("unpacks");
        let from_json: serde_json::Value = serde_json::from_slice(&json).expect("json");
        assert_eq!(from_pack, from_json);
    }

    #[test]
    fn a_string_met_twice_is_written_once() {
        let twice = to_vec(&["a long enough name", "a long enough name"]).expect("packs");
        let once = to_vec(&["a long enough name"]).expect("packs");
        assert!(
            twice.len() < once.len() + 4,
            "{} against {}",
            twice.len(),
            once.len()
        );
    }

    #[test]
    fn what_is_not_whole_does_not_read_back() {
        let packed = to_vec(&sample()).expect("packs");
        for cut in [0, 1, packed.len() / 2, packed.len() - 1] {
            assert!(
                from_slice::<Everything>(&packed[..cut]).is_err(),
                "cut at {cut}"
            );
        }
        let mut longer = packed.clone();
        longer.push(NULL);
        assert!(from_slice::<Everything>(&longer).is_err());
    }
}
