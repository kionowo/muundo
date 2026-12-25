//! C++ macros that stand for syntax: a namespace opened or closed, `try`,
//! `catch`.
//!
//! fmt writes `FMT_BEGIN_NAMESPACE` where it means `namespace fmt { inline
//! namespace v12 {`, and nlohmann/json writes `NLOHMANN_JSON_NAMESPACE_BEGIN`
//! the same way. No grammar can read a macro, so the line is blanked before
//! the parse and the namespace goes with it: fmt's `detail::write` was
//! declared at the top level, and every call written `fmt::…` reached
//! nothing. `FMT_TRY { flush(); } FMT_CATCH(...) {}` is no statement the
//! grammar knows either, and the brace it lost there closed `detail` a
//! thousand lines early.
//!
//! A tree that defines such a macro says what it stands for, often in
//! another file. The C++ files using one are read a second time, with each
//! written as the syntax it stands for over its own bytes, so every position
//! stays where it was: the namespace line as `namespace fmt {`, the closing
//! line as `}`, `FMT_TRY` as `try` and `FMT_CATCH(...)` as `catch    (...)`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// The syntax a macro's whole body stands for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MacroSyntax {
    /// `namespace fmt { inline namespace v12 {`: the namespaces it names, in
    /// order, and the inline ones it opens besides. An inline namespace adds
    /// nothing to a name, so only the named ones are written back.
    Opens {
        /// The namespaces that are not inline, outermost first.
        named: Vec<String>,
        /// Each inline namespace it opens, by its name where the body writes
        /// one and not by another macro.
        inline: Vec<Option<String>>,
    },
    /// `} }`: how many namespaces it closes.
    Closes(usize),
    /// `try`, or `catch (x)` for a macro taking `x`: the keyword it is.
    Keyword(String),
}

impl MacroSyntax {
    /// How many braces it opens or closes; none for a keyword.
    fn braces(&self) -> usize {
        match self {
            Self::Opens { named, inline } => named.len() + inline.len(),
            Self::Closes(n) => *n,
            Self::Keyword(_) => 0,
        }
    }
}

/// Every `#define` of a text whose body stands for syntax, with its name.
/// Comments in the body are read as the preprocessor reads them, as nothing.
pub(crate) fn defined_in(source: &str) -> Vec<(String, MacroSyntax)> {
    let mut found = Vec::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let Some(rest) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let Some(mut rest) = rest.trim_start().strip_prefix("define") else {
            continue;
        };
        let mut body = String::new();
        loop {
            let continued = rest.trim_end().strip_suffix('\\');
            let text = continued.unwrap_or(rest);
            body.push_str(text.split_once("//").map_or(text, |(code, _)| code));
            body.push(' ');
            match continued {
                Some(_) => rest = lines.next().unwrap_or_default(),
                None => break,
            }
        }
        if let Some(defined) = a_syntax_macro(&without_block_comments(&body)) {
            found.push(defined);
        }
    }
    found
}

/// A text with each `/* … */` replaced by a space.
fn without_block_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("/*") {
        out.push_str(before);
        out.push(' ');
        rest = after.split_once("*/").map_or("", |(_, tail)| tail);
    }
    out.push_str(rest);
    out
}

/// The name and syntax of `NAME body` or `NAME(x) body`, written after
/// `#define`. The name is one the parse blanks when it stands alone on a
/// line: capitals, digits and `_`, three characters at least.
fn a_syntax_macro(text: &str) -> Option<(String, MacroSyntax)> {
    if !text.starts_with([' ', '\t']) {
        return None;
    }
    let text = text.trim_start();
    let name_end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let (name, body) = text.split_at(name_end);
    if !a_macro_name(name) {
        return None;
    }
    let shape = match body.strip_prefix('(') {
        Some(parameters) => a_catch(parameters),
        None => closes(body).or_else(|| opens(body)).or_else(|| a_try(body)),
    }?;
    Some((name.to_string(), shape))
}

