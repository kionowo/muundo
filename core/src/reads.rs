//! What the call resolver read to answer one call, so the next analysis can
//! tell whether that answer still holds.
//!
//! Each table of the resolver is held in a [`Recorded`], whose lookups note
//! the table, the key asked, and a digest of what was there. While a trace is
//! open on the thread ([`open`]), every lookup adds one [`Read`] to it; with
//! no trace open, a lookup costs one thread-local check. The few answers the
//! resolver computes rather than looks up — where an import leads, whether one
//! C file includes another — are noted the same way, as a [`Question`] with
//! its answer.
//!
//! The resolver is deterministic: a call whose every read answers the same
//! against the tables of another analysis gets the same answer there. So a
//! call's answer is kept with its reads ([`crate::call_store`]), and the next
//! analysis checks each read against its own tables ([`Check`]) instead of
//! resolving the call again.
//!
//! A trace is a SET of reads. A walk over a set of candidates meets them in
//! an order that changes from one process to the next, and stops at the first
//! that fits; the answer does not depend on the order, and neither does the
//! check, which asks every read.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;

/// A map hashed the fast way: its keys are this process's own.
type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;

/// One lookup: which table, which key, and what it answered.
///
/// `key` and `answer` are digests. The answer is [`ABSENT`] for a key the
/// table did not hold, [`PRESENT`] where only presence was asked, else the
/// digest of the value found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Read {
    /// The table's number; 300 and up are the [`Question`]s.
    pub(crate) table: u16,
    /// The digest of the key, the table's number included.
    pub(crate) key: u64,
    /// What the table answered.
    pub(crate) answer: u64,
}

/// The answer of a key the table did not hold.
pub(crate) const ABSENT: u64 = 0x6162_7365_6e74_0000;
/// The answer where only the key's presence was asked.
pub(crate) const PRESENT: u64 = 0x7072_6573_656e_7400;
/// The key of a read of the whole table.
pub(crate) const WHOLE: u64 = 0x7768_6f6c_6500_0000;

thread_local! {
    static TRACE: RefCell<Option<Vec<Read>>> = const { RefCell::new(None) };
    /// The digest of each value already read, by table and address: the
    /// tables do not change while one analysis resolves its calls.
    static DIGESTS: RefCell<FastMap<(u16, usize), u64>> = RefCell::new(FastMap::default());
    /// Each question asked while a trace was open, by its key: the store
    /// keeps it, to ask it again.
    static QUESTIONS: RefCell<FastMap<u64, Question>> = RefCell::new(FastMap::default());
}

/// One analysis's resolution, on this thread: what it remembers is forgotten
/// when it ends, however it ends. Two analyses on one thread must not share
/// a digest found at an address the first one freed.
pub(crate) struct Run(());

impl Run {
    /// Start, forgetting anything an earlier run left behind.
    pub(crate) fn start() -> Self {
        forget();
        Run(())
    }
}

impl Drop for Run {
    /// Forget everything the run remembered.
    fn drop(&mut self) {
        TRACE.set(None);
        forget();
    }
}

/// Forget every digest and question this thread holds.
fn forget() {
    DIGESTS.with_borrow_mut(FastMap::clear);
    QUESTIONS.with_borrow_mut(FastMap::clear);
}

/// Start noting every lookup on this thread.
pub(crate) fn open() {
    TRACE.set(Some(Vec::new()));
}

/// Stop noting, and hand back what was noted since [`open`]: each read once,
/// in order.
pub(crate) fn close() -> Vec<Read> {
    let mut trace = TRACE.take().unwrap_or_default();
    trace.sort_unstable();
    trace.dedup();
    trace
}

/// The question asked under `key`, when it was asked while a trace was open.
pub(crate) fn question(key: u64) -> Option<Question> {
    QUESTIONS.with_borrow(|q| q.get(&key).cloned())
}

/// A hasher with the same seed in every process, so two runs digest one
/// value alike.
fn fixed() -> impl Hasher {
    foldhash::quality::FixedState::with_seed(0x6d75_756e_646f).build_hasher()
}

/// The digest of `key` in `table`.
fn key_of<K: Hash + ?Sized>(table: u16, key: &K) -> u64 {
    let mut h = fixed();
    table.hash(&mut h);
    key.hash(&mut h);
    h.finish()
}

