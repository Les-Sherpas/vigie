//! The API's `OpenAPI` 3.1 document, generated: utoipa collects each route's `#[utoipa::path]` and the types it reads
//! and answers as the router is built ([`super::routes::router`]). `GET /v1/openapi.json` serves it; `just openapi` writes it
//! and a release attaches it, which the integrator pins to check its forwarded routes against (spec §10.2).

use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::OpenApiRouter;
use vigie_core::json::dumps;

use super::{Problem, Shared, routes};

/// The document's frame: its title and version, the bearer token every operation needs unless it says otherwise.
#[derive(OpenApi)]
#[openapi(
    info(title = "vigied API"),
    components(schemas(Problem)),
    modifiers(&Security),
    security(("bearer" = []))
)]
struct ApiDoc;

struct Security;

impl Modify for Security {
    fn modify(&self, doc: &mut utoipa::openapi::OpenApi) {
        let components = doc.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
        );
    }
}

/// The routes with the document they declare.
pub fn routed() -> OpenApiRouter<Shared> {
    OpenApiRouter::with_openapi(ApiDoc::openapi()).nest("/v1", routes::router())
}

static DOC: LazyLock<Value> = LazyLock::new(|| {
    let mut doc = serde_json::to_value(routed().into_openapi()).unwrap_or(Value::Null);
    normalize(&mut doc);
    doc
});

static TEXT: LazyLock<String> = LazyLock::new(|| format!("{}\n", dumps(&DOC)));

/// The document.
pub fn document() -> &'static Value {
    &DOC
}

/// The document's bytes, as `GET /v1/openapi.json` answers them: two-space JSON and a newline.
pub fn text() -> &'static str {
    &TEXT
}

/// The document as the contract writes it: no `operationId` (the web names an operation by its method and path); a
/// nullable inline schema as a type list (`["string", "null"]`), not a `oneOf` with a null branch; numbers without
/// utoipa's Rust widths (`int32`, `double`), which the web's zod would read as bounds or as a bigint; a map's keys as
/// JSON keys, without a `propertyNames` schema; an optional request body as its type alone; the info's title and version alone (not the crate's metadata).
fn normalize(doc: &mut Value) {
    if let Some(paths) = doc.get_mut("paths").and_then(Value::as_object_mut) {
        for op in paths.values_mut().filter_map(Value::as_object_mut) {
            for op in op.values_mut().filter_map(Value::as_object_mut) {
                op.remove("operationId");
                let bodies = op
                    .get_mut("requestBody")
                    .and_then(|b| b.get_mut("content"))
                    .and_then(Value::as_object_mut);
                for media in bodies.into_iter().flat_map(|c| c.values_mut()) {
                    if let Some(schema) = media.get_mut("schema") {
                        absent_not_null(schema);
                    }
                }
            }
        }
    }
    if let Some(info) = doc.get_mut("info").and_then(Value::as_object_mut) {
        info.retain(|k, _| k == "title" || k == "version");
    }
    schemas(doc);
}

fn schemas(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(schemas),
        Value::Object(map) => {
            map.values_mut().for_each(schemas);
            fold_null(map);
            if matches!(
                map.get("format").and_then(Value::as_str),
                Some("int32" | "int64" | "double" | "float")
            ) {
                map.remove("format");
            }
            if map.get("propertyNames") == Some(&json!({ "type": "string" })) {
                map.remove("propertyNames");
            }
        }
        _ => {}
    }
}

/// An optional request body's schema: utoipa writes `Option<T>` as `oneOf: [{type: null}, T]`, but an optional body
/// is absent, never `null` (the body's `required: false` says it may be).
fn absent_not_null(schema: &mut Value) {
    let null = json!({ "type": "null" });
    let kept = match schema
        .get("oneOf")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    {
        Some([one, two]) if *one == null => two.clone(),
        Some([one, two]) if *two == null => one.clone(),
        _ => return,
    };
    *schema = kept;
}

/// `oneOf: [inline, {type: null}]` folded into the inline schema, `null` added to its type (and its enum).
fn fold_null(map: &mut Map<String, Value>) {
    let null = json!({ "type": "null" });
    let inner = match map
        .get("oneOf")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    {
        Some([one, two]) if *two == null => one,
        Some([one, two]) if *one == null => two,
        _ => return,
    };
    let Some(inner) = inner.as_object().cloned() else {
        return;
    };
    let Some(ty) = inner.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    map.remove("oneOf");
    for (k, v) in inner {
        map.entry(k).or_insert(v);
    }
    map.insert("type".into(), json!([ty, "null"]));
    if let Some(values) = map.get_mut("enum").and_then(Value::as_array_mut) {
        values.push(Value::Null);
    }
}
