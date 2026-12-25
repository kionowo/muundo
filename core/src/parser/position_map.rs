//! Where the bytes of a rewritten file came from, and every position of it
//! brought back to the file.
//!
//! A language module may rewrite a file with another length before its
//! grammar reads it — a fixed-form Fortran file read as free form, a fragment
//! wrapped in the unit it belongs to — when it says, with a [`PositionMap`],
//! which bytes of the rewrite stand for which bytes of the file. The engine
//! checks the map, extracts from the rewritten tree, then brings every line,
//! column and snippet back to the file ([`Translation`]). A fact that starts
//! in text the rewrite added has no place in the file and is dropped.

use crate::models::{BodyFeatures, CallEdge, Entity, UseDefChain};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Where each byte of a rewrite came from: a list of anchors, in the order of
/// the rewrite, each starting a stretch that runs to the next anchor (the
/// last one to the end of the rewrite).
///
/// A stretch is either *copied* — its bytes stand, one for one, for the
/// file's bytes from a given offset on, whatever they were rewritten to — or
/// *inserted*: the rewrite's own, standing for nothing the file wrote. What
/// the file holds between two copied stretches was removed by the rewrite.
///
/// Fortran read as free form, where `     &b)` continues `call f(a,`:
///
/// ```
/// # use muundo_core::languages::PositionMap;
/// // file:    "call f(a,\n     &b)\n"   (20 bytes)
/// // rewrite: "call f(a, &\n     &b)\n" (22 bytes)
/// let mut map = PositionMap::new();
/// map.copied(0, 0)    // "call f(a,"
///     .inserted(9)    // " &"
///     .copied(11, 9); // "\n     &b)\n"
/// ```
///
/// The engine refuses a map — the file is skipped as `parse_error` — that
/// does not start at byte 0 of the rewrite, whose anchors do not move forward
/// through the rewrite, whose copied stretches go back in the file or run
/// past its end, or that splits a character.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionMap {
    /// The anchors, in the order they were given.
    anchors: Vec<Anchor>,
}

/// Where one stretch of the rewrite starts, and the file's offset its first
/// byte stands for — `None` for text the rewrite added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    /// The stretch's first byte in the rewrite.
    rewritten: usize,
    /// The file's byte that first byte stands for.
    original: Option<usize>,
}

impl PositionMap {
    /// A map with no anchor yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// From byte `rewritten` of the rewrite to the next anchor, each byte
    /// stands for the file's byte at the same distance from `original`.
    pub fn copied(&mut self, rewritten: usize, original: usize) -> &mut Self {
        self.anchors.push(Anchor {
            rewritten,
            original: Some(original),
        });
        self
    }

    /// From byte `rewritten` of the rewrite to the next anchor, the bytes are
    /// the rewrite's own: no position there is one of the file.
    pub fn inserted(&mut self, rewritten: usize) -> &mut Self {
        self.anchors.push(Anchor {
            rewritten,
            original: None,
        });
        self
    }

    /// Add the map to a digest: two maps of one rewrite are two parses.
    fn digest_into(&self, hasher: &mut blake3::Hasher) {
        hasher.update(b"position map");
        for anchor in &self.anchors {
            hasher.update(&(anchor.rewritten as u64).to_le_bytes());
            let original = anchor.original.map_or(u64::MAX, |o| o as u64);
            hasher.update(&original.to_le_bytes());
        }
    }

    /// What is wrong with the map for this file and this rewrite, said as
    /// the end of a sentence; `None` when it holds.
    pub(crate) fn refusal(&self, original: &str, rewritten: &str) -> Option<String> {
        match self.anchors.first() {
            None => return Some("gave an empty position map".to_string()),
            Some(first) if first.rewritten != 0 => {
                return Some(format!(
                    "gave a position map that starts at byte {} of the rewrite, not 0",
                    first.rewritten
                ))
            }
            Some(_) => {}
        }
        // A rewrite with nothing left — a file of comments a module drops —
        // has no byte to place: its one anchor at 0 is the whole map.
        if rewritten.is_empty() {
            return (self.anchors.len() > 1).then(|| {
                "gave a position map with several anchors for an empty rewrite".to_string()
            });
        }
        let mut file_reached = 0;
        (0..self.anchors.len()).find_map(|i| {
            let end = stretch_end(&self.anchors, i, rewritten.len());
            stretch_refusal(
                self.anchors[i],
                end,
                (original, rewritten),
                &mut file_reached,
            )
        })
    }
}