/// Whether a trace is open on this thread.
pub(crate) fn tracing() -> bool {
    TRACE.with_borrow(Option::is_some)
}

/// Add one read to the open trace, if any.
fn push(read: Read) {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            trace.push(read);
        }
    });
}

/// The digest of a value held in table `table`, computed once per address.
fn digest_in<V: Digest + ?Sized>(table: u16, value: &V) -> u64 {
    let at = (table, std::ptr::from_ref(value).cast::<u8>() as usize);
    if let Some(known) = DIGESTS.with_borrow(|d| d.get(&at).copied()) {
        return known;
    }
    let digest = digest_of(value);
    DIGESTS.with_borrow_mut(|d| d.insert(at, digest));
    digest
}

/// Note that `table` was asked `key` and held `value`, when a trace is open.
fn note_value<K: Hash + ?Sized, V: Digest + ?Sized>(table: u16, key: &K, value: Option<&V>) {
    if tracing() {
        let answer = value.map_or(ABSENT, |v| digest_in(table, v));
        push(Read {
            table,
            key: key_of(table, key),
            answer,
        });
    }
}

/// Note that `table` was asked whether it holds `key`, when a trace is open.
fn note_presence<K: Hash + ?Sized>(table: u16, key: &K, found: bool) {
    if tracing() {
        let answer = if found { PRESENT } else { ABSENT };
        push(Read {
            table,
            key: key_of(table, key),
            answer,
        });
    }
}

/// A value's content, folded into a hasher the same way in every process.
pub(crate) trait Digest {
    /// Fold the content into `h`.
    fn digest(&self, h: &mut dyn Hasher);
}

/// The digest of one value, on its own.
pub(crate) fn digest_of<T: Digest + ?Sized>(value: &T) -> u64 {
    let mut h = fixed();
    value.digest(&mut h);
    h.finish()
}

macro_rules! digest_by_hash {
    ($($t:ty),*) => {$(
        impl Digest for $t {
            fn digest(&self, mut h: &mut dyn Hasher) {
                self.hash(&mut h);
            }
        }
    )*};
}
digest_by_hash!(
    u8,
    u32,
    u64,
    usize,
    bool,
    str,
    String,
    crate::parser::Language,
    crate::models::EntityKind
);

impl Digest for std::path::Path {
    /// The path's bytes, as the system spells them.
    fn digest(&self, h: &mut dyn Hasher) {
        let bytes = self.as_os_str().as_encoded_bytes();
        h.write_usize(bytes.len());
        h.write(bytes);
    }
}

impl Digest for std::path::PathBuf {
    /// As its [`std::path::Path`] digests.
    fn digest(&self, h: &mut dyn Hasher) {
        self.as_path().digest(h);
    }
}

/// The digest of a value through its `Debug` form: for a value with no
/// map inside, whose form is the same in every process.
pub(crate) fn digest_of_debug<T: std::fmt::Debug>(value: &T) -> u64 {
    digest_of(format!("{value:?}").as_str())
}

impl Digest for () {
    /// Nothing: a unit holds nothing.
    fn digest(&self, _: &mut dyn Hasher) {}
}

impl<T: Digest + ?Sized> Digest for &T {
    /// What the reference points at.
    fn digest(&self, h: &mut dyn Hasher) {
        (**self).digest(h);
    }
}

impl<T: Digest> Digest for Option<T> {
    /// Whether there is a value, then the value.
    fn digest(&self, h: &mut dyn Hasher) {
        match self {
            Some(v) => {
                h.write_u8(1);
                v.digest(h);
            }
            None => h.write_u8(0),
        }
    }
}

impl<T: Digest> Digest for [T] {
    /// The length, then each element in order.
    fn digest(&self, h: &mut dyn Hasher) {
        h.write_usize(self.len());
        self.iter().for_each(|v| v.digest(h));
    }
}

impl<T: Digest> Digest for Vec<T> {
    /// As its slice digests.
    fn digest(&self, h: &mut dyn Hasher) {
        self.as_slice().digest(h);
    }
}

impl<A: Digest, B: Digest> Digest for (A, B) {
    /// Each part in order.
    fn digest(&self, h: &mut dyn Hasher) {
        self.0.digest(h);
        self.1.digest(h);
    }
}

