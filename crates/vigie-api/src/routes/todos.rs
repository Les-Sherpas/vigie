//! The to-do routes (spec §3.2): the Inbox's reads, the triage mutations, the bulk action, the ticket links. Over
//! `vigie-store`, with no workspace: the one inbox. A read takes `viewer=<workspace>`:
//! `subjects` then holds the slugs of the tickets linked in that workspace (every link is in `tickets`, whatever its
//! workspace). The investigate and follow-up routes are `investigate` and `followups`.

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::IntoParams;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use vigie_core::Error;
use vigie_core::levels::parse_level;
use vigie_store::cursor;
use vigie_store::followups::{Followup, of_todo, of_todos};
use vigie_store::links::{link_todo, list_links, unlink_todo};
use vigie_store::query::{self, DEFAULT_PAGE, DEFAULT_SORT, MAX_LIMIT, parse_sort, split_list};
use vigie_store::sources::BARE_SOURCES;
use vigie_store::store::{
    NewTodo, Todo, add_todo, check_title, mark_todos_seen, postpone_todo, resolve_todo_id,
    set_todo_level, set_todo_state, undo_todo,
};

use crate::error::{ApiError, ApiResult, not_found, ok};
use crate::extract::{self, INT_MAX, Json, Path, Query};
use crate::schema::{self, BulkAction};
use crate::{Caller, Shared};

pub fn routes() -> OpenApiRouter<Shared> {
    OpenApiRouter::new()
        .routes(routes!(todos, todo_create))
        .routes(routes!(todo_ids))
        .routes(routes!(todo_generation))
        .routes(routes!(todos_seen))
        .routes(routes!(todos_bulk))
        .routes(routes!(todo))
        .routes(routes!(todo_state))
        .routes(routes!(todo_level))
        .routes(routes!(todo_postpone))
        .routes(routes!(todo_undo))
        .routes(routes!(todo_link))
        .routes(routes!(todo_unlink))
        .routes(routes!(links))
}

/// A reader's mistake (an unknown band, sort or value) answers 400; a broken db stays the error it is.
fn bad_input(e: Error) -> ApiError {
    match e {
        Error::Refused { message, .. } => ApiError::invalid(message),
        other => ApiError::from(other),
    }
}

/// The workspace whose tickets `subjects` names.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct Viewer {
    /// the host workspace whose ticket slugs `subjects` holds; absent, `subjects` is empty (`tickets` holds them all)
    #[serde(default, deserialize_with = "extract::present")]
    #[param(nullable = false, min_length = 1)]
    viewer: Option<String>,
}

fn viewed(todo: Todo, viewer: Option<&str>) -> Todo {
    match viewer {
        Some(workspace) => todo.viewed_by(workspace),
        None => todo,
    }
}

/// The filters of a todos read, each a comma-separated list but `q`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct TodoFilters {
    /// comma-separated bands: needs, hand, later, closed (stale, postponed, done, cancelled, noise) (default: every band)
    #[param(nullable = false)]
    band: Option<String>,
    /// comma-separated age steps of the cited message (else the todo): today (under a day), week (1-7 days), month (7-30 days), older
    #[param(nullable = false)]
    age: Option<String>,
    /// comma-separated channels (gmail-work, slack, …); a todo with no citation counts by its own channel
    #[param(nullable = false)]
    source: Option<String>,
    /// comma-separated levels: CRITICAL, HIGH, MEDIUM, LOW, NONE
    #[param(nullable = false)]
    level: Option<String>,
    /// comma-separated states: new, `in_progress`, ask, error, done, stale, cancelled, noise, postponed
    #[param(nullable = false)]
    state: Option<String>,
    /// comma-separated: asked (the user accepted what they were asked to take on), made (they said they would do it), no (default: every one)
    #[param(nullable = false)]
    commitment: Option<String>,
    /// words, matched as prefixes over the titles, the texts and the cited messages
    #[param(nullable = false)]
    q: Option<String>,
    /// the host workspace whose ticket slugs `subjects` holds
    #[param(nullable = false)]
    viewer: Option<String>,
}

