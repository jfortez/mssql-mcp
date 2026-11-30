//! `routine_definition`: a full `sys.sql_modules.definition`, paged by
//! character.
//!
//! The shared read layer cuts every cell at 1,024 UTF-16 units, so a full body
//! cannot be returned in one cell. The definition is fetched in safe chunks and
//! concatenated into the requested character window; `next_offset` is the only
//! end-of-definition signal and `truncated` says that more text remains.
//!
//! Neither a chunk boundary nor a page boundary ever splits a surrogate pair:
//! the chunk query moves a cut one unit back when a 1,024-unit chunk would end
//! on a high surrogate, and a page that would end between the two units of a
//! pair serves the pair together. Consecutive pages therefore reproduce the
//! stored definition exactly.

use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::database::{Database, DbError, ReadOutput};
use crate::statement::{Binder, Statement};

use super::model::{CatalogError, ObjectIdentity, ObjectName};
use super::sql::{
    MODULE_OBJECT_TYPES, execute_read, flag, number, object_type, optional_text, required_text,
    validate_object,
};

const DEFAULT_DEFINITION_PAGE: u16 = 8_000;
const MAX_DEFINITION_PAGE: u16 = 20_000;
/// Matches the read layer's per-cell bound, so no chunk is ever clipped.
const DEFINITION_CHUNK: u32 = 1_024;
/// One unit below [`DEFINITION_CHUNK`]: the chunk length used when a 1,024-unit
/// cut would land between the two units of a surrogate pair.
const DEFINITION_CHUNK_PAIR_SAFE: u32 = DEFINITION_CHUNK - 1;
const CHUNK_COLUMNS: usize = 4;
const LIMIT_ERROR: &str = "limit must be between 1 and 20000";

/// Input for `routine_definition`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutineDefinition {
    /// Procedure, function, view or trigger whose definition is read.
    pub object: ObjectName,
    /// Definition characters to skip.
    #[serde(default)]
    pub offset: u32,
    /// Definition characters per page, 1–20000; defaults to 8000.
    #[serde(default)]
    #[schemars(range(min = 1, max = 20000))]
    pub limit: Option<u16>,
}

/// A validated `routine_definition` plan. Building a plan performs no database work.
#[derive(Debug)]
pub struct RoutineDefinitionPlan {
    summary: Statement,
    chunks: Statement,
    schema: String,
    name: String,
    offset: u32,
    limit: u16,
}

impl RoutineDefinition {
    /// Validate inputs and build the catalog statements. No connection opens.
    pub fn plan(&self) -> Result<RoutineDefinitionPlan, &'static str> {
        let (schema, name) = validate_object(&self.object)?;
        let limit = definition_limit(self.limit)?;

        let mut binder = Binder::default();
        let schema_parameter = binder.bind(Value::String(schema.clone()))?;
        let name_parameter = binder.bind(Value::String(name.clone()))?;
        let summary = Statement::read(
            format!(
                "SELECT CONVERT(nvarchar(20), o.object_id) AS [object_id], \
                 CONVERT(nvarchar(128), s.name) AS [schema], \
                 CONVERT(nvarchar(128), o.name) AS [name], \
                 CONVERT(nvarchar(2), o.type) AS [type], \
                 CONVERT(nvarchar(60), o.type_desc) AS [type_desc], \
                 CONVERT(nvarchar(20), ISNULL(DATALENGTH(m.definition), 0) / 2) AS [definition_length], \
                 CONVERT(nvarchar(5), CASE WHEN m.definition IS NULL THEN 0 ELSE 1 END) AS [has_definition] \
                 FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.sql_modules AS m ON m.object_id = o.object_id \
                 WHERE o.is_ms_shipped = 0 AND s.name = {schema_parameter} \
                   AND o.name = {name_parameter} AND o.type IN ({MODULE_OBJECT_TYPES})"
            ),
            binder.parameters,
            1,
        );

