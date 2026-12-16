//! Shared metadata and body-query parser.
//!
//! Keeping this grammar outside the UI and CLI prevents a filter typed in one
//! surface from silently meaning something different in another.

use std::collections::HashSet;

use time::OffsetDateTime;

use crate::clock::parse_since;
use crate::model::{SessionSummary, SourceId};
/// The archived / live / query gate, without the subagent rule.
///
/// Shared by both frontends: the TUI's toggles and the CLI's flags mean the
/// same thing because they both end up here.
///
/// The one statement of what a given view considers visible; App supplies
/// the toggles, and [`Query`] owns the grammar.
pub struct Filters<'a> {
    pub query: &'a Query,
    /// Rows the last full-text search matched, by key.
    pub hits: Option<&'a HashSet<(SourceId, String)>>,
    pub show_archived: bool,
    pub live_only: bool,
}

pub fn eligible(session: &SessionSummary, filters: &Filters<'_>) -> bool {
    eligible_with_title(session, filters, session.title.as_deref())
}

/// Callers that cannot disclose titles must exclude them from free text too.
pub(crate) fn eligible_with_title(
    session: &SessionSummary,
    filters: &Filters<'_>,
    title: Option<&str>,
) -> bool {
    if !filters.query.has_archived_filter() && !filters.show_archived && session.archived {
        return false;
    }
    if filters.live_only && !session.liveness.is_running() {
        return false;
    }
    if let Some(hits) = filters.hits
        && (!session.is_local() || !hits.contains(&(session.source, session.id.clone())))
    {
        return false;
    }
    filters.query.matches_with_title(session, title)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Equal,
    Greater,
    Less,
}

/// Tolerance for `cost:` equality, in dollars.
///
/// Recorded costs are sums of per-message floats, so a session priced at
/// exactly `0.3` may be stored as `0.30000000000000004`. A nano-dollar is far
/// below any real price difference and far above summation noise, so `cost:0.3`
/// matches what the user sees while exact inputs keep matching exactly.
const COST_EPSILON: f64 = 1e-9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Archived {
    Yes,
    No,
    Only,
}

#[derive(Clone, Debug)]
enum Predicate {
    Source(String),
    /// Origin display label. `local` requires a genuinely local row, not
    /// merely an absent label on a forwarded row.
    Host(String),
    Workspace(String),
    Model(String),
    Branch(String),
    Id(String),
    After(OffsetDateTime),
    Before(OffsetDateTime),
    Cost(Comparison, f64),
    Live(bool),
    Archived(Archived),
}

/// A parsed list/search filter.
///
/// `body:` terms deliberately remain separate: tier-1 summaries cannot answer
/// them, while the FTS index can. All other predicates are conjunctive.
pub struct Query {
    predicates: Vec<Predicate>,
    free_terms: Vec<String>,
    body_terms: Vec<String>,
    has_archived_filter: bool,
    /// Terms that looked like `key:value` but became free text, said in
    /// words: the degradation is silent in the result set otherwise.
    warnings: Vec<String>,
}

impl Query {
    /// Never fails: an unparseable term degrades to free text, and
    /// [`Query::warnings`] says so. Calendar words (`today`, `yesterday`)
    /// start at UTC midnight; [`Query::parse_at`] picks another clock.
    pub fn parse(input: &str) -> Self {
        Self::parse_at(input, OffsetDateTime::now_utc())
    }