/// A todos page beside its filters: its order and its window.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct PageQuery {
    /// comma-separated keys, `-` for descending (level,-age,state,source,title); default level,-age
    #[param(nullable = false)]
    sort: Option<String>,
    /// rows this page holds, at most 200; 0 reads none and only the totals
    #[serde(
        default = "default_page",
        deserialize_with = "extract::int::<_, 0, 200>"
    )]
    #[param(minimum = 0, maximum = 200, default = 50)]
    limit: i64,
    /// rows to skip in the order asked: page n of `limit` rows is (n - 1) * limit
    #[serde(default, deserialize_with = "extract::int::<_, 0, INT_MAX>")]
    #[param(minimum = 0, default = 0)]
    offset: i64,
    /// the `next_cursor` of the previous page: this page starts right after its last row; bound to the sort and the
    /// filters it was read with, and not combined with `offset`
    #[param(nullable = false)]
    cursor: Option<String>,
}

fn default_page() -> i64 {
    i64::try_from(DEFAULT_PAGE).unwrap_or(50)
}

/// The filters a todos request names, checked.
fn todo_filters(q: &TodoFilters) -> Result<query::Filters, ApiError> {
    let list = |value: &Option<String>| value.as_deref().map_or_else(Vec::new, split_list);
    let mut filters = query::filters(
        &list(&q.band),
        &list(&q.age),
        &list(&q.source),
        &list(&q.level),
        &list(&q.state),
        q.q.as_deref().unwrap_or_default(),
    )
    .map_err(bad_input)?;
    filters.commitment = query::commitment_values(&list(&q.commitment)).map_err(bad_input)?;
    Ok(filters)
}

/// One todo as the Inbox reads it: the todo and its follow-ups.
#[derive(Serialize)]
struct Listed<'a> {
    #[serde(flatten)]
    todo: &'a Todo,
    followups: &'a [Followup],
}