        let mut binder = Binder::default();
        let object_parameter = binder.bind(Value::from(0i32))?;
        let start_parameter = binder.bind(Value::from(0u32))?;
        let bound_parameter = binder.bind(Value::from(1u32))?;
        let chunk_parameter = binder.bind(Value::from(DEFINITION_CHUNK))?;
        let pair_parameter = binder.bind(Value::from(DEFINITION_CHUNK_PAIR_SAFE))?;
        let chunks = Statement::read(
            format!(
                "WITH [chunks] AS ( \
                   SELECT 0 AS [chunk], [page].[start] AS [position], \
                          CASE WHEN UNICODE(SUBSTRING([modules].definition, [page].[start] + {chunk_parameter}, 1)) BETWEEN 0xD800 AND 0xDBFF \
                               THEN {pair_parameter} ELSE {chunk_parameter} END AS [length] \
                   FROM sys.sql_modules AS [modules] \
                   CROSS APPLY (SELECT {start_parameter} - CASE WHEN UNICODE(SUBSTRING([modules].definition, {start_parameter} + 1, 1)) BETWEEN 0xDC00 AND 0xDFFF \
                                                               THEN 1 ELSE 0 END AS [start]) AS [page] \
                   WHERE [modules].object_id = {object_parameter} \
                   UNION ALL \
                   SELECT [chunks].[chunk] + 1, [chunks].[position] + [chunks].[length], \
                          CASE WHEN UNICODE(SUBSTRING([modules].definition, [chunks].[position] + [chunks].[length] + {chunk_parameter}, 1)) BETWEEN 0xD800 AND 0xDBFF \
                               THEN {pair_parameter} ELSE {chunk_parameter} END \
                   FROM [chunks] JOIN sys.sql_modules AS [modules] ON [modules].object_id = {object_parameter} \
                   WHERE [chunks].[chunk] + 1 < {bound_parameter} \
                 ) \
                 SELECT CONVERT(nvarchar(20), [chunks].[chunk]) AS [chunk], \
                        CONVERT(nvarchar(20), [chunks].[position]) AS [position], \
                        CONVERT(nvarchar(20), [chunks].[length]) AS [length], \
                        SUBSTRING([modules].definition, [chunks].[position] + 1, [chunks].[length]) AS [definition] \
                 FROM [chunks] JOIN sys.sql_modules AS [modules] ON [modules].object_id = {object_parameter} \
                 ORDER BY [chunks].[chunk]"
            ),
            binder.parameters,
            1,
        );

        Ok(RoutineDefinitionPlan {
            summary,
            chunks,
            schema,
            name,
            offset: self.offset,
            limit,
        })
    }
}

impl RoutineDefinitionPlan {
    /// Resolve the module, then return one character page of its definition.
    pub async fn execute(
        &self,
        database: &Database,
    ) -> Result<RoutineDefinitionPage, RoutineDefinitionError> {
        let module = resolve_module(
            &execute_read(database, self.summary.clone())
                .await
                .map_err(RoutineDefinitionError::from)?,
            &self.schema,
            &self.name,
        )?;
        let window = definition_window(module.definition_length, self.offset, self.limit)?;
        let served = if window.length == 0 {
            ServedPage {
                definition: String::new(),
                offset: window.start,
                next_offset: window.next_offset,
            }
        } else {
            // Every chunk but the last carries at least
            // `DEFINITION_CHUNK_PAIR_SAFE` units, and the last one only runs short
            // at the end of the definition, where the page cannot extend past it.
            // This bound therefore covers the requested window plus the one unit
            // a pair-safe page may add, without fetching a whole spare chunk.
            let chunk_bound = chunk_bound(window);
            let mut statement = self.chunks.clone();
            statement.parameters[0] = Value::from(module.identity.object_id);
            statement.parameters[1] = Value::from(window.start);
            statement.parameters[2] = Value::from(chunk_bound);
            statement.limit = usize::try_from(chunk_bound).map_err(|_| {
                shape(format!(
                    "the chunk bound of {chunk_bound} rows exceeds this build's address space"
                ))
            })?;
            assemble_page(
                &execute_read(database, statement)
                    .await
                    .map_err(RoutineDefinitionError::from)?,
                window,
                module.definition_length,
            )?
        };
        Ok(RoutineDefinitionPage {
            object: module.identity,
            definition_length: module.definition_length,
            offset: served.offset,
            limit: self.limit,
            next_offset: served.next_offset,
            truncated: served.next_offset.is_some(),
            definition: served.definition,
        })
    }
}