/// Where the stretch of anchor `i` ends in the rewrite: at the next anchor,
/// or at the end of the rewrite.
fn stretch_end(anchors: &[Anchor], i: usize, rewritten_len: usize) -> usize {
    anchors
        .get(i + 1)
        .map_or(rewritten_len, |next| next.rewritten)
}

/// What is wrong with one stretch, which ends at `end` of the rewrite;
/// `file_reached` is where the copied stretches before it ended in the file.
fn stretch_refusal(
    anchor: Anchor,
    end: usize,
    (original, rewritten): (&str, &str),
    file_reached: &mut usize,
) -> Option<String> {
    let at = anchor.rewritten;
    if at >= rewritten.len() {
        return Some(format!(
            "gave a position map naming byte {at} of a {}-byte rewrite",
            rewritten.len()
        ));
    }
    if end <= at {
        return Some(format!(
            "gave a position map that does not move forward through the rewrite at byte {end}"
        ));
    }
    if !rewritten.is_char_boundary(at) {
        return Some(format!(
            "gave a position map that splits a character at byte {at} of the rewrite"
        ));
    }
    let from = anchor.original?;
    if from < *file_reached {
        return Some(format!(
            "gave a position map that goes back in the file, to byte {from}, at byte {at} of the rewrite"
        ));
    }
    let Some(to) = from.checked_add(end - at) else {
        return Some(format!(
            "gave a position map reaching past the end of a {}-byte file, from byte {from}",
            original.len()
        ));
    };
    if to > original.len() {
        return Some(format!(
            "gave a position map reaching byte {to} of a {}-byte file",
            original.len()
        ));
    }
    if let Some(cut) = [from, to]
        .into_iter()
        .find(|&b| !original.is_char_boundary(b))
    {
        return Some(format!(
            "gave a position map that splits a character at byte {cut} of the file"
        ));
    }
    *file_reached = to;
    None
}

/// What a language module rewrote a file to, and — when the rewrite has
/// another length — how its positions come back to the file.
pub(crate) struct Rewrite {
    /// The text the grammar reads.
    pub(crate) text: Vec<u8>,
    /// How its positions come back to the file; `None` for a rewrite in
    /// place, whose positions are the file's.
    pub(crate) translation: Option<Rc<Translation>>,
    /// The digest the parse cache files it under: the rewrite's, and its
    /// map's when it has one.
    pub(crate) digest: String,
}

impl Rewrite {
    /// A checked rewrite of `original`, with its map when it has one.
    pub(crate) fn new(text: String, map: Option<PositionMap>, original: &str) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(text.as_bytes());
        if let Some(map) = &map {
            map.digest_into(&mut hasher);
        }
        let translation = map.map(|m| Rc::new(Translation::new(m, original, &text)));
        Self {
            text: text.into_bytes(),
            translation,
            digest: hasher.finalize().to_hex().to_string(),
        }
    }

    /// The text and the translation of a rewrite, when there is one.
    pub(crate) fn split(rewrite: Option<Self>) -> (Option<Vec<u8>>, Option<Rc<Translation>>) {
        rewrite.map_or((None, None), |r| (Some(r.text), r.translation))
    }
}

/// A checked [`PositionMap`], with the line starts of both texts: what
/// brings a position of the rewrite back to the file.
pub(crate) struct Translation {
    /// The map's anchors.
    anchors: Vec<Anchor>,
    /// The rewrite's length in bytes.
    rewritten_len: usize,
    /// Where each line of the rewrite starts.
    rewritten_lines: Vec<usize>,
    /// Where each line of the file starts.
    original_lines: Vec<usize>,
    /// The file as it is written, which snippets are read from. Owned: the
    /// translation is held on the thread for the module's extraction, past
    /// any borrow the parse could lend it.
    original: String,
    /// Where `languages::entity` placed each entity it built, by its
    /// qualified name and its line in the rewrite: the file's first and
    /// last line of its bytes, or `None` when its first byte is the
    /// rewrite's own.
    placed: RefCell<HashMap<PlaceKey, Option<(u32, u32)>>>,
}

/// An entity's place, by its qualified name and its line in the rewrite.
type PlaceKey = (String, u32);

/// Where each line of `text` starts, the first at 0.
fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect()
}