impl<A: Digest, B: Digest, C: Digest> Digest for (A, B, C) {
    /// Each part in order.
    fn digest(&self, h: &mut dyn Hasher) {
        self.0.digest(h);
        self.1.digest(h);
        self.2.digest(h);
    }
}

impl<A: Digest, B: Digest, C: Digest, D: Digest> Digest for (A, B, C, D) {
    /// Each part in order.
    fn digest(&self, h: &mut dyn Hasher) {
        self.0.digest(h);
        self.1.digest(h);
        self.2.digest(h);
        self.3.digest(h);
    }
}

/// A set, whatever order it iterates in.
impl<T: Digest, S> Digest for HashSet<T, S> {
    /// The size, then the sum of every element's digest.
    fn digest(&self, h: &mut dyn Hasher) {
        h.write_usize(self.len());
        h.write_u64(self.iter().map(digest_of).fold(0, u64::wrapping_add));
    }
}

/// A map, whatever order it iterates in.
impl<K: Digest, V: Digest, S> Digest for HashMap<K, V, S> {
    /// The size, then the sum of every entry's digest.
    fn digest(&self, h: &mut dyn Hasher) {
        h.write_usize(self.len());
        h.write_u64(
            self.iter()
                .map(|entry| digest_of(&entry))
                .fold(0, u64::wrapping_add),
        );
    }
}

impl<K: Digest, V: Digest> Digest for BTreeMap<K, V> {
    /// The size, then each entry in key order.
    fn digest(&self, h: &mut dyn Hasher) {
        h.write_usize(self.len());
        self.iter().for_each(|entry| entry.digest(h));
    }
}

/// A value read through its serialized form: for the parser's records,
/// which hold no hash map.
macro_rules! digest_by_serde {
    ($($t:ty),*) => {$(
        impl Digest for $t {
            fn digest(&self, h: &mut dyn Hasher) {
                let _ = serde::Serialize::serialize(self, &mut by_serde::Feed(h));
            }
        }
    )*};
}
digest_by_serde!(
    crate::parser::rust_lang::Binding,
    crate::parser::AttributeWrite,
    crate::parser::python::Decoration,
    crate::parser::python::ComprehensionSource,
    crate::parser::kotlin::LambdaReceiver,
    crate::parser::java::AnonymousBody,
    crate::parser::kotlin::ItLambda,
    crate::parser::ArgumentShape,
    crate::models::CallResolution,
    crate::models::Placement,
    crate::models::OpenReason
);

/// A file's symbol table, by the digest of its serialized form, worked out
/// once per table: the parse cache keeps it.
impl Digest for crate::parser::symbols::FileSymbols {
    /// The table's own digest.
    fn digest(&self, h: &mut dyn Hasher) {
        h.write_u64(self.digest_or(|| symbols_digest(self)));
    }
}

/// The digest of a symbol table's serialized form.
pub(crate) fn symbols_digest(table: &crate::parser::symbols::FileSymbols) -> u64 {
    let mut h = fixed();
    let _ = serde::Serialize::serialize(table, &mut by_serde::Feed(&mut h));
    h.finish()
}

impl Digest for crate::parser::ImportBindings {
    /// Every field, in declaration order.
    fn digest(&self, h: &mut dyn Hasher) {
        // Every field named: a new one does not compile until it is digested.
        let crate::parser::ImportBindings {
            symbols,
            receivers,
            exported_as,
            star_exports,
            star_imports,
            commonjs_members,
            commonjs_forward,
            commonjs_shadowed,
        } = self;
        symbols.digest(h);
        receivers.digest(h);
        exported_as.digest(h);
        star_exports.digest(h);
        star_imports.digest(h);
        commonjs_members.digest(h);
        commonjs_forward.digest(h);
        commonjs_shadowed.digest(h);
    }
}

/// A call as the parser wrote it: what a stored answer is filed under.
impl Digest for crate::models::CallEdge {
    /// Every field, in declaration order.
    fn digest(&self, h: &mut dyn Hasher) {
        // Every field named: a new one does not compile until it is digested.
        let crate::models::CallEdge {
            caller,
            callee,
            file_path,
            line_number,
            resolution,
            resolved_by,
            placed_by,
            wrote,
            column,
            declaration_line,
            open_reason,
        } = self;
        caller.digest(h);
        callee.digest(h);
        file_path.digest(h);
        line_number.digest(h);
        resolution.digest(h);
        resolved_by.digest(h);
        placed_by.digest(h);
        wrote.digest(h);
        column.digest(h);
        declaration_line.digest(h);
        open_reason.digest(h);
    }
}

