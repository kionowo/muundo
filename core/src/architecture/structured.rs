//! TOML, JSON (and JSON5) and YAML: one schema, three spellings.
//!
//! ```toml
//! version = 1
//!
//! [[container]]
//! name = "web"
//! paths = ["frontend/**"]
//!
//! [[container]]
//! name = "db"
//! kind = "database"
//! tables = ["*"]
//!
//! [[rule]]
//! from = "web"
//! to = "db"
//! allowed = false
//!
//! [[rule]]
//! from = "web"
//! to = "api"
//! required = true
//! ```
//!
//! An unknown key is refused: a misspelt `path` would otherwise leave an
//! element that owns no file, and every rule on it would hold.

use super::{unruled_named, Draft, DraftElement, DraftRelation, Format, Level, Problem};
use serde::de::IgnoredAny;
use serde::Deserialize;

/// The one version of the schema there is.
const VERSION: u32 = 1;

/// The document as written. Each list takes its singular name (TOML's
/// `[[container]]`) or its plural (`containers:` in YAML).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    version: u32,
    #[serde(default, alias = "people", alias = "persons")]
    person: Vec<RawElement>,
    #[serde(default, alias = "systems")]
    system: Vec<RawElement>,
    #[serde(default, alias = "containers")]
    container: Vec<RawElement>,
    #[serde(default, alias = "components")]
    component: Vec<RawElement>,
    #[serde(default, alias = "externals")]
    external: Vec<RawElement>,
    #[serde(default, alias = "rules")]
    rule: Vec<RawRule>,
    #[serde(default)]
    policy: Option<RawPolicy>,
}

/// An element as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawElement {
    name: String,
    /// Read by people; accepted and not used.
    #[serde(default, rename = "description")]
    _description: Option<IgnoredAny>,
    /// Read by people; accepted and not used.
    #[serde(default, rename = "technology")]
    _technology: Option<IgnoredAny>,
    /// The system a container is part of.
    #[serde(default)]
    system: Option<String>,
    /// The container a component is part of.
    #[serde(default)]
    container: Option<String>,
    /// `code` (the default) or `database`.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    tables: Vec<String>,
    #[serde(default)]
    serves: Vec<String>,
    #[serde(default)]
    modules: Vec<String>,
    /// What a person uses: read by people and drawn, never checked.
    #[serde(default)]
    uses: Vec<String>,
}

/// A rule as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    #[serde(default)]
    id: Option<String>,
    from: String,
    to: String,
    /// Whether the dependency is allowed. Left out only by a rule that is
    /// `required`, which allows it.
    #[serde(default)]
    allowed: Option<bool>,
    /// Whether the dependency must exist.
    #[serde(default)]
    required: bool,
    /// Elements inside `from` the rule does not apply to: each is an allowed
    /// relationship of its own, more specific than the rule.
    #[serde(default)]
    except: Vec<String>,
    /// Why, for the person reading the declaration. Not read by the check.
    #[serde(default, rename = "reason")]
    _reason: Option<IgnoredAny>,
}

/// The policy as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default)]
    unruled: Option<String>,
}

/// Read a structured declaration into `draft`.
pub(super) fn read(text: &str, format: Format, draft: &mut Draft) {
    let raw = match parse(text, format) {
        Ok(raw) => raw,
        Err(problem) => return draft.problems.push(problem),
    };
    let lists = [
        (raw.person, Level::Person),
        (raw.system, Level::System),
        (raw.container, Level::Container),
        (raw.component, Level::Component),
        (raw.external, Level::External),
    ];
    for (list, level) in lists {
        for element in list {
            add_element(element, level, draft);
        }
    }
    for rule in raw.rule {
        add_rule(rule, draft);
    }
    if let Some(value) = raw.policy.and_then(|p| p.unruled) {
        add_policy(&value, draft);
    }
}