impl Translation {
    /// The translation of a map already checked against both texts.
    fn new(map: PositionMap, original: &str, rewritten: &str) -> Self {
        Self {
            anchors: map.anchors,
            rewritten_len: rewritten.len(),
            rewritten_lines: line_starts(rewritten),
            original_lines: line_starts(original),
            original: original.to_string(),
            placed: RefCell::default(),
        }
    }

    /// The file's first and last line of `start..end` of the rewrite, by
    /// their bytes; `None` when its first byte is the rewrite's own.
    fn span(&self, start: usize, end: usize) -> Option<(u32, u32)> {
        if start >= self.rewritten_len {
            return None;
        }
        let anchor = self.anchors[self.stretch_of(start)];
        let first = anchor.original? + start - anchor.rewritten;
        let last = self.last_origin(start, end.max(start + 1)).unwrap_or(first);
        let first_line = self.original_point(first).0;
        Some((first_line, self.original_point(last).0.max(first_line)))
    }

    /// The index of the stretch holding byte `at` of the rewrite.
    fn stretch_of(&self, at: usize) -> usize {
        self.anchors
            .partition_point(|a| a.rewritten <= at)
            .saturating_sub(1)
    }

    /// The file's byte that the first byte of `start..end` of the rewrite
    /// with an origin stands for.
    fn first_origin(&self, start: usize, end: usize) -> Option<usize> {
        let mut i = self.stretch_of(start);
        while i < self.anchors.len() && self.anchors[i].rewritten < end {
            let anchor = self.anchors[i];
            if let Some(from) = anchor.original {
                return Some(from + start.max(anchor.rewritten) - anchor.rewritten);
            }
            i += 1;
        }
        None
    }

    /// The file's byte that the last byte of `start..end` of the rewrite
    /// with an origin stands for.
    fn last_origin(&self, start: usize, end: usize) -> Option<usize> {
        if end <= start {
            return None;
        }
        let mut i = self.stretch_of(end - 1);
        loop {
            let anchor = self.anchors[i];
            let until = stretch_end(&self.anchors, i, self.rewritten_len).min(end);
            if until <= start {
                return None;
            }
            if let Some(from) = anchor.original {
                return Some(from + until - 1 - anchor.rewritten);
            }
            i = i.checked_sub(1)?;
        }
    }

    /// The bytes of the rewrite's 1-based `line`, its line break included.
    fn line_range(&self, line: u32) -> Option<(usize, usize)> {
        let index = (line as usize).checked_sub(1)?;
        let start = *self.rewritten_lines.get(index)?;
        let end = self
            .rewritten_lines
            .get(index + 1)
            .copied()
            .unwrap_or(self.rewritten_len);
        Some((start, end))
    }

    /// The 1-based line and byte column of the file's byte `at`.
    fn original_point(&self, at: usize) -> (u32, u32) {
        let line = self.original_lines.partition_point(|&s| s <= at);
        let column = at - self.original_lines[line - 1] + 1;
        (line as u32, column as u32)
    }

    /// The file's line a fact starting on the rewrite's `line` starts on:
    /// that of the line's first byte the file wrote, or `None` when the
    /// rewrite added the whole line.
    pub(crate) fn start_line(&self, line: u32) -> Option<u32> {
        let (start, end) = self.line_range(line)?;
        let at = self.first_origin(start, end)?;
        Some(self.original_point(at).0)
    }

    /// The file's line a fact ending on the rewrite's `line` ends on: that of
    /// the last byte the file wrote, on that line or before it.
    pub(crate) fn end_line(&self, line: u32) -> Option<u32> {
        let (_, end) = self.line_range(line)?;
        let at = self.last_origin(0, end)?;
        Some(self.original_point(at).0)
    }

    /// The file's line and column of the rewrite's 1-based `line` and byte
    /// `column`, or `None` in text the rewrite added.
    pub(crate) fn point(&self, line: u32, column: u32) -> Option<(u32, u32)> {
        let (start, end) = self.line_range(line)?;
        let at = start + (column as usize).checked_sub(1)?;
        if at >= end {
            return None;
        }
        let anchor = self.anchors[self.stretch_of(at)];
        let from = anchor.original?;
        Some(self.original_point(from + at - anchor.rewritten))
    }