/// A name in capitals, digits and `_`, three characters at least.
fn a_macro_name(name: &str) -> bool {
    name.len() >= 3
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// `} }`: nothing but closing braces.
fn closes(body: &str) -> Option<MacroSyntax> {
    let body = body.trim();
    let all_braces = !body.is_empty() && body.chars().all(|c| c == '}' || c.is_whitespace());
    all_braces.then(|| MacroSyntax::Closes(body.matches('}').count()))
}

/// `namespace a { inline namespace v1 {`: nothing but namespaces opened. An
/// inline one may be named by another macro; a named one must be a plain
/// name or a `a::b` path.
fn opens(body: &str) -> Option<MacroSyntax> {
    let body = body.trim();
    let mut named = Vec::new();
    let mut inline = Vec::new();
    for part in body.split_terminator('{') {
        let words: Vec<&str> = part.split_whitespace().collect();
        match words.as_slice() {
            ["inline", "namespace", name] if a_path(name) && !a_macro_name(name) => {
                inline.push(Some(name.to_string()))
            }
            ["inline", "namespace", _, ..] => inline.push(None),
            ["namespace", name] if a_path(name) => named.push(name.to_string()),
            _ => return None,
        }
    }
    (body.ends_with('{') && !named.is_empty()).then_some(MacroSyntax::Opens { named, inline })
}

/// `fmt` or `a::b`.
fn a_path(name: &str) -> bool {
    name.split("::")
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// `try`, and nothing else.
fn a_try(body: &str) -> Option<MacroSyntax> {
    (body.trim() == "try").then(|| MacroSyntax::Keyword("try".to_string()))
}

/// `x) catch (x)`, after the `(` of the parameters: one parameter, caught
/// whole.
fn a_catch(parameters: &str) -> Option<MacroSyntax> {
    let (parameter, body) = parameters.split_once(')')?;
    let parameter = parameter.trim();
    let caught = body
        .trim()
        .strip_prefix("catch")?
        .trim_start()
        .strip_prefix('(')?;
    let caught = caught.trim_end().strip_suffix(')')?.trim();
    let one = !parameter.is_empty() && !parameter.contains(',') && caught == parameter;
    one.then(|| MacroSyntax::Keyword("catch".to_string()))
}

/// What the tree's syntax macros are written back as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SyntaxMacros {
    /// A line holding the macro alone is written as this.
    lines: BTreeMap<String, String>,
    /// The macro is written as this keyword wherever it is a word.
    words: BTreeMap<String, String>,
    /// The inline namespaces a line written back opens, by the path a call
    /// writes them at: `fmt::v12`.
    inline: BTreeMap<String, Vec<String>>,
    /// What the whole tree defines: the decoration macros the C and C++ parse
    /// blanks, and the names it weighs an `#if` by — see
    /// [`crate::c_decoration`].
    tree: std::sync::Arc<crate::c_decoration::TreeMacros>,
}

impl SyntaxMacros {
    /// A table written by hand.
    #[cfg(test)]
    pub(crate) fn of(lines: &[(&str, &str)], words: &[(&str, &str)]) -> Self {
        let owned = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(name, text)| (name.to_string(), text.to_string()))
                .collect()
        };
        Self {
            lines: owned(lines),
            words: owned(words),
            inline: BTreeMap::new(),
            tree: Default::default(),
        }
    }

    /// The same table, with what the tree defines.
    pub(crate) fn with_tree(
        mut self,
        tree: std::sync::Arc<crate::c_decoration::TreeMacros>,
    ) -> Self {
        self.tree = tree;
        self
    }

    /// What the tree defines.
    pub(crate) fn tree(&self) -> &crate::c_decoration::TreeMacros {
        &self.tree
    }

    /// Whether the table changes how nothing is read.
    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.words.is_empty() && self.tree.is_empty()
    }

    /// Where a line holding one namespace macro alone starts it, and what it
    /// is written as. The text is never longer than the macro's name.
    pub(crate) fn line_written(&self, line: &[u8]) -> Option<(usize, &str)> {
        let text = std::str::from_utf8(line).ok()?;
        let from = text.len() - text.trim_start().len();
        let name = text.trim();
        self.lines
            .get(name)
            .filter(|written| written.len() <= name.len())
            .map(|written| (from, written.as_str()))
    }

    /// Write each macro that stands for a keyword as that keyword, over its
    /// own bytes, outside the preprocessor's lines.
    pub(crate) fn write_the_keywords(&self, text: &mut [u8]) {
        if self.words.is_empty() {
            return;
        }
        let mut at = 0usize;
        while at < text.len() {
            let line_end = text[at..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(text.len(), |n| at + n + 1);
            if !text[at..line_end].trim_ascii_start().starts_with(b"#") {
                self.write_the_keywords_of_a_line(&mut text[at..line_end]);
            }
            at = line_end;
        }
    }

    /// [`Self::write_the_keywords`] on one line.
    fn write_the_keywords_of_a_line(&self, line: &mut [u8]) {
        let mut at = 0usize;
        while at < line.len() {
            if !(line[at].is_ascii_uppercase()
                && (at == 0 || !crate::c_decoration::is_word(line[at - 1])))
            {
                at += 1;
                continue;
            }
            let end = at
                + line[at..]
                    .iter()
                    .position(|b| !crate::c_decoration::is_word(*b))
                    .unwrap_or(line.len() - at);
            let word = std::str::from_utf8(&line[at..end]).unwrap_or_default();
            if let Some(keyword) = self.words.get(word).filter(|k| k.len() <= word.len()) {
                line[at..end].fill(b' ');
                line[at..at + keyword.len()].copy_from_slice(keyword.as_bytes());
            }
            at = end;
        }
    }

    /// The inline namespaces the lines of a text written back open: the
    /// grammar never sees them, and `fmt::v12::format` names `fmt::format`.
    pub(crate) fn inline_namespaces_opened(&self, source: &str) -> Vec<String> {
        let mut opened: BTreeSet<&String> = BTreeSet::new();
        for line in source.lines() {
            if let Some(paths) = self.inline.get(line.trim()) {
                opened.extend(paths);
            }
        }
        opened.into_iter().cloned().collect()
    }

    /// The inline namespaces one line holding a namespace macro alone opens.
    pub(crate) fn inline_namespaces_of_a_line(&self, line: &str) -> Option<&Vec<String>> {
        self.inline.get(line.trim())
    }

    /// Whether a C++ text reads differently with the table: it writes one of
    /// its macros alone on a line, or one of its keywords.
    pub(crate) fn reads_again(&self, source: &str) -> bool {
        let a_line = || {
            source
                .lines()
                .any(|line| self.lines.contains_key(line.trim()))
        };
        let a_word = || self.words.keys().any(|word| source.contains(word.as_str()));
        a_line() || a_word()
    }

    /// A digest of the whole table, for the key of a parse made with it.
    pub(crate) fn digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for part in ["tree", self.tree.digest()] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        let inline: BTreeMap<String, String> = self
            .inline
            .iter()
            .map(|(name, paths)| (name.clone(), paths.join(" ")))
            .collect();
        for (kind, table) in [
            ("lines", &self.lines),
            ("words", &self.words),
            ("inline", &inline),
        ] {
            for part in std::iter::once(kind)
                .chain(table.iter().flat_map(|(n, t)| [n.as_str(), t.as_str()]))
            {
                hasher.update(&(part.len() as u64).to_le_bytes());
                hasher.update(part.as_bytes());
            }
        }
        hasher.finalize().to_hex().to_string()
    }
}