    /// [`Query::parse`] relative to `now`, whose offset decides where a
    /// calendar day starts.
    pub fn parse_at(input: &str, now: OffsetDateTime) -> Self {
        let mut query = Self {
            predicates: Vec::new(),
            free_terms: Vec::new(),
            body_terms: Vec::new(),
            has_archived_filter: false,
            warnings: Vec::new(),
        };

        for (term, balanced) in tokenize(input) {
            // Only a known key makes a malformed term a filter that was
            // dropped; anything else is ordinary free text.
            let filter = term
                .split_once(':')
                .is_some_and(|(key, _)| is_filter_key(&key.to_ascii_lowercase()));
            if !balanced {
                if filter {
                    query.warnings.push(format!(
                        "unterminated quote in {term:?}; searched as free text"
                    ));
                }
                query.add_free(&term);
                continue;
            }
            let Some((key, value)) = term.split_once(':') else {
                query.add_free(&term);
                continue;
            };
            if key.is_empty() || value.is_empty() {
                if filter {
                    query
                        .warnings
                        .push(format!("empty value in {term:?}; searched as free text"));
                }
                query.add_free(&term);
                continue;
            }

            let key = key.to_ascii_lowercase();
            let parsed = match key.as_str() {
                "source" | "agent" => Some(Predicate::Source(fold(value))),
                "ws" | "workspace" => Some(Predicate::Workspace(fold(value))),
                "host" | "machine" => Some(Predicate::Host(fold(value))),
                "model" => Some(Predicate::Model(fold(value))),
                "branch" => Some(Predicate::Branch(fold(value))),
                "id" => Some(Predicate::Id(value.to_owned())),
                "after" => parse_since(value, now).map(Predicate::After),
                "before" => parse_since(value, now).map(Predicate::Before),
                "cost" => parse_cost(value)
                    .map(|(comparison, amount)| Predicate::Cost(comparison, amount)),
                "live" => parse_bool(value).map(Predicate::Live),
                "archived" => parse_archived(value).map(Predicate::Archived),
                "body" => {
                    query.body_terms.push(value.to_owned());
                    continue;
                }
                _ => {
                    query.warnings.push(format!(
                        "unknown filter key {key:?} in {term:?}; searched as free text"
                    ));
                    query.add_free(&term);
                    continue;
                }
            };

            if let Some(predicate) = parsed {
                if matches!(predicate, Predicate::Archived(_)) {
                    query.has_archived_filter = true;
                }
                query.predicates.push(predicate);
            } else {
                query.warnings.push(format!(
                    "unreadable value in {term:?}; searched as free text"
                ));
                query.add_free(&term);
            }
        }

        // Preserve the order of host prefixes exposed by hosts().
        query.predicates.sort_by_key(|predicate| {
            matches!(
                predicate,
                Predicate::Host(_)
                    | Predicate::Workspace(_)
                    | Predicate::Model(_)
                    | Predicate::Branch(_)
            )
        });
        query
    }

    pub fn is_empty(&self) -> bool {
        self.predicates.is_empty() && self.free_terms.is_empty() && self.body_terms.is_empty()
    }

    /// Metadata predicate. `body:` terms are ignored here.
    pub fn matches(&self, session: &SessionSummary) -> bool {
        self.matches_with_title(session, session.title.as_deref())
    }

    fn matches_with_title(&self, session: &SessionSummary, title: Option<&str>) -> bool {
        if !self.predicates.iter().all(|predicate| match predicate {
            Predicate::Source(value) => session.source.name().starts_with(value),
            Predicate::Host(value) => {
                if session.is_local() {
                    "local".starts_with(value)
                } else {
                    session
                        .origin_label
                        .as_deref()
                        .is_some_and(|host| starts_folded(host, value))
                }
            }
            Predicate::Workspace(value) => session
                .workspace
                .as_ref()
                .is_some_and(|path| contains_folded(&path.to_string_lossy(), value)),
            Predicate::Model(value) => session
                .model
                .as_deref()
                .is_some_and(|model| contains_folded(model, value)),
            Predicate::Branch(value) => session
                .branch
                .as_deref()
                .is_some_and(|branch| contains_folded(branch, value)),
            Predicate::Id(value) => session.id.starts_with(value),
            Predicate::After(time) => session.updated >= *time,
            Predicate::Before(time) => session.updated <= *time,
            Predicate::Cost(comparison, amount) => {
                session.usage.is_some_and(|usage| match comparison {
                    Comparison::Equal => (usage.cost - *amount).abs() < COST_EPSILON,
                    Comparison::Greater => usage.cost > *amount,
                    Comparison::Less => usage.cost < *amount,
                })
            }
            Predicate::Live(wanted) => session.liveness.is_running() == *wanted,
            Predicate::Archived(wanted) => match wanted {
                Archived::Yes | Archived::Only => session.archived,
                Archived::No => !session.archived,
            },
        }) {
            return false;
        }
        if self.free_terms.is_empty() {
            return true;
        }
        let workspace = session
            .workspace
            .as_deref()
            .map(|path| path.to_string_lossy());
        let fields = [
            title,
            workspace.as_deref(),
            Some(session.source.name()),
            session.origin_label.as_deref(),
        ];
        self.free_terms.iter().all(|term| {
            if term.contains('\n') {
                return matches_multiline(fields, term);
            }
            fields
                .iter()
                .flatten()
                .any(|field| contains_folded(field, term))
        })
    }