/// Failure of one `routine_definition` call after input validation succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutineDefinitionError {
    /// The database layer failed, was busy or timed out.
    Database(DbError),
    /// The requested object is missing or not visible.
    MissingObject { schema: String, name: String },
    /// The module exists, but `sys.sql_modules.definition` is NULL.
    DefinitionUnavailable { schema: String, name: String },
    /// A catalog query returned a shape this build does not understand; `what`
    /// names the actual problem so the caller can correct it.
    UnexpectedShape { what: String },
}

impl From<CatalogError> for RoutineDefinitionError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Database(error) => Self::Database(error),
            CatalogError::NotFound => shape(
                "the catalog helpers reported the resolved module as not found after the summary row was read",
            ),
            CatalogError::UnexpectedResult => {
                shape("the summary row held a value the catalog helpers could not read")
            }
        }
    }
}

impl std::fmt::Display for RoutineDefinitionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => formatter.write_str(&error.message(false)),
            Self::MissingObject { schema, name } => write!(
                formatter,
                "object {schema}.{name} was not found or is not visible to the configured login"
            ),
            Self::DefinitionUnavailable { schema, name } => write!(
                formatter,
                "definition for {schema}.{name} is NULL; the module may be encrypted or the login may lack VIEW DEFINITION"
            ),
            Self::UnexpectedShape { what } => write!(
                formatter,
                "catalog query returned an unexpected result: {what}"
            ),
        }
    }
}

fn shape(what: impl Into<String>) -> RoutineDefinitionError {
    RoutineDefinitionError::UnexpectedShape { what: what.into() }
}

/// One character page of a routine definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineDefinitionPage {
    pub object: ObjectIdentity,
    /// Total definition length in UTF-16 units.
    pub definition_length: u64,
    /// UTF-16 unit the served page starts at: the requested offset, or one unit
    /// earlier when the request landed on the low half of a surrogate pair.
    pub offset: u32,
    /// Requested page size in characters.
    pub limit: u16,
    /// Offset of the next character page, or `None` at the end.
    pub next_offset: Option<u32>,
    /// True when more of the definition remains; follow `next_offset`.
    pub truncated: bool,
    /// The requested definition slice. Chunk and page boundaries never split a
    /// surrogate pair, so concatenating every page reproduces the stored
    /// definition exactly.
    pub definition: String,
}

