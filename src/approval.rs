//! Human approval gate for the mutation tools and the raw `query` batch.
//!
//! Approval is server-side and fail-closed, and there is exactly one question:
//! the native MCP form elicitation the client renders for a human. A
//! mutation runs only when the stdio transport can carry that prompt, the
//! client claimed form elicitation in its `initialize` handshake or in the
//! per-request `io.modelcontextprotocol/clientCapabilities` `_meta` that a
//! 2026-07-28 client sends instead, and the human answered the prompt for this
//! prepared operation with an explicit confirmation. Every other call is
//! refused with `approval_unavailable` before a connection is opened, and no
//! approval can be supplied as a tool argument.
//!
//! The question is not gated on the client's handshake capabilities again: a
//! 2026-07-28 client never sends `initialize`, so the request it just made is
//! the only evidence of the capability the gate accepted. Asking twice would
//! turn one fail-closed decision into two disagreeing ones.
//!
//! The question declares the protocol version negotiated for this connection in
//! its `_meta`, because rmcp does not add that key to server-to-client
//! requests. A strict 2026-07-28 client drops a request that does not belong to
//! its negotiated era, which would turn every mutation into a timeout and a
//! refusal even though the client can render the prompt.
//!
//! A connection that negotiated 2026-07-28 or later never receives that push
//! request: that revision removed server-to-client requests from `tools/call`.
//! Such a call is answered with a Multi Round-Trip Request instead — the same
//! question inside `resultType: input_required`, plus an opaque `requestState`
//! held in [`Pending`] — and the client retries the same call with
//! `inputResponses` and that state. Nothing about the decision changes: the
//! round runs the mutation only when the matching answer is an `accept` whose
//! typed content is `confirm: true`, and every other answer is refused before a
//! connection is opened.
//!
//! The prompt for the table tools names the tool, the unambiguous target and
//! the exact values to write and equality-filter values to match, so the human
//! consents to the actual change: SQL text, credentials and the host stay out of
//! it. The raw `query` prompt is different by design: it carries the exact batch
//! so the human consents to the real bytes. Neither form reaches the audit trail
//! or an error message, and the push channel keeps it out of every tool result;
//! the 2026-07-28 channel necessarily carries it in the result, where it names
//! only what that call already supplied. The installed host must show it to the
//! human and keep it out of logs and model-visible output.
//!
//! Trust cannot be established by the protocol: a host can advertise form
//! elicitation and answer its own prompt. Choosing a client that keeps that
//! confirmation away from the model is therefore the operator's decision, and
//! `--yolo` (or `MSSQL_MCP_YOLO=true`) remains the explicit, documented bypass.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rmcp::Peer;
use rmcp::RoleServer;
use rmcp::ServiceError;
use rmcp::model::{
    ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationSchema,
    InputRequest, InputRequests, InputRequiredResult, InputResponses, JsonObject, ProtocolVersion,
    RequestMetaObject,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::query::Query;
use crate::statement::{
    DeleteRows, DescribeTable, InsertRow, ListTables, SelectRows, Table, UpdateRows,
};

/// How long a human has to answer the approval prompt.
pub const TIMEOUT: Duration = Duration::from_secs(120);
/// Most unanswered rounds one connection may hold. A client that keeps asking
/// without ever answering must not grow the store without bound: once this
/// many rounds are live, a new call is refused as unavailable instead of being
/// asked.
pub const MAX_ROUNDS: usize = 64;

/// A claimed human channel, not proof that a host actually renders it.
/// Client names and versions deliberately do not participate in resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Channel {
    Unavailable,
    PushedForm(ProtocolVersion),
    RoundTripForm(ProtocolVersion),
}

impl Channel {
    /// Select the capability source belonging to this protocol era. Never
    /// promote request metadata into a legacy handshake claim, or fall back
    /// to a stale handshake claim on a modern request.
    pub fn resolve(
        trusted_stdio: bool,
        protocol: Option<ProtocolVersion>,
        handshake_form: bool,
        request_form: bool,
    ) -> Self {
        if !trusted_stdio {
            return Self::Unavailable;
        }
        match protocol {
            Some(version) if version.as_str() >= ProtocolVersion::V_2026_07_28.as_str() => {
                if request_form {
                    Self::RoundTripForm(version)
                } else {
                    Self::Unavailable
                }
            }
            Some(version) if handshake_form && version >= ProtocolVersion::V_2025_06_18 => {
                Self::PushedForm(version)
            }
            _ => Self::Unavailable,
        }
    }
}
/// Mutation row cap, mirrored from the statement builder so the prompt can name
/// it without exposing SQL.
const ROW_CAP: u16 = 100;