    /// What the file wrote for `start..end` of the rewrite: from the first
    /// byte of it the file wrote to the last, what the rewrite removed
    /// between them included.
    pub(crate) fn text(&self, start: usize, end: usize) -> Option<&str> {
        let mut from = self.first_origin(start, end)?;
        let mut to = self.last_origin(start, end)? + 1;
        // A stretch rewritten in place may hold characters of another width.
        while !self.original.is_char_boundary(from) {
            from -= 1;
        }
        while !self.original.is_char_boundary(to) {
            to += 1;
        }
        (from < to).then(|| &self.original[from..to])
    }
}

/// Bringing the facts of one file back from the rewrite to the file.
impl Translation {
    /// Bring every position of `out` back to the file, and drop each fact
    /// that starts in text the rewrite added, with what names it.
    pub(super) fn bring_back(&self, out: &mut super::FileExtraction) {
        let mut dropped = Vec::new();
        out.entities.retain_mut(|e| {
            let kept = self.entity(e);
            if !kept {
                dropped.push(e.qualified_name.clone());
            }
            kept
        });
        out.call_edges.retain_mut(|e| self.call(e));
        out.module_links
            .links
            .retain_mut(|l| self.site(&mut l.line_number, &mut l.column));
        out.dependencies.retain_mut(|d| match d.line {
            Some(line) => self.start_line(line).map(|l| d.line = Some(l)).is_some(),
            None => true,
        });
        out.boundary_contracts.retain_mut(|b| {
            self.start_line(b.line_number)
                .map(|l| b.line_number = l)
                .is_some()
        });
        self.chains(&mut out.module_chains);
        forget(out, dropped);
    }

    /// Bring one entity back; false when it starts in text the rewrite added.
    ///
    /// One `languages::entity` built is placed by its bytes; one built
    /// otherwise, by its lines.
    fn entity(&self, entity: &mut Entity) -> bool {
        let key = (entity.qualified_name.clone(), entity.line_number);
        let span = match self.placed.borrow().get(&key) {
            Some(placed) => *placed,
            None => self.span_of_lines(entity.line_number, entity.end_line),
        };
        let Some((start, end)) = span else {
            return false;
        };
        entity.line_number = start;
        entity.end_line = entity.end_line.map(|_| end);
        if let Some(features) = &mut entity.body_features {
            self.body(features);
        }
        true
    }

    /// The file's first and last line of an entity the rewrite's lines
    /// `start`..`end` hold, read by lines; `None` when the rewrite added
    /// its first line whole.
    fn span_of_lines(&self, start: u32, end: Option<u32>) -> Option<(u32, u32)> {
        let first = self.start_line(start)?;
        let last = end.and_then(|l| self.end_line(l)).unwrap_or(first);
        Some((first, last.max(first)))
    }

    /// Record where `languages::entity` placed `qualified_name`, built from
    /// a node of the rewrite at `start..end`, starting on its `line`.
    fn place(&self, qualified_name: &str, line: u32, (start, end): (usize, usize)) {
        let span = self.span(start, end);
        self.placed
            .borrow_mut()
            .insert((qualified_name.to_string(), line), span);
    }

    /// Bring the lines of a body's features back, dropping each one the
    /// rewrite added.
    fn body(&self, features: &mut BodyFeatures) {
        features
            .regex_literals
            .retain_mut(|r| self.start_line(r.line).map(|l| r.line = l).is_some());
        features.loop_spans.retain_mut(|span| {
            let Some(start) = self.start_line(span.start_line) else {
                return false;
            };
            span.end_line = self.end_line(span.end_line).unwrap_or(start).max(start);
            span.start_line = start;
            true
        });
        features
            .argument_flows
            .retain_mut(|f| self.start_line(f.line).map(|l| f.line = l).is_some());
        self.chains(&mut features.use_def_chains);
        self.chains(&mut features.parameter_uses);
    }

    /// Bring use-def chains back: a chain defined in text the rewrite added
    /// is dropped, and so is a use there.
    fn chains(&self, chains: &mut Vec<UseDefChain>) {
        chains.retain_mut(|chain| {
            let Some(def) = self.start_line(chain.def_line) else {
                return false;
            };
            chain.def_line = def;
            let uses = std::mem::take(&mut chain.use_lines);
            chain.use_lines = uses
                .into_iter()
                .filter_map(|l| self.start_line(l))
                .collect();
            chain.use_lines.dedup();
            true
        });
    }

