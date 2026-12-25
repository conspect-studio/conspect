//! This table is the authorization boundary between MCP and REST. Adding a row
//! requires review of its REST scopes, side effects and response data. `OpenAPI` is
//! documentation, not an execution allowlist.

use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tower::ServiceExt as _;

use super::Caller;
use crate::auth::{authorize_output, Principal};

const MAX_REST_BYTES: usize = 512 * 1024;
const MAX_PAGE_BYTES: usize = 32 * 1024;
const MAX_LIMIT: usize = 50;
const OP_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Output {
    Json,
    Page,
    Identity,
    IdentityPage,
}

impl Output {
    fn paged(self) -> bool {
        matches!(self, Self::Page | Self::IdentityPage)
    }
}

struct Operation {
    name: &'static str,
    verb: &'static str,
    suffix: &'static str,
    detail: &'static str,
    output: Output,
    body: Option<&'static str>,
    write: bool,
    idem: bool,
}

// Use static path templates only; the sole dynamic segment is one validated id.
macro_rules! op {
    ($name:literal, $verb:literal, $suffix:literal, $detail:literal, $output:ident, $body:expr, $write:expr, $idem:expr) => {
        Operation {
            name: $name,
            verb: $verb,
            suffix: $suffix,
            detail: $detail,
            output: Output::$output,
            body: $body,
            write: $write,
            idem: $idem,
        }
    };
    ($name:literal, $suffix:literal, $detail:literal, $output:ident) => {
        op!($name, "GET", $suffix, $detail, $output, None, false, false)
    };
}

const OUTPUT_ROUTE: &str = "Routing document, e.g. {\"target\":{\"kind\":\"output\",\"output\":\"my-output\",\"stream\":\"video\"},\"feed\":{\"bus\":\"program\"}}. Check the plan before taking.";
const SWITCHER_COMMAND: &str = "Switcher document, e.g. {\"me\":\"me1\",\"program\":\"main\",\"action\":\"select_preview\",\"source\":\"cam1\"}. Supported actions: select_preview, cut, auto. For auto include duration_frames. For the exact command, action must match its operation.";
const OPERATIONS: &[Operation] = &[
    op!(
        "layout_list",
        "/layouts",
        "List permitted layout IDs and names.",
        IdentityPage
    ),
    op!(
        "layout_get",
        "/layouts/{id}",
        "Read a permitted layout's identity and ETag.",
        Identity
    ),
    op!(
        "source_status_list",
        "/sources/status",
        "List permitted input source activation and demand status.",
        Page
    ),
    op!(
        "source_status_get",
        "/sources/{id}/status",
        "Read one input source's demand status.",
        Json
    ),
    op!(
        "source_start",
        "POST",
        "/sources/{id}/start",
        "Start an existing input source. Does not accept a URL or configure a source.",
        Json,
        None,
        true,
        false
    ),
    op!(
        "source_stop",
        "POST",
        "/sources/{id}/stop",
        "Stop an existing input source when not in use.",
        Json,
        None,
        true,
        false
    ),
    op!(
        "input_streams",
        "/inputs/{id}/streams",
        "Inspect an input's elementary stream inventory.",
        Json
    ),
    op!(
        "output_list",
        "/outputs",
        "List permitted output IDs and names, not transport configuration.",
        IdentityPage
    ),
    op!(
        "routing_get",
        "/routing",
        "Inspect current output routes and bus state under existing grants.",
        Json
    ),
    op!(
        "output_plan",
        "POST",
        "/routing/plan",
        "Classify an output route without applying it.",
        Json,
        Some(OUTPUT_ROUTE),
        false,
        false
    ),
    op!(
        "output_take",
        "POST",
        "/routing/output/take",
        "Apply a reviewed output route. This can change an on-air output.",
        Json,
        Some(OUTPUT_ROUTE),
        true,
        true
    ),
    op!(
        "player_list",
        "/media/players",
        "List permitted player IDs and names without player configuration.",
        IdentityPage
    ),
    op!(
        "player_status_get",
        "/media/players/{id}/status",
        "Read actual media-player status.",
        Json
    ),
    op!(
        "player_play",
        "POST",
        "/media/players/{id}/play",
        "Play an existing loaded media player.",
        Json,
        None,
        true,
        true
    ),
    op!(
        "player_pause",
        "POST",
        "/media/players/{id}/pause",
        "Pause an existing media player.",
        Json,
        None,
        true,
        true
    ),
    op!(
        "player_stop",
        "POST",
        "/media/players/{id}/stop",
        "Stop and re-cue an existing media player.",
        Json,
        None,
        true,
        true
    ),
    op!(
        "salvo_list",
        "/salvos",
        "List permitted salvo IDs and names.",
        IdentityPage
    ),
    op!(
        "salvo_get",
        "/salvos/{id}",
        "Read a permitted salvo's identity and ETag.",
        Identity
    ),
    op!(
        "switcher_get",
        "/switcher/{id}",
        "Inspect one permitted switcher M/E's current state.",
        Json
    ),
    op!("switcher_plan", "POST", "/switcher/plan", "Check a preview select, cut or auto against the current switcher scene without applying it.", Json, Some(SWITCHER_COMMAND), false, false),
    op!("switcher_select_preview", "POST", "/switcher/commands/select_preview", "Select a source on switcher Preview after reviewing the plan.", Json, Some(SWITCHER_COMMAND), true, true),
    op!("switcher_cut", "POST", "/switcher/commands/cut", "Cut switcher Preview to the on-air Program after reviewing the plan.", Json, Some(SWITCHER_COMMAND), true, true),
    op!("switcher_auto", "POST", "/switcher/commands/auto", "Transition switcher Preview to the on-air Program after reviewing the plan.", Json, Some(SWITCHER_COMMAND), true, true),
];