/// One assembled page and the units it actually covers.
#[derive(Debug, PartialEq, Eq)]
struct ServedPage {
    definition: String,
    offset: u32,
    next_offset: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
struct ResolvedModule {
    identity: ObjectIdentity,
    definition_length: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DefinitionWindow {
    start: u32,
    length: u32,
    next_offset: Option<u32>,
    truncated: bool,
}

fn definition_limit(limit: Option<u16>) -> Result<u16, &'static str> {
    let limit = limit.unwrap_or(DEFAULT_DEFINITION_PAGE);
    if !(1..=MAX_DEFINITION_PAGE).contains(&limit) {
        return Err(LIMIT_ERROR);
    }
    Ok(limit)
}

/// Rows the chunk query must fetch to serve `window`.
///
/// Every chunk but the last delivers at least [`DEFINITION_CHUNK_PAIR_SAFE`]
/// units, and the last one only runs short at the end of the definition, where
/// the page cannot extend past it. The bound therefore covers the page, the one
/// unit a page may back up to its pair's high half, and the one unit it may add
/// for a trailing pair.
fn chunk_bound(window: DefinitionWindow) -> u32 {
    window
        .length
        .saturating_add(2)
        .div_ceil(DEFINITION_CHUNK_PAIR_SAFE)
}

fn definition_window(
    total: u64,
    offset: u32,
    limit: u16,
) -> Result<DefinitionWindow, RoutineDefinitionError> {
    let total = u32::try_from(total).map_err(|_| {
        shape(format!(
            "the summary query reported a definition length of {total} UTF-16 units, which exceeds the range this build can page"
        ))
    })?;
    let start = offset.min(total);
    let end = start.saturating_add(u32::from(limit)).min(total);
    let next_offset = (end < total).then_some(end);
    Ok(DefinitionWindow {
        start,
        length: end - start,
        next_offset,
        truncated: next_offset.is_some(),
    })
}

fn resolve_module(
    read: &ReadOutput,
    schema: &str,
    name: &str,
) -> Result<ResolvedModule, RoutineDefinitionError> {
    if read.columns.len() != 7 {
        return Err(shape(format!(
            "the summary query returned {} columns ({}), expected 7 (object_id, schema, name, type, type_desc, definition_length, has_definition)",
            read.columns.len(),
            read.columns.join(", ")
        )));
    }
    if read.rows.is_empty() {
        return Err(RoutineDefinitionError::MissingObject {
            schema: schema.to_owned(),
            name: name.to_owned(),
        });
    }
    if read.truncated || read.rows.len() != 1 {
        return Err(shape("the summary query did not return one result set"));
    }
    let row = &read.rows[0];
    let object_id = summary_value::<i32>(row, 0, "object_id")?;
    let code = summary_text(row, 3, "type")?;
    let identity = ObjectIdentity {
        id: format!("object:{object_id}"),
        object_id,
        schema: summary_text(row, 1, "schema")?,
        name: summary_text(row, 2, "name")?,
        object_type: object_type(&code).ok_or_else(|| {
            shape(format!(
                "the summary query reported object type code {code}, which this build does not know"
            ))
        })?,
        type_desc: summary_text(row, 4, "type_desc")?,
    };
    if !flag(row, 6) {
        return Err(RoutineDefinitionError::DefinitionUnavailable {
            schema: identity.schema,
            name: identity.name,
        });
    }
    Ok(ResolvedModule {
        identity,
        definition_length: summary_value::<u64>(row, 5, "definition_length")?,
    })
}

fn summary_text(
    row: &[Option<String>],
    index: usize,
    column: &str,
) -> Result<String, RoutineDefinitionError> {
    required_text(row, index).map_err(|_| {
        shape(format!(
            "the summary query returned no readable [{column}] value"
        ))
    })
}

fn summary_value<T: FromStr>(
    row: &[Option<String>],
    index: usize,
    column: &str,
) -> Result<T, RoutineDefinitionError> {
    number::<T>(row, index).map_err(|_| {
        shape(format!(
            "the summary query returned no readable [{column}] value"
        ))
    })
}

/// Assemble one page from the chunk rows the recursive query returned.
///
/// Every row is validated before its text is joined, so a wrong chunk count,
/// an out-of-order or non-contiguous chunk, a clipped cell, or a page that the
/// rows do not cover is reported with the specific detail that went wrong.
fn assemble_page(
    read: &ReadOutput,
    window: DefinitionWindow,
    definition_length: u64,
) -> Result<ServedPage, RoutineDefinitionError> {
    if read.truncated {
        return Err(shape("the chunk query was cut before every chunk arrived"));
    }
    if read.columns.len() != CHUNK_COLUMNS {
        return Err(shape(format!(
            "the chunk query returned {} columns ({}), expected {CHUNK_COLUMNS} (chunk, position, length, definition)",
            read.columns.len(),
            read.columns.join(", ")
        )));
    }
    if read.rows.is_empty() {
        return Err(shape("the chunk query returned no rows"));
    }
    let mut units: Vec<u16> = Vec::new();
    let mut served_start: Option<u32> = None;
    let mut previous_end = 0u32;
    for (index, row) in read.rows.iter().enumerate() {
        let parse = |column: usize, name: &str| {
            number::<u32>(row, column).map_err(|_| {
                shape(format!(
                    "the chunk query returned no readable [{name}] value at row {index}"
                ))
            })
        };
        let chunk = parse(0, "chunk")?;
        let position = parse(1, "position")?;
        let length = parse(2, "length")?;
        let expected_chunk = u32::try_from(index).map_err(|_| {
            shape(format!(
                "the chunk query returned more rows than this build can index, at row {index}"
            ))
        })?;
        if chunk != expected_chunk {
            return Err(shape(format!(
                "the chunk query returned chunk {chunk} at row {index}, expected chunk {expected_chunk}"
            )));
        }
        if !(1..=DEFINITION_CHUNK).contains(&length) {
            return Err(shape(format!(
                "chunk {index} at unit {position} reported a length of {length} UTF-16 units, expected 1 to {DEFINITION_CHUNK}"
            )));
        }
        match served_start {
            None => {
                if position != window.start && position.saturating_add(1) != window.start {
                    return Err(shape(format!(
                        "the chunk query started at unit {position}, expected unit {} or one unit earlier",
                        window.start
                    )));
                }
                served_start = Some(position);
            }
            Some(_) if position != previous_end => {
                return Err(shape(format!(
                    "chunk {index} started at unit {position}, expected unit {previous_end} after the previous chunk"
                )));
            }
            Some(_) => {}
        }
        previous_end = position.saturating_add(length);
        let text = optional_text(row, 3);
        let delivered = text
            .as_deref()
            .map_or(0, |text| text.encode_utf16().count());
        let expected = definition_length
            .saturating_sub(u64::from(position))
            .min(u64::from(length));
        if u64::try_from(delivered).unwrap_or(u64::MAX) != expected {
            return Err(shape(format!(
                "chunk {index} at unit {position} delivered {delivered} UTF-16 units, expected {expected}"
            )));
        }
        if let Some(text) = text {
            units.extend(text.encode_utf16());
        }
    }
    let Some(served_start) = served_start else {
        return Err(shape("the chunk query returned no rows"));
    };
    let requested_end = window.start.saturating_add(window.length);
    let mut served_length = usize::try_from(requested_end.saturating_sub(served_start)).map_err(|_| {
        shape(format!(
            "the requested page ends at unit {requested_end}, which exceeds this build's address space"
        ))
    })?;
    if served_length > units.len() {
        return Err(shape(format!(
            "the chunk query delivered {} UTF-16 units from unit {served_start}, but the page ends at unit {requested_end}",
            units.len()
        )));
    }
    if u64::from(requested_end) < definition_length
        && splits_a_surrogate_pair(&units, served_length)
    {
        served_length += 1;
    }
    let page = units.get(..served_length).unwrap_or(&units);
    let definition = String::from_utf16(page).map_err(|_| {
        shape(format!(
            "the definition served from unit {served_start} holds an unpaired surrogate, so the stored module text is not valid UTF-16"
        ))
    })?;
    let end = served_start.saturating_add(
        u32::try_from(served_length).map_err(|_| {
            shape(format!(
                "the page from unit {served_start} is {served_length} UTF-16 units long, which exceeds the range this build can page"
            ))
        })?,
    );
    Ok(ServedPage {
        definition,
        offset: served_start,
        next_offset: (u64::from(end) < definition_length).then_some(end),
    })
}

/// True when the page ending at `end` would split a surrogate pair: the last
/// served unit is a high surrogate and the next delivered unit is its low half.
fn splits_a_surrogate_pair(units: &[u16], end: usize) -> bool {
    match end.checked_sub(1).and_then(|last| units.get(last)) {
        Some(last) if (0xD800..=0xDBFF).contains(last) => units
            .get(end)
            .is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine(value: Value) -> RoutineDefinition {
        serde_json::from_value(value).expect("routine input")
    }

    fn row(cells: &[&str]) -> Vec<Option<String>> {
        cells.iter().map(|cell| Some((*cell).to_owned())).collect()
    }

    /// Exact `dbo.spWorking` body captured from the live fixture
    /// (`sys.sql_modules.definition` in the repro database): a CRLF header, 100
    /// CRLF comment lines, the `SELECT` and `END`; 3,161 UTF-16 units, all ASCII.
    fn working_body() -> String {
        let mut body = String::from("CREATE PROCEDURE dbo.spWorking AS BEGIN\r\n");
        for _ in 0..100 {
            body.push_str("-- a fairly long comment line\r\n");
        }
        body.push_str("SELECT 1 AS ok;\r\nEND");
        body
    }

    /// Exact `dbo.spSplitSurrogate` body captured from the live fixture:
    /// 973 `a` characters, then the surrogate pair of U+1F600 on units 1,024 and
    /// 1,025 (0-based 1,023 and 1,024).
    fn split_surrogate_body() -> String {
        let mut body = String::from("CREATE PROCEDURE dbo.spSplitSurrogate AS BEGIN /* ");
        body.push_str(&"a".repeat(973));
        body.push('\u{1F600}');
        body.push_str(" */ SELECT 1 AS ok; END");
        body
    }

    /// The UTF-16 units `start..end` of `body`, exactly as SQL Server stores them.
    fn units(body: &str, start: usize, end: usize) -> String {
        let units = body
            .encode_utf16()
            .skip(start)
            .take(end - start)
            .collect::<Vec<u16>>();
        String::from_utf16(&units).expect("fixture text is valid UTF-16")
    }

    fn chunk_columns() -> Vec<String> {
        ["chunk", "position", "length", "definition"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn chunk_row(chunk: u32, position: u32, length: u32, definition: &str) -> Vec<Option<String>> {
        [
            chunk.to_string(),
            position.to_string(),
            length.to_string(),
            definition.to_owned(),
        ]
        .into_iter()
        .map(Some)
        .collect()
    }

    fn chunk_read(rows: Vec<Vec<Option<String>>>, truncated: bool) -> ReadOutput {
        ReadOutput {
            columns: chunk_columns(),
            rows,
            truncated,
        }
    }

    fn shape_error(result: Result<ServedPage, RoutineDefinitionError>) -> String {
        match result {
            Err(RoutineDefinitionError::UnexpectedShape { what }) => what,
            other => panic!("expected an unexpected-shape error, got {other:?}"),
        }
    }

    /// The rows the chunk query returned for `dbo.spWorking`, page start 0 and a
    /// chunk bound of 2: ordinals 0 and 1, positions 0 and 1,024, both 1,024
    /// units long.
    fn working_rows(body: &str) -> Vec<Vec<Option<String>>> {
        vec![
            chunk_row(0, 0, 1_024, &units(body, 0, 1_024)),
            chunk_row(1, 1_024, 1_024, &units(body, 1_024, 2_048)),
        ]
    }

    #[test]
    fn reported_page_inside_the_first_chunk_returns_the_requested_text() {
        let body = working_body();
        assert_eq!(body.encode_utf16().count(), 3_161);
        let served = assemble_page(
            &chunk_read(working_rows(&body), false),
            definition_window(3_161, 0, 800).expect("window"),
            3_161,
        )
        .expect("the reported page is served");
        assert_eq!(served.definition, units(&body, 0, 800));
        assert_eq!(served.definition.encode_utf16().count(), 800);
        assert_eq!(served.offset, 0);
        assert_eq!(served.next_offset, Some(800));
    }

    #[test]
    fn the_chunk_bound_covers_the_widest_pair_safe_page() {
        for length in 1..=u32::from(MAX_DEFINITION_PAGE) {
            let window = DefinitionWindow {
                start: 0,
                length,
                next_offset: None,
                truncated: false,
            };
            let bound = chunk_bound(window);
            assert!(
                u64::from(bound) * u64::from(DEFINITION_CHUNK_PAIR_SAFE) >= u64::from(length) + 2,
                "a {length}-unit page needs at most {bound} chunks of {DEFINITION_CHUNK_PAIR_SAFE} units"
            );
            assert!(
                bound <= 100,
                "the chunk bound {bound} must stay inside the read row cap, for a {length}-unit page"
            );
        }
        assert_eq!(chunk_bound(definition_window(3_161, 0, 1).unwrap()), 1);
        assert_eq!(
            chunk_bound(definition_window(40_000, 0, 20_000).unwrap()),
            20
        );
    }

    #[test]
    fn pages_never_split_a_surrogate_pair() {
        let body = split_surrogate_body();
        assert_eq!(body.encode_utf16().count(), 1_048);
        // The chunks the query returned for page start 1,023 and 1,024: the
        // first chunk ends one unit early, the second is empty past the end.
        let rows = || {
            vec![
                chunk_row(0, 1_023, 1_024, &units(&body, 1_023, 1_048)),
                chunk_row(1, 2_047, 1_024, ""),
            ]
        };

        let pair = assemble_page(
            &chunk_read(rows(), false),
            definition_window(1_048, 1_023, 1).expect("pair window"),
            1_048,
        )
        .expect("the pair is served together");
        assert_eq!(pair.definition, "\u{1F600}");
        assert_eq!(pair.definition.encode_utf16().count(), 2);
        assert_eq!(pair.definition.chars().count(), 1);
        assert_eq!(pair.offset, 1_023);
        assert_eq!(pair.next_offset, Some(1_025));
        assert!(!pair.definition.contains('\u{FFFD}'));

        let page = assemble_page(
            &chunk_read(rows(), false),
            definition_window(1_048, 1_024, 10).expect("offset window"),
            1_048,
        )
        .expect("a request on a low surrogate serves from its high half");
        assert_eq!(page.definition, units(&body, 1_023, 1_034));
        assert_eq!(page.definition.encode_utf16().count(), 11);
        assert_eq!(page.offset, 1_023);
        assert_eq!(page.next_offset, Some(1_034));
        assert!(!page.definition.contains('\u{FFFD}'));
    }

    #[test]
    fn every_unexpected_chunk_shape_names_itself() {
        let body = working_body();
        let window = definition_window(3_161, 0, 800).expect("window");

        let truncated = assemble_page(&chunk_read(working_rows(&body), true), window, 3_161);
        assert!(
            shape_error(truncated).contains("cut before every chunk arrived"),
            "truncated read must name the cut"
        );

        let wrong_columns = assemble_page(
            &ReadOutput {
                columns: vec!["chunk".into(), "position".into()],
                rows: vec![row(&["0", "0"])],
                truncated: false,
            },
            window,
            3_161,
        );
        let what = shape_error(wrong_columns);
        assert!(what.contains("2 columns (chunk, position)"), "{what}");
        assert!(what.contains("expected 4"), "{what}");

        let no_rows = assemble_page(&chunk_read(Vec::new(), false), window, 3_161);
        assert!(
            shape_error(no_rows).contains("returned no rows"),
            "an empty read must name the missing rows"
        );

        let wrong_ordinal = assemble_page(
            &chunk_read(
                vec![
                    chunk_row(1, 0, 1_024, &units(&body, 0, 1_024)),
                    chunk_row(2, 1_024, 1_024, &units(&body, 1_024, 2_048)),
                ],
                false,
            ),
            window,
            3_161,
        );
        assert!(
            shape_error(wrong_ordinal).contains("returned chunk 1 at row 0, expected chunk 0"),
            "a wrong ordinal must name the row"
        );

        let non_contiguous = assemble_page(
            &chunk_read(
                vec![
                    chunk_row(0, 0, 1_024, &units(&body, 0, 1_024)),
                    chunk_row(1, 1_030, 1_024, &units(&body, 1_024, 2_048)),
                ],
                false,
            ),
            window,
            3_161,
        );
        assert!(
            shape_error(non_contiguous)
                .contains("chunk 1 started at unit 1030, expected unit 1024"),
            "a position gap must name both units"
        );

        let clipped = assemble_page(
            &chunk_read(vec![chunk_row(0, 0, 1_024, &units(&body, 0, 10))], false),
            window,
            3_161,
        );
        assert!(
            shape_error(clipped)
                .contains("chunk 0 at unit 0 delivered 10 UTF-16 units, expected 1024"),
            "a clipped cell must name delivered and expected units"
        );

        let uncovered = assemble_page(
            &chunk_read(vec![chunk_row(0, 0, 1_024, &units(&body, 0, 1_024))], false),
            definition_window(3_161, 0, 1_200).expect("wide window"),
            3_161,
        );
        assert!(
            shape_error(uncovered).contains(
                "delivered 1024 UTF-16 units from unit 0, but the page ends at unit 1200"
            ),
            "a page past the delivered rows must name the coverage"
        );
    }

    #[test]
    fn character_pages_cover_the_definition_without_gaps() {
        let first = definition_window(40_000, 0, 20_000).expect("first page");
        assert_eq!((first.start, first.length), (0, 20_000));
        assert_eq!(first.next_offset, Some(20_000));
        assert!(first.truncated);

        let last = definition_window(40_000, 20_000, 20_000).expect("last page");
        assert_eq!((last.start, last.length), (20_000, 20_000));
        assert_eq!(last.next_offset, None);
        assert!(!last.truncated);

        let short = definition_window(2_500, 2_000, 8_000).expect("short page");
        assert_eq!((short.start, short.length), (2_000, 500));
        assert_eq!(short.next_offset, None);
        assert!(!short.truncated);

        let exact_end = definition_window(2_000, 1_000, 1_000).expect("exact page");
        assert_eq!((exact_end.start, exact_end.length), (1_000, 1_000));
        assert_eq!(exact_end.next_offset, None);

        for offset in [2_500, 3_000] {
            let empty = definition_window(2_500, offset, 8_000).expect("empty page");
            assert_eq!((empty.start, empty.length), (2_500, 0));
            assert_eq!(empty.next_offset, None);
            assert!(!empty.truncated);
        }
    }

    #[test]
    fn unknown_objects_and_null_definitions_are_named() {
        let empty = ReadOutput {
            columns: vec!["c".into(); 7],
            rows: Vec::new(),
            truncated: false,
        };
        let error = resolve_module(&empty, "pla_monitoreo", "spConsultarModelosSegmentacion")
            .expect_err("missing module");
        assert_eq!(
            error,
            RoutineDefinitionError::MissingObject {
                schema: "pla_monitoreo".to_owned(),
                name: "spConsultarModelosSegmentacion".to_owned(),
            }
        );
        assert!(
            error
                .to_string()
                .contains("pla_monitoreo.spConsultarModelosSegmentacion")
        );

        let null_definition = ReadOutput {
            columns: vec!["c".into(); 7],
            rows: vec![row(&[
                "7",
                "dbo",
                "Secret",
                "P",
                "SQL_STORED_PROCEDURE",
                "0",
                "0",
            ])],
            truncated: false,
        };
        let error = resolve_module(&null_definition, "dbo", "Secret").expect_err("null definition");
        assert_eq!(
            error,
            RoutineDefinitionError::DefinitionUnavailable {
                schema: "dbo".to_owned(),
                name: "Secret".to_owned(),
            }
        );
        let message = error.to_string();
        assert!(message.contains("dbo.Secret"), "{message}");
        assert!(message.contains("NULL"), "{message}");
        assert!(message.contains("encrypted"), "{message}");
        assert!(message.contains("VIEW DEFINITION"), "{message}");
    }

    #[test]
    fn plan_binds_caller_text_and_bounds_the_page() {
        let injection = "Items'; DROP TABLE x;--";
        let plan = routine(serde_json::json!({
            "object": {"schema": "Sales", "name": injection},
            "limit": 20_000,
        }))
        .plan()
        .expect("routine plan");
        assert!(!plan.summary.sql.contains(injection));
        assert!(!plan.summary.sql.contains("DROP TABLE"));
        assert!(
            plan.summary
                .parameters
                .iter()
                .any(|value| value.as_str() == Some(injection))
        );
        assert!(plan.summary.sql.contains("sys.sql_modules"));
        assert!(plan.summary.sql.contains("AS [definition_length]"));
        assert!(plan.chunks.sql.contains("SUBSTRING"));
        assert!(plan.chunks.sql.contains("BETWEEN 0xD800 AND 0xDBFF"));
        assert!(plan.chunks.sql.contains("BETWEEN 0xDC00 AND 0xDFFF"));
        assert!(plan.chunks.sql.contains("AS [page]"));
        assert!(plan.chunks.sql.contains("AS [length]"));
        assert!(plan.chunks.sql.contains("ORDER BY [chunks].[chunk]"));
        assert!(!plan.chunks.sql.contains(injection));
        assert!(!plan.chunks.sql.contains("DROP TABLE"));
        assert_eq!(
            plan.chunks.parameters,
            [0, 0, 1, 1_024, 1_023].map(Value::from).to_vec()
        );
        assert_eq!(plan.limit, 20_000);

        for limit in [0, 20_001] {
            let input = routine(serde_json::json!({
                "object": {"name": "Items"},
                "limit": limit,
            }));
            assert_eq!(input.plan().err(), Some(LIMIT_ERROR));
        }
    }
}