/// The document, parsed in its language, of the one version this build reads.
fn parse(text: &str, format: Format) -> Result<Raw, Problem> {
    // A PARSER THAT RECURSES PER LEVEL is a stack an untrusted file can
    // exhaust: json5 does, with no limit of its own, and `[[[[…]]]]` aborted
    // the process instead of refusing the file. Refused here first, at the
    // limit every reader holds to. YAML is bounded by its own parser.
    let limit = crate::parser::MAX_NESTING_DEPTH;
    if format != Format::Yaml && crate::parser::import_resolver::json_nesting_depth(text) > limit {
        return Err(Problem::whole(
            "unparsable_declaration",
            format!("nested deeper than the {limit} levels a declaration may hold"),
        ));
    }
    let parsed: Result<Raw, String> = match format {
        Format::Toml => toml::from_str(text).map_err(|e| e.to_string()),
        Format::Yaml => serde_saphyr::from_str(text).map_err(|e| e.to_string()),
        _ => json5::from_str(text).map_err(|e| e.to_string()),
    };
    let raw = parsed.map_err(|message| Problem::whole("unparsable_declaration", message))?;
    if raw.version != VERSION {
        return Err(Problem::whole(
            "unsupported_version",
            format!(
                "version {} is not one this build reads; it reads {VERSION}",
                raw.version
            ),
        ));
    }
    Ok(raw)
}

/// `unruled = "allow" | "forbid"`.
fn add_policy(value: &str, draft: &mut Draft) {
    match unruled_named(value) {
        Some(policy) => draft.unruled = Some(policy),
        None => draft.problems.push(Problem::whole(
            "invalid_value",
            format!("`unruled` is `allow` or `forbid`, not `{value}`"),
        )),
    }
}

/// One element into the draft. A structured file has no line numbers to
/// give, so a problem names the element instead.
fn add_element(raw: RawElement, level: Level, draft: &mut Draft) {
    let database = match raw.kind.as_deref() {
        None | Some("code") => false,
        Some("database") => true,
        Some(other) => {
            draft.problems.push(Problem::whole(
                "invalid_value",
                format!(
                    "`{}` has kind `{other}`; a kind is `code` or `database`",
                    raw.name
                ),
            ));
            false
        }
    };
    if level != Level::Person && !raw.uses.is_empty() {
        draft.problems.push(Problem::whole(
            "invalid_value",
            format!(
                "`{}` says what it uses; only a person does — between elements of code, a rule says it",
                raw.name
            ),
        ));
    }
    draft.element(DraftElement {
        id: raw.name,
        level: Some(level),
        database,
        parent: raw.container.or(raw.system),
        paths: raw.paths,
        tables: raw.tables,
        serves: raw.serves,
        modules: raw.modules,
        uses: raw.uses,
        line: 0,
    });
}

/// One rule into the draft, and an allowed relationship for each exception.
fn add_rule(raw: RawRule, draft: &mut Draft) {
    let id = raw
        .id
        .unwrap_or_else(|| format!("{} -> {}", raw.from, raw.to));
    let Some(allowed) = raw.allowed.or(raw.required.then_some(true)) else {
        return draft.problems.push(Problem::whole(
            "invalid_value",
            format!("rule `{id}` says neither `allowed = true|false` nor `required = true`"),
        ));
    };
    if raw.required && !raw.except.is_empty() {
        return draft.problems.push(Problem::whole(
            "invalid_value",
            format!("rule `{id}` is required and has exceptions; an exception only narrows a forbidding rule"),
        ));
    }
    for except in raw.except {
        draft.relations.push(DraftRelation {
            id: Some(format!("{id} (except {except})")),
            ..DraftRelation::new(except, raw.to.clone(), !allowed, 0)
        });
    }
    draft.relations.push(DraftRelation {
        id: Some(id),
        required: raw.required,
        ..DraftRelation::new(raw.from, raw.to, allowed, 0)
    });
}
