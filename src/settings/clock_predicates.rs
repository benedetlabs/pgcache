use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::table_filter::{TableEntry, entries_parse};

/// How pgcache handles zero-arg clock functions (`now()`, `transaction_timestamp()`,
/// `statement_timestamp()`) in a query's `WHERE` clause (ADR-075).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockPredicatesMode {
    /// Forward queries with clock functions in `WHERE` to origin (default).
    #[default]
    Off,
    /// Relax clock conjuncts from population/CDC while keeping them in the
    /// cache-side `serve_shape` under `ShapeGate::Recompute`, gated to queries
    /// bounded by primary key or covered by a cached parent.
    Relax,
}

impl ClockPredicatesMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Relax => "relax",
        }
    }
}

impl fmt::Display for ClockPredicatesMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an invalid clock predicates mode string.
#[derive(Debug, Clone)]
pub struct ParseClockPredicatesModeError(String);

impl fmt::Display for ParseClockPredicatesModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid clock predicates mode: '{}', expected 'off' or 'relax'",
            self.0
        )
    }
}

impl Error for ParseClockPredicatesModeError {}

impl FromStr for ClockPredicatesMode {
    type Err = ParseClockPredicatesModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "relax" => Ok(Self::Relax),
            _ => Err(ParseClockPredicatesModeError(s.to_owned())),
        }
    }
}

/// Configuration for opt-in clock predicates in `WHERE` (`[clock_predicates]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClockPredicatesSettings {
    pub mode: ClockPredicatesMode,
    /// `None` when omitted or empty/blank-only → allows all tables when `mode != Off`.
    tables: Option<Vec<TableEntry>>,
}

impl ClockPredicatesSettings {
    /// Construct settings from `mode` and an optional table list (`table` or `schema.table`).
    /// An empty or blank-only table list is treated as unrestricted (`None`).
    pub fn new(mode: ClockPredicatesMode, tables: Option<&[String]>) -> Self {
        let parsed = entries_parse(tables);
        Self {
            mode,
            tables: (!parsed.is_empty()).then_some(parsed),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.mode != ClockPredicatesMode::Off
    }

    /// Whether clock predicates are enabled for a resolved `(schema, name)` table.
    pub fn allows_table(&self, schema: &str, name: &str) -> bool {
        if !self.is_enabled() {
            return false;
        }
        match &self.tables {
            None => true,
            Some(entries) => entries
                .iter()
                .any(|entry| entry.matches_resolved(schema, name)),
        }
    }

    /// Whether clock predicates are enabled for the table references written in
    /// a statement. Unqualified names match schema-qualified entries of the same
    /// name; the writer re-checks on the resolved `(schema, name)`.
    pub fn allows_written_tables<'a>(
        &self,
        tables: impl IntoIterator<Item = (Option<&'a str>, &'a str)>,
    ) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let mut iter = tables.into_iter().peekable();
        if iter.peek().is_none() {
            return false;
        }
        match &self.tables {
            None => true,
            Some(entries) => iter.all(|(schema, name)| {
                entries
                    .iter()
                    .any(|entry| entry.matches_written(schema, name))
            }),
        }
    }
}