/// Typed answer requested from the human: only an explicit `true` runs the
/// mutation.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Confirmation {
    /// Set to true to run this mutation; false refuses it.
    pub confirm: bool,
}

rmcp::elicit_safe!(Confirmation);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The operator opted out with `--yolo` or `MSSQL_MCP_YOLO`.
    Yolo,
    /// The human accepted the prompt.
    Granted,
    /// The human declined or cancelled, the prompt timed out, or the answer was
    /// not an explicit confirmation.
    Denied,
    /// No trusted prompt is available, or asking it failed at the transport
    /// level.
    Unavailable,
}

impl Decision {
    /// Value recorded in the audit trail for a mutation call.
    pub const fn audit_name(self) -> &'static str {
        match self {
            Self::Yolo => "yolo",
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }

    /// Only a granted or bypassed decision may reach the database.
    pub const fn permitted(self) -> bool {
        matches!(self, Self::Yolo | Self::Granted)
    }
}

/// Facts a mutation discloses to the human: validated identifiers, the exact
/// validated scalar values and filters to match, or the exact raw batch for
/// `query`.
pub struct Subject<'a> {
    prompt: Prompt<'a>,
}

enum Prompt<'a> {
    Object {
        tool: &'static str,
        schema: &'a str,
        table: &'a str,
        values: Vec<(&'a str, &'a Value)>,
        filters: Vec<(&'a str, &'a Value)>,
    },
    Batch {
        tool: &'static str,
        sql: &'a str,
    },
}

impl<'a> Subject<'a> {
    fn new(
        tool: &'static str,
        table: &'a Table,
        values: Vec<(&'a str, &'a Value)>,
        filters: Vec<(&'a str, &'a Value)>,
    ) -> Self {
        Self {
            prompt: Prompt::Object {
                tool,
                schema: table.schema.as_deref().unwrap_or("dbo"),
                table: table.name.as_str(),
                values,
                filters,
            },
        }
    }

    /// Prompt for the raw `query` tool: the exact batch is shown so the human
    /// consents to the real bytes. Nothing else about `query` is redacted here;
    /// the audit trail and error messages still never receive SQL.
    pub const fn batch(tool: &'static str, sql: &'a str) -> Self {
        Self {
            prompt: Prompt::Batch { tool, sql },
        }
    }

    /// Question shown to the human before the statement runs.
    pub fn message(&self) -> String {
        match &self.prompt {
            Prompt::Object {
                tool,
                schema,
                table,
                values,
                filters,
            } => format!(
                "Approve {tool} on schema {}, table {}. \
                 Values to write (JSON; null is SQL NULL, \"null\" is text): {values}. \
                 Filters (equality predicates joined with AND; JSON null matches SQL NULL): {filters}. \
                 At most {ROW_CAP} rows are targeted; a larger change is rolled back.",
                json_string(schema),
                json_string(table),
                values = describe(values, "no column values are written"),
                filters = describe(filters, "no existing rows are matched"),
            ),
            // The client renders this message itself, and the TUI form shows it
            // as plain text: Markdown fences appear literally and an indent is
            // broken by line wrapping. The batch therefore keeps its own lines
            // after a blank one, which reads as a block without pretending to
            // be code the renderer does not produce.
            Prompt::Batch { tool, sql } => format!(
                "Approve {tool}: this runs the following T-SQL batch under the configured principal. \
                 It may affect any data or server state that principal can reach, has no row limit, \
                 and its outcome is unknown if the call fails or times out. The exact batch is:\n\n{sql}"
            ),
        }
    }
}

/// Deterministic escaped JSON object for already validated scalar pairs: keys
/// keep their validated spelling, values keep their JSON type, and nothing is
/// truncated. A null stays JSON null so the human sees SQL NULL rather than a
/// text value.
fn describe(pairs: &[(&str, &Value)], empty: &'static str) -> String {
    if pairs.is_empty() {
        return format!("none ({empty})");
    }
    let entries = pairs
        .iter()
        .map(|(column, value)| {
            let value = match value {
                Value::String(text) => json_string(text),
                scalar => scalar.to_string(),
            };
            format!("{}:{value}", json_string(column))
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{entries}}}")
}