/// A value read through its serialized form, fed to the hasher field by
/// field: what JSON would write, without writing it.
mod by_serde {
    use serde::ser::{self, Serialize};
    use std::hash::Hasher;

    /// Feeds what is serialized into a hasher. Every string carries its
    /// length and every structure its field names, so two values hash alike
    /// only where they would serialize alike.
    pub(super) struct Feed<'h>(pub(super) &'h mut dyn Hasher);

    /// Never raised: feeding a hasher cannot fail.
    #[derive(Debug)]
    pub(super) struct Never;

    impl std::fmt::Display for Never {
        /// The one word there is to say.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("never")
        }
    }

    impl std::error::Error for Never {}

    impl ser::Error for Never {
        /// Whatever the message, the one error.
        fn custom<T: std::fmt::Display>(_: T) -> Self {
            Never
        }
    }

    impl Feed<'_> {
        /// Mark what kind of value follows.
        fn tag(&mut self, tag: u8) {
            self.0.write_u8(tag);
        }

        /// A string, its length first.
        fn text(&mut self, s: &str) {
            self.0.write_usize(s.len());
            self.0.write(s.as_bytes());
        }
    }

    type Done = Result<(), Never>;

    impl<'a, 'h> ser::Serializer for &'a mut Feed<'h> {
        type Ok = ();
        type Error = Never;
        type SerializeSeq = Self;
        type SerializeTuple = Self;
        type SerializeTupleStruct = Self;
        type SerializeTupleVariant = Self;
        type SerializeMap = Self;
        type SerializeStruct = Self;
        type SerializeStructVariant = Self;

        /// A bool, fed as JSON would write it.
        fn serialize_bool(self, v: bool) -> Done {
            self.tag(1);
            self.0.write_u8(u8::from(v));
            Ok(())
        }
        /// A i8, fed as JSON would write it.
        fn serialize_i8(self, v: i8) -> Done {
            self.serialize_i64(i64::from(v))
        }
        /// A i16, fed as JSON would write it.
        fn serialize_i16(self, v: i16) -> Done {
            self.serialize_i64(i64::from(v))
        }
        /// A i32, fed as JSON would write it.
        fn serialize_i32(self, v: i32) -> Done {
            self.serialize_i64(i64::from(v))
        }
        /// A i64, fed as JSON would write it.
        fn serialize_i64(self, v: i64) -> Done {
            self.tag(2);
            self.0.write_i64(v);
            Ok(())
        }
        /// A u8, fed as JSON would write it.
        fn serialize_u8(self, v: u8) -> Done {
            self.serialize_u64(u64::from(v))
        }
        /// A u16, fed as JSON would write it.
        fn serialize_u16(self, v: u16) -> Done {
            self.serialize_u64(u64::from(v))
        }
        /// A u32, fed as JSON would write it.
        fn serialize_u32(self, v: u32) -> Done {
            self.serialize_u64(u64::from(v))
        }
        /// A u64, fed as JSON would write it.
        fn serialize_u64(self, v: u64) -> Done {
            self.tag(3);
            self.0.write_u64(v);
            Ok(())
        }
        /// A f32, fed as JSON would write it.
        fn serialize_f32(self, v: f32) -> Done {
            self.serialize_f64(f64::from(v))
        }
        /// A f64, fed as JSON would write it.
        fn serialize_f64(self, v: f64) -> Done {
            self.tag(4);
            self.0.write_u64(v.to_bits());
            Ok(())
        }
        /// A char, fed as JSON would write it.
        fn serialize_char(self, v: char) -> Done {
            self.serialize_str(v.encode_utf8(&mut [0; 4]))
        }
        /// A str, fed as JSON would write it.
        fn serialize_str(self, v: &str) -> Done {
            self.tag(5);
            self.text(v);
            Ok(())
        }
        /// A bytes, fed as JSON would write it.
        fn serialize_bytes(self, v: &[u8]) -> Done {
            self.tag(6);
            self.0.write_usize(v.len());
            self.0.write(v);
            Ok(())
        }
        /// A none, fed as JSON would write it.
        fn serialize_none(self) -> Done {
            self.tag(7);
            Ok(())
        }
        /// A some, fed as JSON would write it.
        fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Done {
            self.tag(8);
            value.serialize(self)
        }
        /// A unit, fed as JSON would write it.
        fn serialize_unit(self) -> Done {
            self.tag(9);
            Ok(())
        }
        /// A unit struct, fed as JSON would write it.
        fn serialize_unit_struct(self, _: &'static str) -> Done {
            self.serialize_unit()
        }
        /// A unit variant, fed as JSON would write it.
        fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Done {
            self.serialize_str(variant)
        }
        /// A newtype struct, fed as JSON would write it.
        fn serialize_newtype_struct<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            value: &T,
        ) -> Done {
            value.serialize(self)
        }
        /// A newtype variant, fed as JSON would write it.
        fn serialize_newtype_variant<T: Serialize + ?Sized>(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            value: &T,
        ) -> Done {
            self.tag(10);
            self.text(variant);
            value.serialize(self)
        }
        /// A seq, fed as JSON would write it.
        fn serialize_seq(self, _: Option<usize>) -> Result<Self, Never> {
            self.tag(11);
            Ok(self)
        }
        /// A tuple, fed as JSON would write it.
        fn serialize_tuple(self, _: usize) -> Result<Self, Never> {
            self.serialize_seq(None)
        }
        /// A tuple struct, fed as JSON would write it.
        fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Never> {
            self.serialize_seq(None)
        }
        /// A tuple variant, fed as JSON would write it.
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<Self, Never> {
            self.tag(10);
            self.text(variant);
            self.serialize_seq(None)
        }
        /// A map, fed as JSON would write it.
        fn serialize_map(self, _: Option<usize>) -> Result<Self, Never> {
            self.tag(12);
            Ok(self)
        }
        /// A struct, fed as JSON would write it.
        fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Never> {
            self.serialize_map(None)
        }
        /// A struct variant, fed as JSON would write it.
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<Self, Never> {
            self.tag(10);
            self.text(variant);
            self.serialize_map(None)
        }
    }

    /// The end of a sequence or a map: what follows is not part of it.
    fn end(feed: &mut Feed<'_>) -> Done {
        feed.tag(13);
        Ok(())
    }

    /// The parts of a sequence, a tuple or a map, fed one after the other,
    /// and an end mark.
    macro_rules! feed_parts {
        ($($part:ident :: $element:ident),*) => {$(
            impl ser::$part for &mut Feed<'_> {
                type Ok = ();
                type Error = Never;
                fn $element<T: Serialize + ?Sized>(&mut self, value: &T) -> Done {
                    value.serialize(&mut **self)
                }
                fn end(self) -> Done {
                    end(self)
                }
            }
        )*};
    }
    feed_parts!(
        SerializeSeq::serialize_element,
        SerializeTuple::serialize_element,
        SerializeTupleStruct::serialize_field,
        SerializeTupleVariant::serialize_field
    );

    /// The fields of a structure, each fed after its name, and an end mark.
    macro_rules! feed_fields {
        ($($part:ident),*) => {$(
            impl ser::$part for &mut Feed<'_> {
                type Ok = ();
                type Error = Never;
                fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Done {
                    self.text(key);
                    value.serialize(&mut **self)
                }
                fn end(self) -> Done {
                    end(self)
                }
            }
        )*};
    }
    feed_fields!(SerializeStruct, SerializeStructVariant);

    impl ser::SerializeMap for &mut Feed<'_> {
        type Ok = ();
        type Error = Never;
        /// A key, fed as JSON would write it.
        fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Done {
            key.serialize(&mut **self)
        }
        /// A value, fed as JSON would write it.
        fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Done {
            value.serialize(&mut **self)
        }
        /// The end mark.
        fn end(self) -> Done {
            end(self)
        }
    }
}