/// One page of the filters, with the totals and the counts its headers, its pager and its filter menus read.
#[utoipa::path(
    get,
    path = "/todos",
    tag = "todos",
    params(TodoFilters, PageQuery),
    responses(
        (status = 200, description = "One page of the filters, with the totals and the counts its headers read", body = schema::TodosPage),
        (status = 400, description = "The query does not fit: an unknown band, sort or value", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn todos(
    State(deps): State<Shared>,
    Query(filters): Query<TodoFilters>,
    Query(q): Query<PageQuery>,
) -> ApiResult {
    let want = todo_filters(&filters)?;
    let sort =
        parse_sort(q.sort.as_deref().unwrap_or_default(), &DEFAULT_SORT).map_err(bad_input)?;
    let limit = usize::try_from(q.limit).unwrap_or(MAX_LIMIT).min(MAX_LIMIT);
    let offset = usize::try_from(q.offset).unwrap_or(usize::MAX);
    let now = deps.now();
    let db = deps.db();
    let total = query::total(&db, &want, now)?;
    let cursor_keys = match q.cursor.as_deref().filter(|c| !c.is_empty()) {
        Some(_) if offset > 0 => {
            return Err(bad_input(Error::refused(
                "cursor and offset do not combine: read on with the cursor alone",
            )));
        }
        Some(text) => Some(cursor::decode(text, &sort, &want).map_err(bad_input)?),
        None => None,
    };
    let (page, more) = if limit == 0 {
        (Vec::new(), false)
    } else if cursor_keys.is_some() || offset == 0 {
        cursor::page_after(&db, &want, &sort, cursor_keys.as_deref(), limit, now)
            .map_err(bad_input)?
    } else {
        let page = query::page(&db, &want, &sort, Some(limit), offset, now).map_err(bad_input)?;
        let shown = i64::try_from(offset.saturating_add(page.len())).unwrap_or(i64::MAX);
        let more = shown < total;
        (page, more)
    };
    let next_cursor = match page.last() {
        Some(last) if more => Some(cursor::encode(&db, &sort, &want, &last.id, now)?),
        _ => None,
    };
    let items: Vec<Todo> = page
        .into_iter()
        .map(|todo| viewed(todo, filters.viewer.as_deref()))
        .collect();
    let ids: Vec<&str> = items.iter().map(|t| t.id.as_str()).collect();
    let mut by_todo = of_todos(&db, &ids)?;
    let followups: Vec<Vec<Followup>> = items
        .iter()
        .map(|t| by_todo.remove(&t.id).unwrap_or_default())
        .collect();
    ok(json!({
        "items": items
            .iter()
            .zip(&followups)
            .map(|(todo, followups)| Listed { todo, followups })
            .collect::<Vec<_>>(),
        "total": total,
        "counts": query::counts(&db, &want, now)?,
        "summary": query::summary(&db, now)?,
        "next_cursor": next_cursor,
    }))
}

/// Every todo the filters match, on every page, by id: what a bulk action over all of them acts on.
#[utoipa::path(
    get,
    path = "/todos/ids",
    tag = "todos",
    params(TodoFilters),
    responses(
        (status = 200, description = "Every todo the filters match, on every page, by id: what a bulk action over all of them acts on", body = schema::TodoMatches),
        (status = 400, description = "The query does not fit", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn todo_ids(State(deps): State<Shared>, Query(q): Query<TodoFilters>) -> ApiResult {
    let want = todo_filters(&q)?;
    ok(query::matching(&deps.db(), &want, deps.now())?)
}

/// The change counter: bumped by every to-do, source, link or follow-up write.
#[utoipa::path(
    get,
    path = "/todos/generation",
    tag = "todos",
    responses(
        (status = 200, description = "The change counter, 0 before the first write", body = schema::Generation),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn todo_generation(State(deps): State<Shared>) -> ApiResult {
    ok(json!({ "generation": vigie_store::generation::current(&deps.db())? }))
}

#[derive(Debug, Deserialize)]
struct TodoId {
    id: String,
}

/// The todo `id` (or an old id of it); an id it does not hold is 404.
fn todo_of(db: &vigie_db::Db, id: &str, now: f64) -> Result<Todo, Error> {
    resolve_todo_id(db, id, now).map_err(not_found)
}

/// One todo and its follow-ups.
#[utoipa::path(
    get,
    path = "/todos/{id}",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    responses(
        (status = 200, description = "The todo and its follow-ups; an old id resolves", body = schema::TodoListed),
        (status = 400, description = "The path or the query does not fit", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem)
    )
)]
async fn todo(
    State(deps): State<Shared>,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
) -> ApiResult {
    let db = deps.db();
    let found = viewed(todo_of(&db, &id, deps.now())?, viewer.as_deref());
    let followups = of_todo(&db, &found.id)?;
    ok(Listed {
        todo: &found,
        followups: &followups,
    })
}

/// Record a todo from a writer with no message to cite (`panel`).
#[utoipa::path(
    post,
    path = "/todos",
    tag = "todos",
    params(Viewer),
    request_body(content = schema::TodoSendBody),
    responses(
        (status = 200, description = "The new todo", body = schema::Todo),
        (status = 400, description = "The body does not fit: a title that is not one line of at most 60 characters, or a source that needs a message cited", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: the same text is already a todo", body = crate::Problem)
    )
)]
async fn todo_create(
    State(deps): State<Shared>,
    caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Json(body): Json<schema::TodoSendBody>,
) -> ApiResult {
    check_title(&body.title).map_err(bad_input)?;
    let source = body.source.unwrap_or_else(|| BARE_SOURCES[0].to_owned());
    if !BARE_SOURCES.contains(&source.as_str()) {
        return Err(ApiError::invalid(format!(
            "source {source:?} needs the messages it rests on: only {} records a todo with none",
            BARE_SOURCES.join(", ")
        )));
    }
    let created = add_todo(
        &deps.db(),
        &NewTodo {
            title: body.title,
            text: body.text,
            source: Some(source),
            recorded_by: Some(body.recorded_by.unwrap_or_else(|| caller.label())),
            ..NewTodo::default()
        },
        deps.now(),
    )?;
    ok(viewed(created, viewer.as_deref()))
}

/// The wire name of a request enum's value (`"in_progress"`, `"1d"`).
fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => String::new(),
    }
}