    /// Input for [`crate::storage::index::Index::search`], containing `body:` terms and
    /// bare words. `Index` owns FTS5 escaping, so this remains ordinary user
    /// input instead of exposing FTS operators here.
    pub fn body_query(&self) -> Option<String> {
        self.body_terms
            .iter()
            .chain(&self.free_terms)
            .cloned()
            .reduce(|mut all, term| {
                all.push(' ');
                all.push_str(&term);
                all
            })
    }

    /// True when a body constraint requires the FTS index.
    pub fn needs_index(&self) -> bool {
        !self.body_terms.is_empty()
    }

    /// Whether `matches` already decided archived visibility.
    ///
    /// An explicit `archived:` predicate wins over the TUI/CLI archived toggle;
    /// callers should apply that toggle only when this returns `false`.
    pub fn has_archived_filter(&self) -> bool {
        self.has_archived_filter
    }

    /// What parsing degraded to free text, one sentence per term.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Every `host:` value, folded as matched: a prefix of a display label,
    /// or of `local`.
    pub fn hosts(&self) -> impl Iterator<Item = &str> {
        self.predicates
            .iter()
            .filter_map(|predicate| match predicate {
                Predicate::Host(value) => Some(value.as_str()),
                _ => None,
            })
    }

    fn add_free(&mut self, term: &str) {
        if !term.is_empty() {
            self.free_terms.push(fold(term));
        }
    }
}

/// Every key [`Query::parse`] reads as a filter, aliases included.
fn is_filter_key(key: &str) -> bool {
    matches!(
        key,
        "source"
            | "agent"
            | "ws"
            | "workspace"
            | "host"
            | "machine"
            | "model"
            | "branch"
            | "id"
            | "after"
            | "before"
            | "cost"
            | "live"
            | "archived"
            | "body"
    )
}

fn tokenize(input: &str) -> Vec<(String, bool)> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut quoted = false;

    for character in input.chars() {
        match character {
            '"' => quoted = !quoted,
            character if character.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    terms.push((std::mem::take(&mut current), true));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        terms.push((current, !quoted));
    } else if quoted {
        terms.push(("\"".into(), false));
    }
    terms
}

// Needles have already been lowercased by the parser.
fn starts_folded(text: &str, needle: &str) -> bool {
    if text.is_ascii() && needle.is_ascii() {
        text.as_bytes()
            .get(..needle.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle.as_bytes()))
    } else {
        text.to_lowercase().starts_with(needle)
    }
}

fn contains_folded(text: &str, needle: &str) -> bool {
    if text.is_ascii() && needle.is_ascii() {
        let Some((&first, rest)) = needle.as_bytes().split_first() else {
            return true;
        };
        let mut bytes = text.as_bytes();
        while bytes.len() >= needle.len() {
            if bytes[0].to_ascii_lowercase() == first
                && bytes[1..needle.len()].eq_ignore_ascii_case(rest)
            {
                return true;
            }
            bytes = &bytes[1..];
        }
        false
    } else {
        text.to_lowercase().contains(needle)
    }
}