/// A table of the resolver, whose every lookup is noted.
pub(crate) struct Recorded<M> {
    table: u16,
    map: M,
    /// The digest of the whole table, for a lookup that reads all of it.
    whole: OnceLock<u64>,
}

impl<M> Recorded<M> {
    /// `map`, as table number `table`.
    pub(crate) fn new(table: u16, map: M) -> Self {
        Recorded {
            table,
            map,
            whole: OnceLock::new(),
        }
    }

    /// The table, to fill while it is built: before any trace is opened.
    pub(crate) fn building(&mut self) -> &mut M {
        &mut self.map
    }
}

impl<M: Digest> Recorded<M> {
    /// The digest of the whole table, computed once.
    fn whole_digest(&self) -> u64 {
        *self.whole.get_or_init(|| digest_of(&self.map))
    }

    /// The whole table, noted as read whole: a walk over every entry
    /// depends on every entry.
    pub(crate) fn whole(&self) -> &M {
        if tracing() {
            push(Read {
                table: self.table,
                key: WHOLE,
                answer: self.whole_digest(),
            });
        }
        &self.map
    }

    /// Every entry, noted as a read of the whole table.
    pub(crate) fn iter<'s>(&'s self) -> <&'s M as IntoIterator>::IntoIter
    where
        &'s M: IntoIterator,
    {
        self.whole().into_iter()
    }
}