    /// Bring a call edge back; false when its call is in text the rewrite
    /// added.
    fn call(&self, edge: &mut CallEdge) -> bool {
        edge.declaration_line = edge.declaration_line.and_then(|l| self.start_line(l));
        self.site(&mut edge.line_number, &mut edge.column)
    }

    /// Bring a call site back, by its column when it has one; false when it
    /// is in text the rewrite added.
    fn site(&self, line: &mut u32, column: &mut Option<u32>) -> bool {
        let point = match *column {
            Some(c) => self.point(*line, c).map(|(l, c)| (l, Some(c))),
            None => self.start_line(*line).map(|l| (l, None)),
        };
        point.map(|(l, c)| (*line, *column) = (l, c)).is_some()
    }

    /// The first unreadable line of a recovered parse, in the file: where
    /// the rewrite added it, the file's line before it.
    pub(super) fn recovery(&self, mut recovery: super::ParseRecovery) -> super::ParseRecovery {
        let line = recovery.first_line;
        recovery.first_line = self
            .start_line(line)
            .or_else(|| self.end_line(line))
            .unwrap_or(1);
        recovery
    }
}

/// Forget what names an entity that was dropped — its complexity, its
/// exports — unless another entity of the file keeps the name.
fn forget(out: &mut super::FileExtraction, dropped: Vec<String>) {
    let kept: HashSet<&str> = out
        .entities
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    let gone: HashSet<String> = dropped
        .into_iter()
        .filter(|name| !kept.contains(name.as_str()))
        .collect();
    if gone.is_empty() {
        return;
    }
    reattach(&mut out.call_edges, &out.entities, &gone);
    if let Some(cyclomatic) = &mut out.cyclomatic {
        cyclomatic.retain(|name, _| !gone.contains(name));
    }
    let links = &mut out.module_links;
    links.exports.retain(|e| !gone.contains(&e.entity));
    links.members.retain(|m| !gone.contains(&m.entity));
}

/// Give each call made by a dropped entity to the innermost entity of the
/// file that encloses it, or to the file's `<module>`: the call is the
/// file's, the caller the rewrite wrote is not.
fn reattach(edges: &mut [CallEdge], entities: &[Entity], gone: &HashSet<String>) {
    for edge in edges.iter_mut().filter(|e| gone.contains(&e.caller)) {
        let line = edge.line_number;
        let enclosing = entities
            .iter()
            .filter(|e| e.line_number <= line && e.end_line.unwrap_or(e.line_number) >= line)
            .max_by_key(|e| (e.line_number, std::cmp::Reverse(e.end_line)));
        edge.caller = enclosing.map_or_else(
            || format!("{}::<module>", edge.file_path),
            |e| e.qualified_name.clone(),
        );
    }
}

thread_local! {
    /// The translation of the file whose module extracts on this thread.
    static IN_FORCE: RefCell<Option<Rc<Translation>>> = const { RefCell::new(None) };
}

/// A translation in force on this thread until dropped: what
/// `languages::entity` reads a snippet through.
pub(crate) struct InForce {
    /// The one in force before it.
    previous: Option<Rc<Translation>>,
}

impl InForce {
    /// Put `translation` in force on this thread.
    pub(crate) fn install(translation: Rc<Translation>) -> Self {
        Self {
            previous: IN_FORCE.replace(Some(translation)),
        }
    }
}

impl Drop for InForce {
    /// Put back the one in force before.
    fn drop(&mut self) {
        IN_FORCE.set(self.previous.take());
    }
}