/// Whether a file's definitions reach other files: a header does, a source
/// file defines for itself. nlohmann/json's `tests/abi/config/custom.cpp`
/// defines its own `NLOHMANN_JSON_NAMESPACE_BEGIN`, which no other file sees;
/// read as the tree's, it disagreed with the library's and left both blank.
pub(crate) fn defines_for_others(file_path: &str) -> bool {
    let extension = file_path.rsplit_once('.').map_or("", |(_, e)| e);
    !["c", "cc", "cpp", "cxx", "c++", "cu"]
        .iter()
        .any(|source| extension.eq_ignore_ascii_case(source))
}

/// The table of the definitions the tree's C and C++ files hold, or `None`
/// where no macro can be written back.
///
/// Two definitions of one name that disagree leave it as it was; one that
/// stands for nothing here — `#define FMT_TRY if (true)` beside `#define
/// FMT_TRY try` — is not read as disagreeing, since either reads as the same
/// statement.
///
/// A namespace macro is written back only beside its pair. Openers and
/// closers are paired by how many braces they hold, and a pair is kept when
/// every opener of that count names the same number of namespaces and its
/// text fits on the macro's own line. Left unpaired, an opener would read the
/// rest of the file as one unclosed namespace.
pub(crate) fn the_table<'d>(
    defined: impl Iterator<Item = &'d (String, MacroSyntax)>,
) -> Option<SyntaxMacros> {
    let mut by_name: BTreeMap<&str, BTreeSet<&MacroSyntax>> = BTreeMap::new();
    for (name, shape) in defined {
        by_name.entry(name).or_default().insert(shape);
    }
    let agreed: BTreeMap<&str, &MacroSyntax> = by_name
        .into_iter()
        .filter_map(|(name, shapes)| one_shape(&shapes).map(|shape| (name, shape)))
        .collect();
    let mut table = SyntaxMacros::default();
    for (name, shape) in &agreed {
        if let MacroSyntax::Keyword(keyword) = shape {
            if keyword.len() <= name.len() {
                table.words.insert(name.to_string(), keyword.clone());
            }
        }
    }
    let counts: BTreeSet<usize> = agreed
        .values()
        .map(|shape| shape.braces())
        .filter(|n| *n > 0)
        .collect();
    for braces in counts {
        let pair: Vec<(&str, &MacroSyntax)> = agreed
            .iter()
            .filter(|(_, shape)| shape.braces() == braces)
            .map(|(name, shape)| (*name, *shape))
            .collect();
        table.lines.extend(a_pair_written_back(&pair));
    }
    for (name, shape) in &agreed {
        let MacroSyntax::Opens { named, inline } = shape else {
            continue;
        };
        let paths: Vec<String> = inline
            .iter()
            .flatten()
            .map(|leaf| format!("{}::{leaf}", named.join("::")))
            .collect();
        if table.lines.contains_key(*name) && !paths.is_empty() {
            table.inline.insert(name.to_string(), paths);
        }
    }
    let any = !table.lines.is_empty() || !table.words.is_empty();
    any.then_some(table)
}