impl<K: Hash + Eq + Digest, V: Digest, S: BuildHasher> Recorded<HashMap<K, V, S>> {
    /// What `key` holds.
    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let value = self.map.get(key);
        note_value(self.table, key, value);
        value
    }

    /// The stored key and what it holds.
    pub(crate) fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let found = self.map.get_key_value(key);
        note_value(self.table, key, found.map(|(_, v)| v));
        found
    }

    /// Whether `key` holds anything.
    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let found = self.map.contains_key(key);
        note_presence(self.table, key, found);
        found
    }

    /// Every key, noted as a read of the whole table.
    pub(crate) fn keys(&self) -> std::collections::hash_map::Keys<'_, K, V> {
        self.whole().keys()
    }

    /// Every value, noted as a read of the whole table.
    pub(crate) fn values(&self) -> std::collections::hash_map::Values<'_, K, V> {
        self.whole().values()
    }

    /// Whether the table is empty, noted as a read of the whole table.
    pub(crate) fn is_empty(&self) -> bool {
        self.whole().is_empty()
    }
}

impl<K: Hash + Eq + Digest, S: BuildHasher> Recorded<HashSet<K, S>> {
    /// The stored element equal to `key`.
    pub(crate) fn stored<Q>(&self, key: &Q) -> Option<&K>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let found = self.map.get(key);
        note_presence(self.table, key, found.is_some());
        found
    }

    /// Whether `key` is in the set.
    pub(crate) fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let found = self.map.contains(key);
        note_presence(self.table, key, found);
        found
    }
}

/// Whether a read of one table answers the same now.
pub(crate) type Checker<'t> = Box<dyn Fn(&Read) -> bool + Send + Sync + 't>;

/// A table whose reads can be checked against what it holds now.
pub(crate) trait Table: Sync {
    /// The table's number.
    fn number(&self) -> u16;

    /// A check of reads of this table: whether a read answers the same now.
    /// Building it files every key by its digest, once.
    fn checker(&self) -> Checker<'_>;
}

impl<K: Hash + Eq + Digest + Sync, V: Digest + Sync, S: BuildHasher + Sync> Table
    for Recorded<HashMap<K, V, S>>
{
    /// The number its reads are filed under.
    fn number(&self) -> u16 {
        self.table
    }

    /// Files every key by its digest, then answers each read by looking it up.
    fn checker(&self) -> Checker<'_> {
        let by_key: FastMap<u64, &V> = self
            .map
            .iter()
            .map(|(k, v)| (key_of(self.table, k), v))
            .collect();
        Box::new(move |read| {
            if read.key == WHOLE {
                return read.answer == self.whole_digest();
            }
            match (by_key.get(&read.key), read.answer) {
                (None, answer) => answer == ABSENT,
                (Some(_), PRESENT) => true,
                // Not through the per-thread cache: a check may run on any
                // thread, and a worker's cache would outlive this analysis.
                (Some(v), answer) => answer == digest_of(*v),
            }
        })
    }
}

impl<K: Hash + Eq + Digest + Sync, S: BuildHasher + Sync> Table for Recorded<HashSet<K, S>> {
    /// The number its reads are filed under.
    fn number(&self) -> u16 {
        self.table
    }