const ID: &str =
    "Object ID (ASCII letters, digits, dot, underscore, colon or hyphen; not dot or dot-dot).";

fn schema(properties: &Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

pub(super) fn list() -> Value {
    let hints = json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false});
    json!({"tools":[
        {"name":"search_operations","description":"Search approved Conspect operation names and descriptions.","inputSchema":schema(&json!({"query":{"type":"string","maxLength":128}}), &[]),"annotations":hints},
        {"name":"describe_operation","description":"Get the arguments, REST documentation reference and impact of an approved operation.","inputSchema":schema(&json!({"operation":{"type":"string"}}), &["operation"]),"annotations":hints},
        {"name":"invoke_operation","description":"Run one approved Conspect operation with the caller's existing REST grants. Describe first. Explicitly confirm writes only after operator approval.","inputSchema":schema(&json!({
            "operation":{"type":"string"},"id":{"type":"string","maxLength":128,"description":ID},"body":{"type":"object"},
            "confirm":{"type":"boolean"},"idempotencyKey":{"type":"string","maxLength":128},
            "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":MAX_LIMIT}
        }), &["operation"]),"annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":false,"openWorldHint":false}}
    ]})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(default)]
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Describe {
    operation: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Invoke {
    operation: String,
    id: Option<String>,
    body: Option<Value>,
    confirm: Option<bool>,
    idempotency_key: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn find(name: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|op| op.name == name)
}

fn summary(op: &Operation) -> Value {
    json!({"operation":op.name,"description":op.detail,"mutates":op.write})
}

fn describe(op: &Operation) -> Value {
    let mut doc = Map::from_iter([
        (String::from("operation"), json!(op.name)),
        (String::from("description"), json!(op.detail)),
        (String::from("mutates"), json!(op.write)),
    ]);
    doc.insert(("method").to_owned(), json!(op.verb));
    doc.insert(
        ("pathTemplate").to_owned(),
        json!(format!("/api/v1{}", op.suffix)),
    );
    doc.insert(("openapi").to_owned(), json!("/api/v1/openapi.json"));
    let mut args = Map::from_iter([(
        String::from("operation"),
        json!({"type":"string","const":op.name}),
    )]);
    let mut required = vec!["operation"];
    if op.suffix.contains("{id}") {
        args.insert(
            ("id").to_owned(),
            json!({"type":"string","maxLength":128,"description":ID}),
        );
        required.push("id");
    }
    if let Some(body) = op.body {
        args.insert(
            ("body").to_owned(),
            json!({"type":"object","description":body}),
        );
        required.push("body");
    }
    if op.write {
        args.insert(("confirm").to_owned(), json!({"const":true,"description":"Set only after operator approval for this exact action and target."}));
        required.push("confirm");
    }
    if op.idem {
        args.insert(("idempotencyKey").to_owned(), json!({"type":"string","maxLength":128,"description":"Unique per action. Reuse only when retrying the same action."}));
        required.push("idempotencyKey");
    }
    if op.output.paged() {
        args.insert(
            ("offset").to_owned(),
            json!({"type":"integer","minimum":0,"default":0}),
        );
        args.insert(
            ("limit").to_owned(),
            json!({"type":"integer","minimum":1,"maximum":MAX_LIMIT,"default":20}),
        );
    }
    doc.insert(
        ("arguments").to_owned(),
        schema(&Value::Object(args), &required),
    );
    Value::Object(doc)
}

fn result(value: &Value, is_error: bool) -> Value {
    json!({"isError":is_error,"structuredContent":value,"content":[{"type":"text","text":value.to_string()}]})
}

fn fail(message: &str) -> Value {
    result(&json!({"message":message}), true)
}

pub(super) async fn call(
    control: &Router,
    caller: &Caller<'_>,
    principal: &Principal,
    params: &Value,
) -> Option<Value> {
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return None;
    }
    let response = match params["name"].as_str()? {
        "search_operations" => match serde_json::from_value::<Search>(args) {
            Ok(search) if search.query.len() <= 128 => {
                let query = search.query.to_ascii_lowercase();
                let ops: Vec<_> = OPERATIONS
                    .iter()
                    .filter(|op| {
                        query.split_ascii_whitespace().all(|word| {
                            op.name.contains(word) || op.detail.to_ascii_lowercase().contains(word)
                        })
                    })
                    .map(summary)
                    .collect();
                result(&json!({"operations":ops}), false)
            }
            _ => fail("Expected an optional query of at most 128 bytes."),
        },
        "describe_operation" => serde_json::from_value::<Describe>(args)
            .ok()
            .and_then(|args| find(&args.operation))
            .map_or_else(
                || fail("Unknown operation. Use search_operations."),
                |op| result(&describe(op), false),
            ),
        "invoke_operation" => match serde_json::from_value::<Invoke>(std::mem::take(&mut args)) {
            Ok(args) => invoke(control, caller, principal, args).await,
            Err(_) => fail("Invalid arguments. Use describe_operation to check accepted fields."),
        },
        _ => return None,
    };
    Some(response)
}