/// The snippet and digest of what the file wrote for `node` of a rewritten
/// tree, when a translation is in force on this thread — which then records
/// where the entity `qualified_name` built from it is placed — and `None`
/// otherwise.
pub(crate) fn snippet_and_digest(
    node: tree_sitter::Node,
    qualified_name: &str,
) -> Option<(Option<String>, Option<String>)> {
    IN_FORCE.with_borrow(|in_force| {
        let translation = in_force.as_ref()?;
        let bytes = (node.start_byte(), node.end_byte());
        let line = node.start_position().row as u32 + 1;
        translation.place(qualified_name, line, bytes);
        let text = translation.text(bytes.0, bytes.1);
        Some((
            text.and_then(super::snippet_of),
            text.and_then(super::digest_of),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checked translation of `map` from `original` to `rewritten`.
    fn translation(map: &PositionMap, original: &str, rewritten: &str) -> Translation {
        assert_eq!(map.refusal(original, rewritten), None);
        Translation::new(map.clone(), original, rewritten)
    }

    #[test]
    fn an_empty_rewrite_holds_with_one_anchor() {
        let mut one = PositionMap::new();
        one.inserted(0);
        assert_eq!(one.refusal("! only a comment\n", ""), None);
        let mut two = PositionMap::new();
        two.inserted(0).copied(0, 0);
        assert!(two.refusal("x\n", "").is_some());
    }

    #[test]
    fn an_offset_past_usize_is_refused_not_a_panic() {
        let mut map = PositionMap::new();
        map.copied(0, usize::MAX);
        let refused = map.refusal("abc", "abc").expect("refused");
        assert!(refused.contains("past the end"), "{refused}");
    }

    #[test]
    fn a_continuation_and_a_cut_come_back_to_the_file() {
        // `call f(a,` continued on line 2; line 2 past `b)` is cut.
        let original = "call f(a,\n     &b) junk\nx\n";
        let rewritten = "call f(a, &\n     &b)\nx\n";
        let mut map = PositionMap::new();
        map.copied(0, 0).inserted(9).copied(11, 9).copied(20, 23);
        let t = translation(&map, original, rewritten);
        assert_eq!(t.point(1, 6), Some((1, 6)));
        assert_eq!(t.point(1, 11), None, "the ` &` is the rewrite's");
        assert_eq!(t.point(2, 7), Some((2, 7)));
        assert_eq!(t.point(3, 1), Some((3, 1)), "after the cut");
        assert_eq!((t.start_line(3), t.end_line(3)), (Some(3), Some(3)));
        assert_eq!(t.text(0, 20), Some("call f(a,\n     &b)"));
        assert_eq!(t.text(0, 21), Some("call f(a,\n     &b) junk\n"));
    }

    #[test]
    fn a_wrapper_maps_to_nothing_and_an_end_in_it_to_the_file_before() {
        let original = "a\nb\n";
        let rewritten = "head\na\nb\n\ntail\n";
        let mut map = PositionMap::new();
        map.inserted(0).copied(5, 0).inserted(9);
        let t = translation(&map, original, rewritten);
        assert_eq!(t.start_line(1), None);
        assert_eq!(t.start_line(2), Some(1));
        assert_eq!(t.start_line(3), Some(2));
        assert_eq!(t.start_line(5), None);
        assert_eq!(t.end_line(5), Some(2), "the end of the file's text");
        assert_eq!(t.end_line(1), None);
        assert_eq!(t.text(0, rewritten.len()), Some("a\nb\n"));
    }

    #[test]
    fn a_span_is_placed_by_its_bytes_on_a_joined_line() {
        // The file's lines 1 and 2 joined into one line of the rewrite.
        let original = "a = 1\nb = 2\n";
        let rewritten = "a = 1; b = 2\n";
        let mut map = PositionMap::new();
        map.copied(0, 0).inserted(5).copied(7, 6);
        let t = translation(&map, original, rewritten);
        assert_eq!(t.span(7, 12), Some((2, 2)), "the second part is line 2");
        assert_eq!(t.span(5, 12), None, "it starts in the rewrite's `; `");
        assert_eq!(t.start_line(1), Some(1), "a line alone: its first");
    }

    #[test]
    fn a_map_that_goes_back_or_out_of_range_is_refused() {
        let (original, rewritten) = ("abcdef", "abcdefgh");
        let refused = |map: &PositionMap, why: &str| {
            let refusal = map.refusal(original, rewritten).unwrap_or_default();
            assert!(refusal.contains(why), "{refusal:?} names {why:?}");
        };
        refused(&PositionMap::new(), "empty");
        refused(PositionMap::new().copied(1, 0), "not 0");
        refused(
            PositionMap::new().copied(0, 0).copied(4, 2).copied(2, 4),
            "does not move forward",
        );
        refused(
            PositionMap::new().copied(0, 3).copied(2, 0),
            "goes back in the file",
        );
        refused(
            PositionMap::new().copied(0, 0),
            "reaching byte 8 of a 6-byte file",
        );
        refused(
            PositionMap::new().copied(0, 0).inserted(6).inserted(9),
            "naming byte 9 of a 8-byte rewrite",
        );
        let fine = PositionMap::new().copied(0, 0).inserted(6).clone();
        assert_eq!(fine.refusal(original, rewritten), None);
    }
}