    /// Files every key by its digest, then answers each read by looking it up.
    fn checker(&self) -> Checker<'_> {
        let keys: HashSet<u64, foldhash::fast::RandomState> =
            self.map.iter().map(|k| key_of(self.table, k)).collect();
        Box::new(move |read| {
            if read.key == WHOLE {
                return read.answer == self.whole_digest();
            }
            let found = if keys.contains(&read.key) {
                PRESENT
            } else {
                ABSENT
            };
            read.answer == found
        })
    }
}

/// An answer computed rather than looked up, with what it was asked: to
/// be asked again. Each is a fact of the disk or of the include graph that
/// the import resolver keeps by directory or by file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Question {
    /// Whether one C file includes another, at any depth (table 303).
    Reaches(usize, usize),
    /// The directories a Python import is looked for under, from a
    /// directory (table 304).
    PythonRoots(String),
    /// The root of the Rust crate a file is part of (table 305).
    CrateRoot(String),
    /// The `tsconfig.json` that governs a directory (table 306).
    TsConfig(String),
    /// The `go.mod` that governs a directory (table 307).
    GoModule(String),
    /// The `composer.json` that governs a directory (table 308).
    Composer(String),
    /// The root of the tree's crate a Rust file names, as `file\tname`
    /// (table 309).
    CrateNamed(String),
}

/// The table of a read no later analysis can check: a question about a path
/// that is not text.
const UNCHECKABLE: u16 = 399;

impl Question {
    /// The table the question is filed under.
    fn table(&self) -> u16 {
        match self {
            Question::Reaches(..) => 303,
            Question::PythonRoots(_) => 304,
            Question::CrateRoot(_) => 305,
            Question::TsConfig(_) => 306,
            Question::GoModule(_) => 307,
            Question::Composer(_) => 308,
            Question::CrateNamed(_) => 309,
        }
    }

    /// The question `ask` makes of `path`; `None` where the path is not
    /// text, and could not be asked again as it was.
    pub(crate) fn of_path(ask: fn(String) -> Question, path: &std::path::Path) -> Option<Question> {
        path.to_str().map(|p| ask(p.to_owned()))
    }
}

/// What answers the [`Question`]s now.
pub(crate) trait Answers {
    /// What `question` answers now, digested as its read noted it.
    fn answer(&self, question: &Question) -> u64;
}

/// Note that the question `ask` makes was answered what digests to
/// `answer`, when a trace is open.
pub(crate) fn asked(ask: impl FnOnce() -> Option<Question>, answer: impl FnOnce() -> u64) {
    if !tracing() {
        return;
    }
    match ask() {
        Some(question) => {
            let table = question.table();
            let key = key_of(table, &question);
            let answer = answer();
            QUESTIONS.with_borrow_mut(|q| {
                q.entry(key).or_insert(question);
            });
            push(Read { table, key, answer });
        }
        None => push(Read {
            table: UNCHECKABLE,
            key: 0,
            answer: 0,
        }),
    }
}

/// Checks reads of an earlier analysis against the tables of this one.
///
/// A read of a table this analysis does not have, or a question it was not
/// told, does not answer the same: the call it belongs to is resolved again.
/// Each table files its keys the first time one of its reads is checked.
pub(crate) struct Check<'t> {
    tables: TableCheck<'t>,
    answers: &'t dyn Answers,
}

/// The tables' half of a [`Check`], which any thread may ask.
pub(crate) struct TableCheck<'t> {
    tables: FastMap<u16, (&'t dyn Table, OnceLock<Checker<'t>>)>,
}

impl TableCheck<'_> {
    /// Whether a read of a table answers the same now.
    pub(crate) fn holds(&self, read: &Read) -> bool {
        self.tables
            .get(&read.table)
            .is_some_and(|(table, checker)| checker.get_or_init(|| table.checker())(read))
    }
}