/// Move a todo to a state; `ask` and `error` need a note, the reason a person must read.
#[utoipa::path(
    post,
    path = "/todos/{id}/state",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    request_body(content = schema::TodoStateBody),
    responses(
        (status = 200, description = "The todo in its new state", body = schema::Todo),
        (status = 400, description = "The body, the path or the query does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: ask or error without a note", body = crate::Problem)
    )
)]
async fn todo_state(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::TodoStateBody>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    let todo = set_todo_state(
        &db,
        &found.id,
        &wire(&body.state),
        body.note.as_deref(),
        deps.now(),
    )?;
    ok(viewed(todo, viewer.as_deref()))
}

/// Move a todo's level, journalled, so Undo takes it back.
#[utoipa::path(
    post,
    path = "/todos/{id}/level",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    request_body(content = schema::TodoLevelBody),
    responses(
        (status = 200, description = "The todo at its new level", body = schema::Todo),
        (status = 400, description = "The body, the path or the query does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem)
    )
)]
async fn todo_level(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::TodoLevelBody>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    let level = parse_level(&wire(&body.level))?;
    ok(viewed(
        set_todo_level(&db, &found.id, level, deps.now())?,
        viewer.as_deref(),
    ))
}

/// Hide a todo until a window elapses.
#[utoipa::path(
    post,
    path = "/todos/{id}/postpone",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    request_body(content = schema::PostponeBody),
    responses(
        (status = 200, description = "The todo, hidden until its window elapses", body = schema::Todo),
        (status = 400, description = "The body, the path or the query does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem)
    )
)]
async fn todo_postpone(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::PostponeBody>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    ok(viewed(
        postpone_todo(&db, &found.id, &wire(&body.window), deps.now())?,
        viewer.as_deref(),
    ))
}

/// Take back a todo's last change of state, postpone window or level.
#[utoipa::path(
    post,
    path = "/todos/{id}/undo",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    responses(
        (status = 200, description = "The todo back in its state before the last change", body = schema::Todo),
        (status = 400, description = "The path or the query does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: nothing to undo", body = crate::Problem)
    )
)]
async fn todo_undo(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    ok(viewed(
        undo_todo(&db, &found.id, deps.now())?,
        viewer.as_deref(),
    ))
}

/// The user opened these todos in their panel. Only the user's own hand marks a todo seen: no CLI verb does, so no session marks
/// one for them.
#[utoipa::path(
    post,
    path = "/todos/seen",
    tag = "todos",
    request_body(content = schema::SeenBody),
    responses(
        (status = 200, description = "How many of the todos were marked seen", body = schema::Seen),
        (status = 400, description = "The body does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 409, description = "The caller is not the user", body = crate::Problem)
    )
)]
async fn todos_seen(
    State(deps): State<Shared>,
    caller: Caller,
    Json(body): Json<schema::SeenBody>,
) -> ApiResult {
    caller.require_user("only the user's panel marks a todo seen: no CLI verb does")?;
    ok(json!({ "seen": mark_todos_seen(&deps.db(), &body.ids, deps.now())? }))
}

/// One bulk action on one id.
fn bulk_one(db: &vigie_db::Db, body: &schema::BulkBody, id: &str, now: f64) -> Result<Todo, Error> {
    let found = todo_of(db, id, now)?;
    match body.action {
        BulkAction::State => {
            let state = body.state.as_ref().map_or_default(wire);
            set_todo_state(db, &found.id, &state, body.note.as_deref(), now)
        }
        BulkAction::Level => {
            let level = parse_level(&body.level.as_ref().map_or_default(wire))?;
            set_todo_level(db, &found.id, level, now)
        }
        BulkAction::Postpone => {
            let window = body.window.as_ref().map_or_default(wire);
            postpone_todo(db, &found.id, &window, now)
        }
        BulkAction::Undo => undo_todo(db, &found.id, now),
    }
}

/// A bulk body's fields, each with the action it belongs to.
fn check_bulk(body: &schema::BulkBody) -> Result<(), ApiError> {
    let needs = |present: bool, field: &str, action: &str| {
        if present {
            Ok(())
        } else {
            Err(ApiError::invalid(format!("action {action} needs {field}")))
        }
    };
    let only = |present: bool, field: &str, action: &str| {
        if present {
            Err(ApiError::invalid(format!(
                "{field} goes with action {action} only"
            )))
        } else {
            Ok(())
        }
    };
    let is = |action: BulkAction| body.action == action;
    if is(BulkAction::State) {
        needs(body.state.is_some(), "state", "state")?;
    } else {
        only(body.state.is_some(), "state", "state")?;
        only(body.note.is_some(), "note", "state")?;
    }
    if is(BulkAction::Level) {
        needs(body.level.is_some(), "level", "level")?;
    } else {
        only(body.level.is_some(), "level", "level")?;
    }
    if is(BulkAction::Postpone) {
        needs(body.window.is_some(), "window", "postpone")?;
    } else {
        only(body.window.is_some(), "window", "postpone")?;
    }
    Ok(())
}