fn safe_id(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn build(
    op: &Operation,
    caller: &Caller<'_>,
    args: &Invoke,
) -> Result<Request<Body>, &'static str> {
    let path = match (op.suffix.contains("{id}"), args.id.as_deref()) {
        (true, Some(id)) if safe_id(id) => op.suffix.replace("{id}", id),
        (false, None) => op.suffix.to_owned(),
        _ => return Err("Unexpected or invalid object ID. Use describe_operation."),
    };
    if (op.write && args.confirm != Some(true)) || (!op.write && args.confirm.is_some()) {
        return Err(
            "A write requires confirm=true after operator approval; omit confirm for reads.",
        );
    }
    let mut req = Request::builder()
        .method(op.verb)
        .uri(format!("/api/v1{path}"))
        .header(header::ACCEPT, "application/json");
    req = match caller {
        Caller::Bearer(auth) => req.header(header::AUTHORIZATION, *auth),
        Caller::App(app) => req.extension(app.clone()),
    };
    match (op.idem, args.idempotency_key.as_deref()) {
        (true, Some(key)) if safe_id(key) => req = req.header("idempotency-key", key),
        (false, None) => {}
        _ => return Err("Unexpected, missing or invalid idempotencyKey. Use describe_operation."),
    }
    if args.limit.is_some_and(|n| n == 0 || n > MAX_LIMIT)
        || (!op.output.paged() && (args.limit.is_some() || args.offset.is_some()))
    {
        return Err("Unexpected or invalid pagination. Use describe_operation.");
    }
    let body = match (&op.body, &args.body) {
        (Some(_), Some(body)) if valid_body(op, body) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        (None, None) => Body::empty(),
        _ => return Err("Unexpected or invalid body. Use describe_operation."),
    };
    req.body(body).map_err(|_| "Invalid invocation.")
}