// Quoted terms can span the newlines separating searchable fields. Stream
// those separators too, without constructing a combined search string.
fn matches_multiline(fields: [Option<&str>; 4], needle: &str) -> bool {
    use std::borrow::Cow;
    let fields = fields.map(|field| {
        field.map(|text| {
            if text.is_ascii() {
                Cow::Borrowed(text)
            } else {
                Cow::Owned(text.to_lowercase())
            }
        })
    });
    let mut bytes = fields
        .iter()
        .flatten()
        .enumerate()
        .flat_map(|(i, field)| (i != 0).then_some(b'\n').into_iter().chain(field.bytes()));
    while let Some(first) = bytes.next() {
        if first.eq_ignore_ascii_case(&needle.as_bytes()[0])
            && bytes
                .clone()
                .take(needle.len() - 1)
                .map(|b| b.to_ascii_lowercase())
                .eq(needle.bytes().skip(1))
        {
            return true;
        }
    }
    false
}

fn fold(value: &str) -> String {
    value.to_lowercase()
}

fn parse_cost(value: &str) -> Option<(Comparison, f64)> {
    let (comparison, number) = match value.as_bytes().first() {
        Some(b'>') => (Comparison::Greater, &value[1..]),
        Some(b'<') => (Comparison::Less, &value[1..]),
        _ => (Comparison::Equal, value),
    };
    let number = number.parse::<f64>().ok()?;
    number.is_finite().then_some((comparison, number))
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn parse_archived(value: &str) -> Option<Archived> {
    match value.to_ascii_lowercase().as_str() {
        "yes" => Some(Archived::Yes),
        "no" => Some(Archived::No),
        "only" => Some(Archived::Only),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use proptest::prelude::*;
    use time::OffsetDateTime;

    use super::*;
    use crate::model::{Liveness, Locator, PathTrust, SourceId, Usage};

    fn session(source: SourceId, title: &str, workspace: &str) -> SessionSummary {
        SessionSummary {
            id: "session-1".into(),
            source,
            workspace: Some(PathBuf::from(workspace)),
            recorded_cwd: None,
            trust: PathTrust::Recorded,
            title: Some(title.into()),
            created: None,
            updated: OffsetDateTime::UNIX_EPOCH,
            model: None,
            branch: None,
            parent: None,
            subagent: false,
            archived: false,
            usage: None,
            change: None,
            size_bytes: None,
            locator: Locator::File {
                path: PathBuf::from("session.jsonl"),
            },
            liveness: Liveness::Stale,
            live_owner: None,
            origin_label: None,
            origin_id: None,
            routes: Vec::new(),
        }
    }

    #[test]
    fn folded_fields_preserve_unicode_and_title_visibility() {
        for (word, term) in [("CaChe", "cAcHe"), ("ÉCOLE", "école"), ("İ", "i\u{307}")] {
            let mut row = session(SourceId::Omp, "Secret", &format!("/work/{word}"));
            row.model = Some(format!("model-{word}"));
            row.branch = Some(format!("feature/{word}"));
            row.origin_label = Some(format!("{word}-host"));
            let query = Query::parse(&format!(
                "SECRET {term} OMP host:{term} ws:{term} model:{term} branch:{term}"
            ));
            assert!(query.matches(&row));
            let filters = Filters {
                query: &query,
                hits: None,
                show_archived: true,
                live_only: false,
            };
            assert!(!eligible_with_title(&row, &filters, None));
            assert!(!Query::parse("host:host").matches(&row));
            assert!(Query::parse(&format!("\"cret\n/work/{term}\nomp\"")).matches(&row));
        }
    }

    #[test]
    fn source_and_workspace_narrow_together() {
        let query = Query::parse("source:omp ws:dstm");
        assert!(query.matches(&session(SourceId::Omp, "work", "/work/dstm")));
        assert!(!query.matches(&session(SourceId::Claude, "work", "/work/dstm")));
        assert!(!query.matches(&session(SourceId::Omp, "work", "/work/other")));

        let quoted = Query::parse("ws:\"my dir\"");
        assert!(quoted.matches(&session(SourceId::Omp, "work", "/work/my dir")));
    }

    #[test]
    fn cost_filter_excludes_unrecorded_usage() {
        let query = Query::parse("cost:>1");
        let mut priced = session(SourceId::Omp, "work", "/work/dstm");
        priced.usage = Some(Usage {
            input: 0,
            output: 0,
            cost: 1.01,
        });
        assert!(query.matches(&priced));
        assert!(!query.matches(&session(SourceId::Omp, "work", "/work/dstm")));
    }

    #[test]
    fn malformed_terms_degrade_to_free_text() {
        let unbalanced = Query::parse("title:\"unfinished");
        assert!(unbalanced.matches(&session(SourceId::Omp, "title:unfinished", "/work")));

        let colon = Query::parse(":");
        assert!(colon.matches(&session(SourceId::Omp, ":", "/work")));
    }

    fn filter_key() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "source",
            "agent",
            "ws",
            "workspace",
            "host",
            "machine",
            "model",
            "branch",
            "id",
            "after",
            "before",
            "cost",
            "live",
            "archived",
            "body",
        ])
    }

    fn quoted_value() -> impl Strategy<Value = String> {
        // Whitespace, colons and non-ASCII characters are intentional; only
        // the quote delimiter is excluded so these remain one quoted value.
        prop::collection::vec(
            prop_oneof![
                any::<char>().prop_filter("not a quote delimiter", |c| *c != '"'),
                prop::sample::select(vec!['é', 'İ', 'Σ', '界', '😀', '\u{2003}', '\n']),
            ],
            1..24,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            rng_seed: proptest::test_runner::RngSeed::Fixed(0x005E_5510),
            ..ProptestConfig::default()
        })]

        #[test]
        fn empty_query_has_no_constraints(
            fragments in prop::collection::vec(
                prop::sample::select(vec![" ", "\t", "\n", "\r", "\u{a0}", "\u{2003}", "\u{3000}", "\"\""]),
                0..32,
            ),
            archived in any::<bool>(),
        ) {
            let query = Query::parse_at(&fragments.concat(), OffsetDateTime::UNIX_EPOCH);
            let mut row = session(SourceId::Omp, "", "");
            row.archived = archived;
            prop_assert!(query.is_empty());
            prop_assert!(query.warnings().is_empty());
            prop_assert_eq!(query.body_query(), None);
            prop_assert!(!query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&row));
        }

        #[test]
        fn empty_known_filters_warn_and_remain_searchable(
            key in filter_key(),
            uppercase in any::<bool>(),
            quoted in any::<bool>(),
        ) {
            let key = if uppercase { key.to_ascii_uppercase() } else { key.to_owned() };
            let term = format!("{key}:");
            let input = if quoted { format!("{term}\"\"") } else { term.clone() };
            let query = Query::parse_at(&input, OffsetDateTime::UNIX_EPOCH);
            prop_assert_eq!(query.warnings().len(), 1);
            prop_assert_eq!(query.body_query(), Some(term.to_lowercase()));
            prop_assert!(!query.is_empty());
            prop_assert!(!query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&session(SourceId::Omp, &term, "")));
            prop_assert!(!query.matches(&session(SourceId::Omp, "", "")));
        }

        #[test]
        fn unterminated_known_filters_warn_without_activating_filters(
            key in filter_key(),
            value in quoted_value(),
            uppercase in any::<bool>(),
        ) {
            let key = if uppercase { key.to_ascii_uppercase() } else { key.to_owned() };
            let term = format!("{key}:{value}");
            let query = Query::parse_at(&format!("{key}:\"{value}"), OffsetDateTime::UNIX_EPOCH);
            prop_assert_eq!(query.warnings().len(), 1);
            prop_assert_eq!(query.body_query(), Some(term.to_lowercase()));
            prop_assert!(!query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&session(SourceId::Omp, &term, "")));
            prop_assert!(!query.matches(&session(SourceId::Omp, "", "")));
        }

        #[test]
        fn unterminated_free_text_does_not_warn(
            value in quoted_value(),
        ) {
            let term = format!("text {value}");
            let query = Query::parse_at(&format!("\"{term}"), OffsetDateTime::UNIX_EPOCH);
            prop_assert!(query.warnings().is_empty());
            prop_assert_eq!(query.body_query(), Some(term.to_lowercase()));
            prop_assert!(!query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&session(SourceId::Omp, &term, "")));
            prop_assert!(!query.matches(&session(SourceId::Omp, "", "")));
        }

        #[test]
        fn unknown_fields_stay_literal_with_warnings_only_for_complete_values(
            key in "unknown_[a-zé界]{0,12}",
            value in prop::option::of(quoted_value()),
            balanced in any::<bool>(),
        ) {
            let value = value.unwrap_or_default();
            let term = format!("{key}:{value}");
            let closing = if balanced { "\"" } else { "" };
            let query = Query::parse_at(
                &format!("{key}:\"{value}{closing}"),
                OffsetDateTime::UNIX_EPOCH,
            );
            // Incomplete unknown fields are ordinary text, not dropped filters.
            prop_assert_eq!(query.warnings().len(), usize::from(balanced && !value.is_empty()));
            prop_assert_eq!(query.body_query(), Some(term.to_lowercase()));
            prop_assert!(!query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&session(SourceId::Omp, &term, "")));
            prop_assert!(!query.matches(&session(SourceId::Omp, "", "")));
        }

        #[test]
        fn each_invalid_term_warns_without_discarding_valid_filters(
            terms in prop::collection::vec(
                prop::sample::select(vec![
                    "after:not-a-date", "before:not-a-date", "cost:NaN", "cost:inf",
                    "cost:>inf", "cost:<-inf", "cost:money", "live:maybe",
                    "archived:maybe", "hots:remote", "after:", "body:",
                ]),
                1..16,
            ),
        ) {
            let literal = terms.join(" ");
            let query = Query::parse_at(
                &format!("source:omp body:needle {literal}"),
                OffsetDateTime::UNIX_EPOCH,
            );
            prop_assert_eq!(query.warnings().len(), terms.len());
            prop_assert_eq!(query.body_query(), Some(format!("needle {}", literal.to_lowercase())));
            prop_assert!(query.needs_index());
            prop_assert!(!query.has_archived_filter());
            prop_assert!(query.matches(&session(SourceId::Omp, &literal, "")));
            prop_assert!(!query.matches(&session(SourceId::Claude, &literal, "")));
            prop_assert!(!query.matches(&session(SourceId::Omp, "", "")));
        }

        #[test]
        fn duplicate_source_filters_intersect_instead_of_overriding(
            first in prop::sample::select(SourceId::ALL),
            second in prop::sample::select(SourceId::ALL),
            source in prop::sample::select(SourceId::ALL),
            repetitions in 1..6usize,
        ) {
            let input = format!(
                "{}agent:{}",
                format!("source:{} ", first.name()).repeat(repetitions),
                second.name(),
            );
            let query = Query::parse_at(&input, OffsetDateTime::UNIX_EPOCH);
            prop_assert!(query.warnings().is_empty());
            prop_assert_eq!(
                query.matches(&session(source, "", "")),
                source == first && source == second,
            );
        }

        #[test]
        fn duplicate_boolean_filters_preserve_contradictions(
            key in prop::sample::select(vec!["live", "archived"]),
            first in any::<bool>(),
            second in any::<bool>(),
            actual in any::<bool>(),
        ) {
            let word = |value| if value { "yes" } else { "no" };
            let query = Query::parse_at(
                &format!("{key}:{} {key}:{}", word(first), word(second)),
                OffsetDateTime::UNIX_EPOCH,
            );
            let mut row = session(SourceId::Omp, "", "");
            row.archived = actual;
            row.liveness = if actual { Liveness::Live { pid: 1 } } else { Liveness::Stale };
            prop_assert!(query.warnings().is_empty());
            prop_assert_eq!(query.has_archived_filter(), key == "archived");
            prop_assert_eq!(query.matches(&row), actual == first && actual == second);
        }

        #[test]
        fn quoted_unicode_metadata_filters_match_the_whole_value(
            key in prop::sample::select(vec!["ws", "workspace", "model", "branch", "id"]),
            value in quoted_value(),
            uppercase in any::<bool>(),
        ) {
            let key = if uppercase { key.to_ascii_uppercase() } else { key.to_owned() };
            let query = Query::parse_at(&format!("{key}:\"{value}\""), OffsetDateTime::UNIX_EPOCH);
            let mut row = session(SourceId::Omp, "", &value);
            row.id.clone_from(&value);
            row.model = Some(value.clone());
            row.branch = Some(value);
            prop_assert!(query.warnings().is_empty());
            prop_assert!(!query.needs_index());
            prop_assert!(query.matches(&row));
            let mut absent = session(SourceId::Omp, "", "");
            absent.id.clear();
            prop_assert!(!query.matches(&absent));
        }

        #[test]
        fn duplicate_unicode_body_filters_preserve_text_and_order(
            first in quoted_value(),
            second in quoted_value(),
            repetitions in 1..6usize,
        ) {
            let input = format!(
                "{}body:\"{second}\"",
                format!("body:\"{first}\" ").repeat(repetitions),
            );
            let query = Query::parse_at(&input, OffsetDateTime::UNIX_EPOCH);
            let mut expected = vec![first; repetitions];
            expected.push(second);
            prop_assert!(query.warnings().is_empty());
            prop_assert!(query.needs_index());
            prop_assert!(!query.is_empty());
            prop_assert_eq!(query.body_query(), Some(expected.join(" ")));
            prop_assert!(query.matches(&session(SourceId::Omp, "", "")));
        }
    }

    #[test]
    fn today_starts_at_midnight_on_the_given_clock() {
        // 23:30 UTC on the 21st is already the 22nd at UTC+2, whose day
        // began at 22:00 UTC: a 21:30 UTC session is today only in UTC.
        let now = time::macros::datetime!(2026-09-21 23:30 UTC);
        let mut session = session(SourceId::Omp, "work", "/work");
        session.updated = time::macros::datetime!(2026-09-21 21:30 UTC);
        assert!(Query::parse_at("after:today", now).matches(&session));
        let ahead = now.to_offset(time::UtcOffset::from_hms(2, 0, 0).unwrap());
        assert!(!Query::parse_at("after:today", ahead).matches(&session));
    }

    #[test]
    fn body_only_requires_the_index() {
        let query = Query::parse("body:naming");
        assert!(query.needs_index());
        assert_eq!(query.body_query().as_deref(), Some("naming"));
    }

    #[test]
    fn local_full_text_hits_do_not_match_remote_identity_collisions() {
        let local = session(SourceId::Omp, "work", "/work");
        let mut remote = local.clone();
        remote.origin_label = Some("beta".into());
        remote.origin_id = Some("remote-origin".into());
        let query = Query::parse("body:secret");
        let hits = HashSet::from([(local.source, local.id.clone())]);
        let filters = Filters {
            query: &query,
            hits: Some(&hits),
            show_archived: true,
            live_only: false,
        };
        assert!(eligible(&local, &filters));
        assert!(!eligible(&remote, &filters));
    }

    #[test]
    fn a_forwarded_row_without_a_display_label_is_not_host_local() {
        let mut remote = session(SourceId::Omp, "work", "/work");
        remote.routes.push(crate::model::AccessRoute {
            hops: vec![crate::model::RouteHop {
                origin_id: "remote-origin".into(),
                name: "beta".into(),
                ssh: "beta".into(),
                url: None,
                token_env: None,
                home: None,
            }],
        });
        assert!(!Query::parse("host:local").matches(&remote));
    }
}