/// The table one file reads with: the tree's, where the file `#define`s a name
/// its own definitions stand instead. A macro redefined after `#undef` opens
/// the namespace the file says it does, and one redefined as anything else is
/// no syntax here. Without the `#define`, an `#undef` changes nothing: a header
/// that cleans up after itself has used the macro by then.
pub(crate) fn the_table_of_a_file(
    shared: &[(String, MacroSyntax)],
    own: &[(String, MacroSyntax)],
    source: &str,
) -> Option<SyntaxMacros> {
    let redefined = names_defined_in(source);
    the_table(
        shared
            .iter()
            .filter(|(name, _)| !redefined.contains(name.as_str()))
            .chain(own),
    )
}

/// Every name a text `#define`s, whatever it stands for.
fn names_defined_in(source: &str) -> BTreeSet<&str> {
    source
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix('#')?;
            let rest = rest.trim_start().strip_prefix("define")?.trim_start();
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            Some(&rest[..end])
        })
        .collect()
}

/// The one shape every definition of a name agrees on, if they do.
fn one_shape<'s>(shapes: &BTreeSet<&'s MacroSyntax>) -> Option<&'s MacroSyntax> {
    match shapes.iter().collect::<Vec<_>>().as_slice() {
        [only] => Some(**only),
        _ => None,
    }
}