/// One action over 1 to 1000 todos: each id's outcome, in `ids` order. A refused id does not
/// stop the others.
#[utoipa::path(
    post,
    path = "/todos/bulk",
    tag = "todos",
    params(Viewer),
    request_body(content = schema::BulkBody),
    responses(
        (status = 200, description = "Each id's outcome, in ids order: the todo as it is now, or the status and words its own route would have answered", body = schema::BulkResults),
        (status = 400, description = "A bad action, a field that does not go with it, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn todos_bulk(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Json(body): Json<schema::BulkBody>,
) -> ApiResult {
    check_bulk(&body)?;
    let mut results = Vec::with_capacity(body.ids.len());
    for id in &body.ids {
        let done = bulk_one(&deps.db(), &body, id, deps.now());
        results.push(match done {
            Ok(todo) => json!({"id": id, "ok": true, "todo": viewed(todo, viewer.as_deref())}),
            Err(e) => {
                json!({"id": id, "ok": false, "status": e.status(), "error": e.message()})
            }
        });
    }
    ok(json!({ "results": results }))
}

/// Link a todo to a host ticket; linking twice is a no-op.
#[utoipa::path(
    post,
    path = "/todos/{id}/link",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    request_body(content = schema::LinkBody),
    responses(
        (status = 200, description = "The todo with its link", body = schema::Todo),
        (status = 400, description = "The body does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem)
    )
)]
async fn todo_link(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::LinkBody>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    let todo = link_todo(
        &db,
        &found.id,
        &body.workspace,
        &body.slug,
        body.closed_ts,
        deps.now(),
    )?;
    ok(viewed(todo, viewer.as_deref()))
}

/// Remove a todo's link to a host ticket.
#[utoipa::path(
    post,
    path = "/todos/{id}/unlink",
    tag = "todos",
    params(("id" = String, Path, min_length = 1), Viewer),
    request_body(content = schema::UnlinkBody),
    responses(
        (status = 200, description = "The todo without the link", body = schema::Todo),
        (status = 400, description = "The body does not fit, or the Vigie-Caller header is missing or wrong", body = crate::Problem),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem),
        (status = 404, description = "No such todo", body = crate::Problem),
        (status = 409, description = "Refused, in the CLI's own words: the todo is not linked to that ticket", body = crate::Problem)
    )
)]
async fn todo_unlink(
    State(deps): State<Shared>,
    _caller: Caller,
    Query(Viewer { viewer }): Query<Viewer>,
    Path(TodoId { id }): Path<TodoId>,
    Json(body): Json<schema::UnlinkBody>,
) -> ApiResult {
    let db = deps.db();
    let found = todo_of(&db, &id, deps.now())?;
    let todo = unlink_todo(&db, &found.id, &body.workspace, &body.slug, deps.now())?;
    ok(viewed(todo, viewer.as_deref()))
}

/// `GET /v1/links`' query.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct LinksQuery {
    /// `1` keeps the links whose ticket is not closed
    #[param(nullable = false)]
    open: Option<String>,
}

/// Every link of a todo to a host ticket, oldest first: what the integrator's link reconcile pass reads.
#[utoipa::path(
    get,
    path = "/links",
    tag = "todos",
    params(LinksQuery),
    responses(
        (status = 200, description = "Every link, oldest first; `open=1` keeps those whose ticket is not closed", body = schema::Links),
        (status = 401, description = "Missing or wrong bearer token", body = crate::Problem)
    )
)]
async fn links(
    State(deps): State<Shared>,
    Query(LinksQuery { open }): Query<LinksQuery>,
) -> ApiResult {
    let open = matches!(open.as_deref(), Some("1" | "true"));
    ok(list_links(&deps.db(), open)?)
}