/// Escape not just JSON delimiters but also controls that can reorder or
/// split the displayed text. Every escape decodes to the original character.
fn json_string(text: &str) -> String {
    let json = Value::String(text.to_owned()).to_string();
    let mut display = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{206f}' | '\u{feff}'
            )
        {
            write!(display, "\\u{:04x}", u32::from(ch)).expect("writing to String cannot fail");
        } else {
            display.push(ch);
        }
    }
    display
}

/// Input types that can describe a mutation approval.
pub trait Approves {
    /// `None` for reads, which never prompt.
    fn approval(&self) -> Option<Subject<'_>>;
}

impl Approves for InsertRow {
    fn approval(&self) -> Option<Subject<'_>> {
        Some(Subject::new(
            "insert_row",
            &self.table,
            self.values
                .iter()
                .map(|(column, value)| (column.as_str(), value))
                .collect(),
            Vec::new(),
        ))
    }
}

impl Approves for UpdateRows {
    fn approval(&self) -> Option<Subject<'_>> {
        Some(Subject::new(
            "update_rows",
            &self.table,
            self.values
                .iter()
                .map(|(column, value)| (column.as_str(), value))
                .collect(),
            self.filters
                .iter()
                .map(|(column, value)| (column.as_str(), value))
                .collect(),
        ))
    }
}

impl Approves for DeleteRows {
    fn approval(&self) -> Option<Subject<'_>> {
        Some(Subject::new(
            "delete_rows",
            &self.table,
            Vec::new(),
            self.filters
                .iter()
                .map(|(column, value)| (column.as_str(), value))
                .collect(),
        ))
    }
}

impl Approves for Query {
    fn approval(&self) -> Option<Subject<'_>> {
        Some(Subject::batch("query", &self.sql))
    }
}

impl Approves for ListTables {
    fn approval(&self) -> Option<Subject<'_>> {
        None
    }
}

impl Approves for DescribeTable {
    fn approval(&self) -> Option<Subject<'_>> {
        None
    }
}

impl Approves for SelectRows {
    fn approval(&self) -> Option<Subject<'_>> {
        None
    }
}

/// Ask the human to approve one mutation through native MCP form elicitation.
/// The caller handles the `--yolo` bypass and the single capability gate, and
/// only reaches this when that gate allows the prompt.
///
/// The request is built here rather than through
/// [`Peer::elicit_with_timeout`], which re-reads the capability from the
/// `initialize` handshake and refuses a 2026-07-28 client that states it per
/// request. Only an explicit confirmation runs anything: an accepted prompt
/// without one, a decline, a cancel, a timeout and a transport failure all keep
/// the statement away from SQL Server.
pub async fn gate(
    peer: &Peer<RoleServer>,
    subject: &Subject<'_>,
    negotiated: Option<ProtocolVersion>,
) -> Decision {
    let Some(request) = form(subject, negotiated) else {
        return Decision::Unavailable;
    };
    match peer
        .create_elicitation_with_timeout(request, Some(TIMEOUT))
        .await
    {
        Ok(answer) => confirmation(answer),
        Err(ServiceError::Timeout { .. }) => Decision::Denied,
        Err(_) => Decision::Unavailable,
    }
}

/// The elicitation request the human answers, shared by both channels: the
/// server-to-client prompt a legacy connection carries and the round a
/// 2026-07-28 connection retries. Both ask the same question with the same
/// answer schema, so neither channel can be the weaker one. `None` when the
/// schema cannot be built, which keeps every caller fail-closed.
fn form(subject: &Subject<'_>, negotiated: Option<ProtocolVersion>) -> Option<ElicitRequestParams> {
    let requested_schema = ElicitationSchema::from_type::<Confirmation>().ok()?;
    Some(ElicitRequestParams::FormElicitationParams {
        meta: prompt_meta(negotiated),
        message: subject.message(),
        requested_schema,
    })
}

/// One prepared operation waiting for its answer.
struct Round {
    tool: &'static str,
    /// Canonical arguments of the call that asked: the answer binds to that
    /// operation and to nothing else.
    canonical: String,
    /// The key the answer must arrive under in `inputResponses`.
    key: String,
    asked: Instant,
}

/// Pending Multi Round-Trip rounds, keyed by the opaque state each client holds.
///
/// The client owns only that handle: what a round authorizes stays here, so it
/// can be neither read nor forged from the wire, and a state that names no live
/// round authorizes nothing. One store per server, which is one per stdio
/// connection.
#[derive(Default)]
pub struct Pending {
    rounds: Mutex<BTreeMap<String, Round>>,
}