/// The openers and closers of one brace count, each with the text its line is
/// read as, or nothing where they cannot all be written back.
fn a_pair_written_back(pair: &[(&str, &MacroSyntax)]) -> Vec<(String, String)> {
    let opened: BTreeSet<usize> = pair
        .iter()
        .filter_map(|(_, shape)| match shape {
            MacroSyntax::Opens { named, .. } => Some(named.len()),
            _ => None,
        })
        .collect();
    let has_a_closer = pair
        .iter()
        .any(|(_, shape)| matches!(shape, MacroSyntax::Closes(_)));
    if opened.len() != 1 || !has_a_closer {
        return Vec::new();
    }
    let written: Vec<(String, String)> = pair
        .iter()
        .map(|(name, shape)| {
            let text = match shape {
                MacroSyntax::Opens { named, .. } => format!("namespace {} {{", named.join("::")),
                _ => "}".to_string(),
            };
            (name.to_string(), text)
        })
        .collect();
    let all_fit = written.iter().all(|(name, text)| text.len() <= name.len());
    if all_fit {
        written
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_define_that_stands_for_syntax_is_read_whole() {
        let source = "#  define FMT_BEGIN_NAMESPACE \\\n    namespace fmt {           \\\n    inline namespace v12 {\n\
                      #define FMT_END_NAMESPACE \\\n  }                       \\\n  }\n\
                      #define NOT_ONE(x) namespace x {\n#define FMT_API __attribute__((visibility(\"default\")))\n\
                      #define NL_END \\\n    }  /* namespace (inline namespace) */ \\\n    }  // namespace nlohmann\n\
                      #  define FMT_TRY try\n#  define FMT_CATCH(x) catch (x)\n#  define FMT_TRY_NOT if (true)\n";
        assert_eq!(
            defined_in(source),
            vec![
                (
                    "FMT_BEGIN_NAMESPACE".to_string(),
                    MacroSyntax::Opens {
                        named: vec!["fmt".to_string()],
                        inline: vec![Some("v12".to_string())]
                    }
                ),
                ("FMT_END_NAMESPACE".to_string(), MacroSyntax::Closes(2)),
                ("NL_END".to_string(), MacroSyntax::Closes(2)),
                (
                    "FMT_TRY".to_string(),
                    MacroSyntax::Keyword("try".to_string())
                ),
                (
                    "FMT_CATCH".to_string(),
                    MacroSyntax::Keyword("catch".to_string())
                ),
            ]
        );
    }

    #[test]
    fn an_inline_namespace_named_by_a_macro_is_still_one() {
        let body = " NLOHMANN_JSON_NAMESPACE_BEGIN namespace nlohmann { inline namespace \
                    NLOHMANN_JSON_NAMESPACE_CONCAT( NLOHMANN_JSON_ABI_TAGS, NLOHMANN_JSON_NAMESPACE_VERSION) {";
        assert_eq!(
            a_syntax_macro(body),
            Some((
                "NLOHMANN_JSON_NAMESPACE_BEGIN".to_string(),
                MacroSyntax::Opens {
                    named: vec!["nlohmann".to_string()],
                    inline: vec![None]
                }
            ))
        );
    }

    #[test]
    fn a_body_that_does_more_is_no_syntax_macro() {
        assert_eq!(a_syntax_macro(" NS_A namespace a { int x; }"), None);
        assert_eq!(a_syntax_macro(" NS_A namespace { "), None);
        assert_eq!(
            a_syntax_macro(" NS_A inline namespace v1 {"),
            None,
            "nothing to name"
        );
        assert_eq!(a_syntax_macro(" NS_A"), None);
        assert_eq!(
            a_syntax_macro(" begin_ns namespace a {"),
            None,
            "no line the parse blanks"
        );
        assert_eq!(a_syntax_macro(" JSON_CATCH(e, f) catch(e)"), None);
        assert_eq!(a_syntax_macro(" JSON_CATCH(e) catch(...)"), None);
        assert_eq!(
            a_syntax_macro(" NS_A namespace a::b {"),
            Some((
                "NS_A".to_string(),
                MacroSyntax::Opens {
                    named: vec!["a::b".to_string()],
                    inline: vec![]
                }
            ))
        );
    }

    #[test]
    fn a_pair_is_written_back_only_whole_and_only_where_it_fits() {
        let opens = MacroSyntax::Opens {
            named: vec!["fmt".to_string()],
            inline: vec![Some("v12".to_string())],
        };
        let closes = MacroSyntax::Closes(2);
        assert_eq!(
            a_pair_written_back(&[
                ("FMT_BEGIN_NAMESPACE", &opens),
                ("FMT_END_NAMESPACE", &closes)
            ]),
            vec![
                (
                    "FMT_BEGIN_NAMESPACE".to_string(),
                    "namespace fmt {".to_string()
                ),
                ("FMT_END_NAMESPACE".to_string(), "}".to_string()),
            ]
        );
        assert!(
            a_pair_written_back(&[("FMT_BEGIN_NAMESPACE", &opens)]).is_empty(),
            "no closer"
        );
        assert!(
            a_pair_written_back(&[("NS_B", &opens), ("NS_E", &closes)]).is_empty(),
            "`namespace fmt {{` does not fit on a line holding `NS_B`"
        );
    }

    #[test]
    fn a_file_reads_its_own_definition_before_the_trees() {
        let shape = |name: &str| MacroSyntax::Opens {
            named: vec![name.to_string()],
            inline: vec![],
        };
        let shared = vec![
            ("LIB_BEGIN_NAMESPACE".to_string(), shape("lib")),
            ("LIB_END_NAMESPACE_".to_string(), MacroSyntax::Closes(1)),
        ];
        let own = vec![("LIB_BEGIN_NAMESPACE".to_string(), shape("custom"))];
        let text = "#undef LIB_BEGIN_NAMESPACE\n#define LIB_BEGIN_NAMESPACE namespace custom {\n";
        let table = the_table_of_a_file(&shared, &own, text).expect("a table");
        assert_eq!(
            table.line_written(b"LIB_BEGIN_NAMESPACE\n"),
            Some((0, "namespace custom {"))
        );

        let nothing = "#undef LIB_BEGIN_NAMESPACE\n#define LIB_BEGIN_NAMESPACE\n";
        assert!(
            the_table_of_a_file(&shared, &[], nothing).is_none(),
            "redefined as no syntax"
        );

        let table = the_table_of_a_file(&shared, &[], "#undef LIB_BEGIN_NAMESPACE\n");
        assert_eq!(
            table
                .expect("a table")
                .line_written(b"LIB_BEGIN_NAMESPACE\n"),
            Some((0, "namespace lib {")),
            "an #undef alone is a header cleaning up"
        );
    }

    #[test]
    fn a_namespace_macro_says_which_inline_namespaces_it_opens() {
        let defined = defined_in(
            "#define FMT_BEGIN_NAMESPACE namespace fmt { inline namespace v12 {\n\
             #define FMT_END_NAMESPACE } }\n",
        );
        let table = the_table(defined.iter()).expect("a table");
        assert_eq!(
            table.inline_namespaces_opened("FMT_BEGIN_NAMESPACE\nvoid f();\nFMT_END_NAMESPACE\n"),
            vec!["fmt::v12".to_string()]
        );
        assert!(table.inline_namespaces_opened("void f();\n").is_empty());
    }

    #[test]
    fn only_a_header_defines_for_other_files() {
        assert!(defines_for_others("include/fmt/core.h"));
        assert!(defines_for_others("include/nlohmann/detail/abi_macros.hpp"));
        assert!(!defines_for_others("tests/abi/config/custom.cpp"));
        assert!(!defines_for_others("src/os.cc"));
    }

    #[test]
    fn a_keyword_is_written_over_the_macro_and_nowhere_else() {
        let table = SyntaxMacros::of(&[], &[("FMT_TRY", "try"), ("FMT_CATCH", "catch")]);
        let mut text =
            b"  FMT_TRY { f(); }\n  FMT_CATCH(...) {}\n#define FMT_TRY try\nMY_FMT_TRY();\n"
                .to_vec();
        table.write_the_keywords(&mut text);
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "  try     { f(); }\n  catch    (...) {}\n#define FMT_TRY try\nMY_FMT_TRY();\n"
        );
    }
}