impl<'t> Check<'t> {
    /// A check against `tables`, asking `answers` the questions.
    pub(crate) fn new(tables: &[&'t dyn Table], answers: &'t dyn Answers) -> Self {
        let tables = tables
            .iter()
            .map(|&t| (t.number(), (t, OnceLock::new())))
            .collect();
        Check {
            tables: TableCheck { tables },
            answers,
        }
    }

    /// Whether `read` answers the same now; `question` is what it asked,
    /// for a read of a computed answer.
    pub(crate) fn holds(&self, read: &Read, question: Option<&Question>) -> bool {
        match question {
            Some(q) => key_of(read.table, q) == read.key && self.answers.answer(q) == read.answer,
            None => self.tables.holds(read),
        }
    }

    /// The tables' half, to share with other threads.
    pub(crate) fn tables(&self) -> &TableCheck<'t> {
        &self.tables
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoAnswers;

    impl Answers for NoAnswers {
        /// A file reaches only itself; nothing else is answered.
        fn answer(&self, question: &Question) -> u64 {
            match question {
                Question::Reaches(from, to) => digest_of(&(from == to)),
                _ => 0,
            }
        }
    }

    fn table(rows: &[(&'static str, u32)]) -> Recorded<HashMap<&'static str, u32>> {
        Recorded::new(7, rows.iter().copied().collect())
    }

    /// What `look` reads from `t`, traced.
    fn traced(look: impl FnOnce()) -> Vec<Read> {
        open();
        look();
        close()
    }

    #[test]
    fn a_read_holds_while_its_key_answers_the_same() {
        let _run = Run::start();
        let before = table(&[("a", 1), ("b", 2)]);
        let reads = traced(|| {
            before.get("a");
            before.contains_key("b");
            before.get("z");
        });
        assert_eq!(reads.len(), 3);
        // `b` changed, but only its presence was asked; `z` is still absent.
        let after = table(&[("a", 1), ("b", 5), ("c", 3)]);
        let check = Check::new(&[&after], &NoAnswers);
        assert!(reads.iter().all(|r| check.holds(r, None)));
    }

    #[test]
    fn a_read_fails_once_its_key_answers_otherwise() {
        let _run = Run::start();
        let before = table(&[("a", 1)]);
        let reads = traced(|| {
            before.get("a");
            before.get("z");
        });
        for after in [table(&[("a", 2)]), table(&[("a", 1), ("z", 0)]), table(&[])] {
            let _run = Run::start();
            let check = Check::new(&[&after], &NoAnswers);
            assert!(!reads.iter().all(|r| check.holds(r, None)));
        }
    }

    #[test]
    fn a_walk_over_the_table_depends_on_every_entry() {
        let _run = Run::start();
        let before = table(&[("a", 1)]);
        let reads = traced(|| {
            let _ = before.keys().count();
        });
        assert_eq!(reads[0].key, WHOLE);
        let same = table(&[("a", 1)]);
        assert!(Check::new(&[&same], &NoAnswers).holds(&reads[0], None));
        let grown = table(&[("a", 1), ("b", 1)]);
        assert!(!Check::new(&[&grown], &NoAnswers).holds(&reads[0], None));
    }

    #[test]
    fn a_table_the_check_does_not_know_never_holds() {
        let _run = Run::start();
        let before = table(&[("a", 1)]);
        let reads = traced(|| {
            before.get("a");
        });
        assert!(!Check::new(&[], &NoAnswers).holds(&reads[0], None));
    }

    #[test]
    fn a_question_is_asked_again() {
        let _run = Run::start();
        let reads = traced(|| {
            asked(|| Some(Question::Reaches(1, 1)), || digest_of(&true));
            asked(|| Some(Question::Reaches(1, 2)), || digest_of(&true));
            asked(|| None, || 0);
        });
        let check = Check::new(&[], &NoAnswers);
        let held: Vec<bool> = reads
            .iter()
            .map(|r| check.holds(r, question(r.key).as_ref()))
            .collect();
        // NoAnswers says a file reaches only itself; the question that
        // could not be written down never holds.
        assert_eq!(held.len(), 3);
        assert_eq!(held.iter().filter(|h| **h).count(), 1);
    }

    #[test]
    fn nothing_is_noted_without_an_open_trace() {
        let _run = Run::start();
        let t = table(&[("a", 1)]);
        t.get("a");
        asked(|| Some(Question::CrateRoot("x".into())), || 0);
        assert!(close().is_empty());
        assert!(question(key_of(305, &Question::CrateRoot("x".into()))).is_none());
    }
}