impl Pending {
    /// Register one prepared operation and build the `input_required` result
    /// that asks the human through the client's own form. `None` when the
    /// answer schema cannot be built: the caller then refuses as unavailable
    /// instead of asking a question that cannot be answered.
    ///
    /// The round expires on the same [`TIMEOUT`] as the push prompt, so the
    /// human has one identical budget on either channel.
    pub fn open(
        &self,
        tool: &'static str,
        canonical: &str,
        subject: &Subject<'_>,
        negotiated: ProtocolVersion,
    ) -> Option<InputRequiredResult> {
        let form = form(subject, Some(negotiated))?;
        let key = format!("approval-{}", token());
        let state = token();
        self.register(tool, canonical, &key, &state, Instant::now())?;
        let mut requests = InputRequests::new();
        requests.insert(key, InputRequest::Elicitation(ElicitRequest::new(form)));
        Some(InputRequiredResult::new(Some(requests), Some(state)))
    }

    /// Store one round so its own retry can find it, dropping the expired ones
    /// first. `None` when the store is unavailable or already holds
    /// [`MAX_ROUNDS`] live rounds, which refuses the round instead of trusting a
    /// partial state or growing the store.
    fn register(
        &self,
        tool: &'static str,
        canonical: &str,
        key: &str,
        state: &str,
        asked: Instant,
    ) -> Option<()> {
        let Ok(mut rounds) = self.rounds.lock() else {
            return None;
        };
        rounds.retain(|_, round| round.asked.elapsed() <= TIMEOUT);
        if rounds.len() >= MAX_ROUNDS {
            return None;
        }
        rounds.insert(
            state.to_owned(),
            Round {
                tool,
                canonical: canonical.to_owned(),
                key: key.to_owned(),
                asked,
            },
        );
        Some(())
    }

    /// The answer key of the live round that belongs to exactly this prepared
    /// operation, consumed on the way out: a state authorizes one answer for one
    /// call and is worthless afterwards. An unknown, expired, already used or
    /// differently bound state yields `None` and changes nothing, so a wrong
    /// retry cannot spend the question the human was actually asked.
    pub fn claim(&self, tool: &'static str, canonical: &str, state: &str) -> Option<String> {
        let Ok(mut rounds) = self.rounds.lock() else {
            return None;
        };
        let round = rounds.get(state)?;
        if round.asked.elapsed() > TIMEOUT || round.tool != tool || round.canonical != canonical {
            return None;
        }
        rounds.remove(state).map(|round| round.key)
    }
}

/// The answer of one round: only the single response filed under this round's
/// own key, with `action: "accept"` and the typed `confirm: true`, runs the
/// mutation. A 2026-07-28 host answers `accept` for both of its buttons, so the
/// typed confirmation is the only thing that separates yes from no; an accept
/// without it, a decline, a cancel, a missing response and a response under any
/// other key all refuse.
pub fn answer(responses: &InputResponses, key: &str) -> Decision {
    let Some((answered, response)) = only(responses) else {
        return Decision::Denied;
    };
    if answered != key || !response.is_object() {
        return Decision::Denied;
    }
    let Ok(answer) = serde_json::from_value::<ElicitResult>(response.clone()) else {
        return Decision::Denied;
    };
    confirmation(answer)
}