fn valid_body(op: &Operation, body: &Value) -> bool {
    // The output-plan REST handler also accepts a different crosspoint
    // operation. Do not expose that dispatch branch through this tool.
    match op.name {
        "output_plan" | "output_take" => {
            body.pointer("/target/kind").and_then(Value::as_str) == Some("output")
        }
        "switcher_plan" => matches!(
            body.get("action").and_then(Value::as_str),
            Some("select_preview" | "cut" | "auto")
        ),
        "switcher_select_preview" => {
            body.get("action").and_then(Value::as_str) == Some("select_preview")
        }
        "switcher_cut" => body.get("action").and_then(Value::as_str) == Some("cut"),
        "switcher_auto" => body.get("action").and_then(Value::as_str) == Some("auto"),
        _ => false,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one bounded REST request and its response projection"
)]
async fn invoke(
    control: &Router,
    caller: &Caller<'_>,
    principal: &Principal,
    args: Invoke,
) -> Value {
    let Some(op) = find(&args.operation) else {
        return fail("Unknown operation. Use search_operations.");
    };
    // The existing switcher snapshot includes selected source and stinger
    // identities. Do not expose them to a scoped caller through this facade.
    if op.name == "switcher_get" && !principal.is_global() {
        return result(
            &json!({"status":403,"message":"Switcher inspection requires unscoped read grants"}),
            true,
        );
    }
    let request = match build(op, caller, &args) {
        Ok(request) => request,
        Err(reason) => return fail(reason),
    };
    let processed = async {
        let (parts, body) = control
            .clone()
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {})
            .into_parts();
        let status = parts.status.as_u16();
        let mut output = Map::from_iter([(String::from("status"), json!(status))]);
        if let Some(request_id) = parts
            .headers
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
        {
            output.insert("requestId".to_owned(), json!(request_id));
        }
        if !parts.status.is_success() {
            // REST problem detail can contain untrusted input, internal URLs or
            // identifiers outside a caller's scope. Never echo it to the model.
            output.insert(
                "message".to_owned(),
                json!(parts
                    .status
                    .canonical_reason()
                    .unwrap_or("Control operation refused")),
            );
            return result(&Value::Object(output), true);
        }
        if let Some(tag) = parts
            .headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
        {
            output.insert(("etag").to_owned(), json!(tag));
        }
        if parts.status == StatusCode::NO_CONTENT {
            return result(&Value::Object(output), false);
        }
        let Ok(bytes) = to_bytes(body, MAX_REST_BYTES).await else {
            return fail("Control response exceeds the size limit or could not be read. Check actual state before retrying a write.");
        };
        let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
            return fail("Expected a JSON control response.");
        };
        if op.output.paged() {
            let Some(items) = body.as_array() else {
                return fail("Expected an array control response.");
            };
            // REST's inventory filters the object axis; enforce the output
            // axis before computing the page and its offsets as well.
            let items: Vec<_> = items
                .iter()
                .filter(|row| {
                    op.name != "output_list"
                        || row
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| authorize_output(principal, id).is_ok())
                })
                .collect();
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(20);
            let mut page = Vec::new();
            let mut used = 0_usize;
            for item in items.iter().skip(offset).take(limit) {
                let item = if op.output == Output::IdentityPage {
                    identity(item)
                } else {
                    (*item).clone()
                };
                used += item.to_string().len() + 1;
                if used > MAX_PAGE_BYTES {
                    break;
                }
                page.push(item);
            }
            if page.is_empty() && offset < items.len() {
                return fail("One item exceeds the result limit. Read individual status instead.");
            }
            let next = offset.saturating_add(page.len());
            if next < items.len() {
                output.insert(("nextOffset").to_owned(), json!(next));
            }
            output.insert(("body").to_owned(), json!(page));
        } else {
            let body = if op.output == Output::Identity {
                identity(&body)
            } else {
                body
            };
            output.insert("body".to_owned(), body);
        }
        let output = Value::Object(output);
        if output.to_string().len() > MAX_PAGE_BYTES + 1024 {
            return fail("Control result exceeds the size limit. Use individual status reads where available. For writes, check actual state before retrying.");
        }
        result(&output, false)
    };
    tokio::time::timeout(OP_TIMEOUT, processed)
        .await
        .unwrap_or_else(|_| {
            fail("Control request timed out. Check actual state before retrying a write.")
        })
}

fn identity(value: &Value) -> Value {
    let mut identity = Map::new();
    for key in ["id", "name", "kind"] {
        if let Some(field) = value.get(key).filter(|v| v.is_string()) {
            identity.insert((key).to_owned(), field.clone());
        }
    }
    Value::Object(identity)
}