fn confirmation(answer: ElicitResult) -> Decision {
    if matches!(answer.action, ElicitationAction::Accept)
        && answer
            .content
            .as_ref()
            .and_then(|value| value.get("confirm"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        Decision::Granted
    } else {
        Decision::Denied
    }
}

/// The single entry of an answer map: more than one answer, or none at all, is
/// not the answer to one question.
fn only(responses: &InputResponses) -> Option<(&String, &serde_json::Value)> {
    let mut entries = responses.iter();
    let (key, value) = entries.next()?;
    entries.next().is_none().then_some((key, value))
}

/// Deterministic text for the arguments of one call, used as the binding of a
/// round to its prepared operation: object keys are sorted at every level, so a
/// client that reorders them still matches the round it was given, while any
/// other difference — another value, another column, another batch — does not.
pub fn canonical(arguments: &JsonObject) -> String {
    let mut text = String::new();
    write_object(arguments.iter(), &mut text);
    text
}

fn write_object<'a>(entries: impl Iterator<Item = (&'a String, &'a Value)>, out: &mut String) {
    let mut entries = entries.collect::<Vec<_>>();
    entries.sort_unstable_by_key(|(key, _)| *key);
    out.push('{');
    for (position, (key, value)) in entries.into_iter().enumerate() {
        if position > 0 {
            out.push(',');
        }
        out.push_str(&Value::String(key.clone()).to_string());
        out.push(':');
        write_canonical(value, out);
    }
    out.push('}');
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => write_object(map.iter(), out),
        Value::Array(items) => {
            out.push('[');
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// A fresh opaque handle: 32 bytes of OS randomness as lowercase hex, so a
/// client can neither guess another round's state nor steer the one it holds.
fn token() -> String {
    let mut handle = String::with_capacity(64);
    for byte in random_bytes() {
        write!(handle, "{byte:02x}").expect("writing to String cannot fail");
    }
    handle
}

fn random_bytes() -> [u8; 32] {
    #[cfg(unix)]
    {
        use std::io::Read as _;

        let mut bytes = [0u8; 32];
        if let Ok(mut source) = std::fs::File::open("/dev/urandom")
            && source.read_exact(&mut bytes).is_ok()
        {
            return bytes;
        }
    }
    fallback_bytes()
}

/// Entropy without an OS device. Each `RandomState` is seeded from OS randomness
/// by `std` itself, so four independent hashers give 32 unpredictable bytes;
/// the counter and timestamp keep their inputs distinct. This keeps the handle
/// unguessable on a platform that exposes no `/dev/urandom` without adding a
/// dependency.
fn fallback_bytes() -> [u8; 32] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher as _, Hasher as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(8) {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        hasher.write_u128(nanos);
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes
}

/// The `_meta` the gate sets itself on the outbound prompt: the protocol
/// version negotiated for this connection, so a strict client sees a request
/// for its own era. rmcp adds the `progressToken` afterwards. Without a known
/// negotiated version nothing is invented and the request stays version-less.
fn prompt_meta(negotiated: Option<ProtocolVersion>) -> Option<RequestMetaObject> {
    negotiated.map(|version| {
        let mut meta = RequestMetaObject::new();
        meta.set_protocol_version(version);
        meta
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn channel_resolution_uses_only_the_claim_for_its_protocol_era() {
        for trusted in [false, true] {
            for protocol in [
                None,
                Some(ProtocolVersion::V_2025_06_18),
                Some(ProtocolVersion::V_2026_07_28),
            ] {
                for handshake in [false, true] {
                    for request in [false, true] {
                        let expected = match &protocol {
                            Some(version)
                                if trusted
                                    && *version == ProtocolVersion::V_2026_07_28
                                    && request =>
                            {
                                Channel::RoundTripForm(version.clone())
                            }
                            Some(version)
                                if trusted
                                    && *version == ProtocolVersion::V_2025_06_18
                                    && handshake =>
                            {
                                Channel::PushedForm(version.clone())
                            }
                            _ => Channel::Unavailable,
                        };
                        assert_eq!(
                            Channel::resolve(trusted, protocol.clone(), handshake, request),
                            expected,
                            "trusted={trusted} protocol={protocol:?} handshake={handshake} request={request}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_prompt_declares_the_negotiated_era_only_when_known() {
        let meta = prompt_meta(Some(ProtocolVersion::V_2026_07_28))
            .expect("a known version sets the request meta");
        assert_eq!(meta.protocol_version(), Some(ProtocolVersion::V_2026_07_28));
        let encoded = serde_json::to_value(&meta).expect("request _meta encodes as JSON");
        assert_eq!(
            encoded["io.modelcontextprotocol/protocolVersion"],
            json!("2026-07-28"),
            "the key a strict client checks must be the one on the wire: {encoded}"
        );
        assert!(
            prompt_meta(None).is_none(),
            "an undeterminable version invents nothing"
        );
    }

    #[test]
    fn a_table_mutation_prompt_carries_exact_values_and_filters_without_sql() {
        let input = UpdateRows {
            table: Table {
                schema: Some("sales".to_owned()),
                name: "Items".to_owned(),
            },
            values: BTreeMap::from([
                ("label".to_owned(), json!("text \"quoted\"\nline")),
                ("qty".to_owned(), json!(2)),
                ("active".to_owned(), json!(true)),
                ("cleared".to_owned(), json!(null)),
            ]),
            filters: BTreeMap::from([
                ("id".to_owned(), json!(7)),
                ("region".to_owned(), json!("null")),
                ("missing".to_owned(), json!(null)),
            ]),
        };
        let subject = input.approval().expect("a mutation has a subject");
        let message = subject.message();
        for expected in [
            "update_rows",
            r#"schema "sales", table "Items""#,
            r#"{"active":true,"cleared":null,"label":"text \"quoted\"\nline","qty":2}"#,
            r#"{"id":7,"missing":null,"region":"null"}"#,
            "equality predicates joined with AND",
            "JSON null matches SQL NULL",
            "At most 100 rows are targeted; a larger change is rolled back.",
        ] {
            assert!(message.contains(expected), "{message}");
        }
        for unexpected in ["UPDATE", "SET ", "@P1"] {
            assert!(!message.contains(unexpected), "{message}");
        }
        assert!(
            message.chars().all(|character| !character.is_control()),
            "{message}"
        );
    }

    #[test]
    fn non_applicable_details_are_marked_explicitly() {
        let insert = InsertRow {
            table: Table {
                schema: None,
                name: "Items".to_owned(),
            },
            values: BTreeMap::from([("label".to_owned(), json!("x"))]),
        };
        let message = insert
            .approval()
            .expect("a mutation has a subject")
            .message();
        assert!(
            message.contains(r#"insert_row on schema "dbo", table "Items""#),
            "{message}"
        );
        assert!(message.contains(r#"{"label":"x"}"#), "{message}");
        assert!(
            message.contains(
                "Filters (equality predicates joined with AND; JSON null matches SQL NULL): \
                 none (no existing rows are matched)"
            ),
            "{message}"
        );

        let delete = DeleteRows {
            table: Table {
                schema: None,
                name: "Items".to_owned(),
            },
            filters: BTreeMap::from([("id".to_owned(), json!(1))]),
        };
        let message = delete
            .approval()
            .expect("a mutation has a subject")
            .message();
        assert!(
            message.contains(r#"delete_rows on schema "dbo", table "Items""#),
            "{message}"
        );
        assert!(message.contains(r#"{"id":1}"#), "{message}");
        assert!(
            message.contains(
                "Values to write (JSON; null is SQL NULL, \"null\" is text): \
                 none (no column values are written)"
            ),
            "{message}"
        );
    }

    #[test]
    fn target_schema_and_table_stay_unambiguous() {
        let input = DeleteRows {
            table: Table {
                schema: Some("a.b".to_owned()),
                name: "c.d".to_owned(),
            },
            filters: BTreeMap::from([("id".to_owned(), json!(1))]),
        };
        let message = input
            .approval()
            .expect("a mutation has a subject")
            .message();
        assert!(
            message.contains(r#"schema "a.b", table "c.d""#),
            "{message}"
        );
    }

    #[test]
    fn a_batch_prompt_carries_the_exact_sql_and_no_approval_arguments() {
        let sql = "CREATE PROCEDURE dbo.usp_sum @a int, @b int AS SELECT @a + @b AS total";
        let input = Query {
            sql: sql.to_owned(),
            limit: None,
        };
        let subject = input.approval().expect("query always needs approval");
        let message = subject.message();
        assert!(message.contains("query"), "{message}");
        assert!(
            message.contains(sql),
            "the prompt must carry the exact batch"
        );
        assert!(message.contains("no row limit"), "{message}");
    }

    #[test]
    fn reads_have_no_approval_subject() {
        assert!(
            ListTables {
                schema: None,
                offset: 0,
            }
            .approval()
            .is_none()
        );
        assert!(
            DescribeTable {
                table: Table {
                    name: "Items".to_owned(),
                    schema: None,
                },
                offset: 0,
            }
            .approval()
            .is_none()
        );
        assert!(
            SelectRows {
                table: Table {
                    name: "Items".to_owned(),
                    schema: None,
                },
                columns: vec!["id".to_owned()],
                filters: BTreeMap::new(),
                order_by: Vec::new(),
                offset: 0,
                limit: None,
            }
            .approval()
            .is_none()
        );
    }

    /// The binding of a round to its prepared operation: key order is not a
    /// difference, every other difference is.
    #[test]
    fn canonical_arguments_ignore_key_order_and_keep_every_other_difference() {
        let ordered: JsonObject = serde_json::from_value(json!({
            "table": {"schema": "sales", "name": "Items"},
            "filters": {"id": 7, "region": "r"},
        }))
        .expect("object arguments");
        let reordered: JsonObject = serde_json::from_value(json!({
            "filters": {"region": "r", "id": 7},
            "table": {"name": "Items", "schema": "sales"},
        }))
        .expect("object arguments");
        assert_eq!(canonical(&ordered), canonical(&reordered));
        for other in [
            json!({"table": {"schema": "sales", "name": "Items"}, "filters": {"id": 8, "region": "r"}}),
            json!({"table": {"schema": "sales", "name": "Items"}, "filters": {"id": 7}}),
            json!({"table": {"schema": "sales", "name": "items"}, "filters": {"id": 7, "region": "r"}}),
            json!({"sql": "SELECT 1"}),
        ] {
            let differing: JsonObject =
                serde_json::from_value(other.clone()).expect("object arguments");
            assert_ne!(
                canonical(&ordered),
                canonical(&differing),
                "{other} must not bind the same operation"
            );
        }
    }

    /// Each state is unguessable, distinct, and names at most one prepared
    /// operation: it authorizes one answer, for that tool and those arguments.
    #[test]
    fn a_round_state_is_single_use_and_bound_to_one_prepared_operation() {
        let pending = Pending::default();
        let input = Query {
            sql: "SELECT 1".to_owned(),
            limit: None,
        };
        let subject = input.approval().expect("query always needs approval");
        let round = pending
            .open(
                "query",
                "{\"sql\":\"SELECT 1\"}",
                &subject,
                ProtocolVersion::V_2026_07_28,
            )
            .expect("a form round is built");
        let requests = round.input_requests.as_ref().expect("one request");
        assert_eq!(requests.len(), 1, "one question per round");
        let (key, request) = requests.iter().next().expect("one request");
        assert!(
            key.starts_with("approval-") && key.len() >= 32,
            "the answer key is an opaque handle: {key}"
        );
        assert_eq!(
            serde_json::to_value(request).expect("a request encodes"),
            json!({
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": subject.message(),
                    "requestedSchema": serde_json::to_value(
                        ElicitationSchema::from_type::<Confirmation>().expect("the answer schema")
                    )
                    .expect("the schema encodes"),
                    "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"},
                },
            }),
            "the round must carry the same question the push prompt carries"
        );
        let state = round
            .request_state
            .clone()
            .expect("a round carries a state");
        assert_eq!(state.len(), 64, "32 bytes of OS randomness as hex: {state}");
        assert!(
            state.chars().all(|character| character.is_ascii_hexdigit()),
            "the state is an opaque token: {state}"
        );
        assert_ne!(state, *key, "the key and the state are separate handles");

        let second = pending
            .open(
                "query",
                "{\"sql\":\"SELECT 1\"}",
                &subject,
                ProtocolVersion::V_2026_07_28,
            )
            .expect("a form round is built");
        assert_ne!(
            second.request_state.as_deref(),
            Some(state.as_str()),
            "two rounds never share a state"
        );

        // Unknown, differently bound and consumed states authorize nothing.
        assert!(
            pending
                .claim("query", "{\"sql\":\"SELECT 1\"}", &"0".repeat(64))
                .is_none()
        );
        assert!(
            pending
                .claim("query", "{\"sql\":\"SELECT 2\"}", &state)
                .is_none(),
            "another operation must not be authorized by this state"
        );
        assert!(
            pending
                .claim("insert_row", "{\"sql\":\"SELECT 1\"}", &state)
                .is_none(),
            "another tool must not be authorized by this state"
        );
        assert_eq!(
            pending.claim("query", "{\"sql\":\"SELECT 1\"}", &state),
            Some(key.clone()),
            "a wrong retry must not spend the question that was asked"
        );
        assert!(
            pending
                .claim("query", "{\"sql\":\"SELECT 1\"}", &state)
                .is_none(),
            "a consumed state authorizes nothing"
        );
    }

    #[test]
    fn an_expired_round_authorizes_nothing_and_is_not_remembered() {
        let pending = Pending::default();
        let expired = Instant::now()
            .checked_sub(TIMEOUT + Duration::from_secs(1))
            .expect("a representable instant");
        pending
            .register("query", "{}", "approval-old", "state-old", expired)
            .expect("the round is stored");
        assert!(
            pending.claim("query", "{}", "state-old").is_none(),
            "the answer window is the same as the push prompt's"
        );

        // A fresh round is offered after the expired one, and the expired entry
        // is gone rather than lingering in the store.
        let live = Instant::now()
            .checked_sub(TIMEOUT / 2)
            .expect("a representable instant");
        pending
            .register("query", "{}", "approval-live", "state-live", live)
            .expect("the round is stored");
        assert_eq!(
            pending.claim("query", "{}", "state-live"),
            Some("approval-live".to_owned()),
            "a round inside its window is still answerable"
        );
        assert!(
            pending.claim("query", "{}", "state-old").is_none(),
            "an expired round stays refused"
        );
    }

    /// The cap counts only live rounds: a store full of expired entries is
    /// pruned first, so those entries cannot keep a new question from being
    /// asked.
    #[test]
    fn a_full_store_prunes_expired_rounds_before_refusing_a_new_round() {
        let pending = Pending::default();
        let expired = Instant::now()
            .checked_sub(TIMEOUT + Duration::from_secs(1))
            .expect("a representable instant");
        {
            let mut rounds = pending.rounds.lock().expect("round store");
            for index in 0..MAX_ROUNDS {
                rounds.insert(
                    format!("state-{index}"),
                    Round {
                        tool: "query",
                        canonical: "{}".to_owned(),
                        key: format!("approval-{index}"),
                        asked: expired,
                    },
                );
            }
        }
        assert_eq!(
            pending.rounds.lock().expect("round store").len(),
            MAX_ROUNDS,
            "the setup must fill the store to its cap"
        );

        let input = Query {
            sql: "SELECT 1".to_owned(),
            limit: None,
        };
        let subject = input.approval().expect("query always needs approval");
        let round = pending
            .open(
                "query",
                "{\"sql\":\"SELECT 1\"}",
                &subject,
                ProtocolVersion::V_2026_07_28,
            )
            .expect("expired rounds are pruned before the cap refuses a new one");
        let state = round
            .request_state
            .clone()
            .expect("a round carries a state");
        assert_eq!(
            pending.rounds.lock().expect("round store").len(),
            1,
            "pruning dropped the expired entries and stored only the new round"
        );
        assert!(
            pending
                .claim("query", "{\"sql\":\"SELECT 1\"}", &state)
                .is_some(),
            "the round asked after pruning is answerable"
        );
    }

    /// The measured 2026-07-28 host answers `accept` for both of its buttons:
    /// the typed confirmation is the only signal that separates yes from no.
    #[test]
    fn only_an_accept_with_an_explicit_confirmation_grants() {
        let key = "approval-key";
        for reply in [
            json!({"action": "accept", "content": {"confirm": true}}),
            json!({"action": "accept", "content": {"confirm": true}, "_meta": {}}),
            // Content the push prompt also accepts: the same `Confirmation`
            // decoding decides both channels, so neither can be the weaker one.
            json!({"action": "accept", "content": {"confirm": true, "extra": 1}}),
        ] {
            let responses: InputResponses =
                serde_json::from_value(json!({(key): reply.clone()})).expect("an answer map");
            assert_eq!(
                answer(&responses, key).audit_name(),
                "granted",
                "{reply} is the one answer that runs the mutation"
            );
        }
        assert!(
            Decision::Granted.permitted() && !Decision::Denied.permitted(),
            "only a granted decision may reach the database"
        );
    }

    #[test]
    fn no_other_answer_grants() {
        let key = "approval-key";
        for reply in [
            json!({"action": "accept", "content": {"confirm": false}}),
            json!({"action": "accept"}),
            json!({"action": "accept", "content": {}}),
            json!({"action": "accept", "content": {"confirm": "true"}}),
            json!({"action": "accept", "content": {"confirm": 1}}),
            json!({"action": "accept", "content": [true]}),
            json!({"action": "decline"}),
            json!({"action": "cancel"}),
            json!({"content": {"confirm": true}}),
            json!("accept"),
            json!({}),
        ] {
            let responses: InputResponses =
                serde_json::from_value(json!({(key): reply.clone()})).expect("an answer map");
            assert_eq!(
                answer(&responses, key).audit_name(),
                "denied",
                "{reply} must not grant"
            );
        }
        for responses in [
            json!({"other": {"action": "accept", "content": {"confirm": true}}}),
            json!({}),
            json!({
                (key): {"action": "accept", "content": {"confirm": true}},
                "other": {"action": "accept", "content": {"confirm": true}},
            }),
        ] {
            let responses: InputResponses =
                serde_json::from_value(responses.clone()).expect("an answer map");
            assert_eq!(
                answer(&responses, key).audit_name(),
                "denied",
                "{responses:?} must not grant"
            );
        }
    }
}
