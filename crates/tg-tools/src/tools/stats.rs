//! Channel, supergroup and post statistics: `get_channel_stats` and `get_message_stats`.

use serde_json::{Map, Number, Value, json};
use tg_client::{Entity, ResolveError};
use tg_core::errors::{CodePrefix, ErrorCategory, Failure, format_error};
use tg_core::format::person_name;
use tg_core::policy::PolicyAction;
use tg_core::sanitize::{sanitize_name, sanitize_user_content};
use tg_core::time::{DateTime, isoformat_utc};
use tg_core::{json as jsonfmt, strconv};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::runtime::{Identifiable, RemoteCall};
use tl_api::{Entities, enums, functions, types};

use crate::app::{
    App, Target, account_arg, core_entity, failure_of, resolve_entity, validate_target,
    with_account,
};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_channel_stats", get_channel_stats)?;
    reg.register("get_message_stats", get_message_stats)?;
    Ok(())
}

/// Graphs `get_channel_stats` returns when the caller does not choose.
const DEFAULT_STATS_GRAPHS: [&str; 6] = [
    "growth",
    "followers",
    "members",
    "mute",
    "interactions",
    "messages",
];

/// The graph names of `stats.broadcastStats`, in field order.
const CHANNEL_GRAPHS: [&str; 12] = [
    "growth",
    "followers",
    "mute",
    "top_hours",
    "interactions",
    "iv_interactions",
    "views_by_source",
    "new_followers_by_source",
    "languages",
    "reactions_by_emotion",
    "story_interactions",
    "story_reactions_by_emotion",
];

/// The graph names of `stats.megagroupStats`, in field order.
const SUPERGROUP_GRAPHS: [&str; 8] = [
    "growth",
    "members",
    "new_members_by_source",
    "languages",
    "messages",
    "actions",
    "top_hours",
    "weekdays",
];

/// x values at or above this are Unix time in milliseconds.
const MS_TIMESTAMP_FLOOR: f64 = 1e11;

/// Telegram's limit for message ids.
const MAX_MESSAGE_ID: i64 = i32::MAX as i64;

/// The error reply for a failure, coded in the chat category.
fn chat_error(tool: &str, failure: &Failure) -> String {
    format_error(
        tool,
        failure,
        CodePrefix::Category(ErrorCategory::Chat),
        None,
        |_, _| String::new(),
    )
    .text
}

fn rpc_failure(e: tg_client::Error) -> Failure {
    failure_of(&ResolveError::Rpc(e))
}

/// Sends statistics requests to the chat's statistics DC: a DC other than
/// the account's own is used for the whole call, and `STATS_MIGRATE_X` from the own DC moves
/// the call there.
struct StatsConnection<'a> {
    acc: &'a Account,
    dc: Option<i32>,
}

impl<'a> StatsConnection<'a> {
    async fn open(acc: &'a Account, stats_dc: Option<i32>) -> Self {
        let home = acc.client.home_dc().await;
        let dc = stats_dc.filter(|&dc| dc != 0 && Some(dc) != home);
        Self { acc, dc }
    }

    async fn send<R>(&mut self, req: &R) -> Result<R::Return, tg_client::Error>
    where
        R: RemoteCall + Identifiable,
        R::Return: Entities,
    {
        if let Some(dc) = self.dc {
            return self.acc.client.invoke_in_dc(dc, req).await;
        }
        match self.acc.client.invoke(req).await {
            Err(tg_client::Error::Rpc(e)) if e.class_name == "StatsMigrateError" => {
                let Some(dc) = e.migrate_dc() else {
                    return Err(tg_client::Error::Rpc(e));
                };
                self.dc = Some(dc);
                self.acc.client.invoke_in_dc(dc, req).await
            }
            other => other,
        }
    }
}

/// A double as JSON: whole numbers become ints, NaN/inf become null.
fn number_f64(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    if value.fract() == 0.0 && value.abs() < 9.2e18 {
        return json!(value as i64);
    }
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// [`number_f64`] applied to a decoded JSON value: only floats change.
fn number_value(value: &Value) -> Value {
    match value {
        Value::Number(n) if n.is_f64() => n.as_f64().map_or(Value::Null, number_f64),
        other => other.clone(),
    }
}

/// `{current, previous}` of an absolute value.
fn abs_value(value: &enums::StatsAbsValueAndPrev) -> Value {
    match value {
        enums::StatsAbsValueAndPrev::StatsAbsValueAndPrev(v) => json!({
            "current": number_f64(v.current),
            "previous": number_f64(v.previous),
        }),
        _ => Value::Null,
    }
}

/// `{part, total, percent}` of a ratio, the percentage rounded to two decimals (`null` when
/// the total is 0).
fn percent_value(value: &enums::StatsPercentValue) -> Value {
    let enums::StatsPercentValue::StatsPercentValue(v) = value else {
        return Value::Null;
    };
    let part = number_f64(v.part);
    let total = number_f64(v.total);
    let percent = if !part.is_null() && v.total.is_finite() && v.total != 0.0 {
        let raw = 100.0 * v.part / v.total;
        strconv::format_fixed(raw, 2)
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map_or(Value::Null, Value::Number)
    } else {
        Value::Null
    };
    json!({"part": part, "total": total, "percent": percent})
}

/// A millisecond timestamp as ISO 8601 UTC, with microseconds when they are not zero.
fn ms_isoformat(v: &Number) -> String {
    if let Some(ms) = v.as_i64() {
        let unix = ms.div_euclid(1000);
        let micros = u32::try_from(ms.rem_euclid(1000) * 1000).unwrap_or(0);
        return DateTime::utc(unix, micros).isoformat();
    }
    let secs = v.as_f64().unwrap_or(0.0) / 1000.0;
    let whole = secs.floor();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (mut unix, mut micros) = (
        whole as i64,
        ((secs - whole) * 1e6).round_ties_even() as u32,
    );
    if micros >= 1_000_000 {
        unix += 1;
        micros -= 1_000_000;
    }
    DateTime::utc(unix, micros).isoformat()
}

/// The x axis of a graph: ISO dates when every value is a millisecond timestamp, else the
/// numbers as they are.
fn format_x(values: &[Value]) -> Vec<Value> {
    let timestamps = values.iter().all(|v| match v {
        Value::Number(n) => n.as_f64().is_some_and(|f| f >= MS_TIMESTAMP_FLOOR),
        _ => false,
    });
    if !timestamps {
        return values.iter().map(number_value).collect();
    }
    values
        .iter()
        .map(|v| match v {
            Value::Number(n) => json!(ms_isoformat(n)),
            other => other.clone(),
        })
        .collect()
}

/// A decoded JSON value as display text (`None`, `True`, `False` for null and booleans).
fn plain_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => strconv::float_repr(f),
            _ => n.to_string(),
        },
        other => tg_mcp::reprfmt::repr(other),
    }
}

/// Whether a decoded JSON value is non-empty: null, `false`, 0, `""`, `[]` and `{}` are not.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The object under `name`, `None` when missing or empty; `Err` for a non-empty value that
/// is not an object.
fn dict_or_empty<'v>(
    data: &'v Map<String, Value>,
    name: &str,
) -> Result<Option<&'v Map<String, Value>>, ()> {
    match data.get(name) {
        Some(Value::Object(o)) => Ok(Some(o)),
        Some(v) if truthy(v) => Err(()),
        _ => Ok(None),
    }
}

/// Looks up a column key in a decoded object: only strings can match; an array or object key
/// is malformed (`Err`).
fn dict_get<'v>(
    dict: Option<&'v Map<String, Value>>,
    key: &Value,
) -> Result<Option<&'v Value>, ()> {
    match key {
        Value::Array(_) | Value::Object(_) => Err(()),
        Value::String(k) => Ok(dict.and_then(|d| d.get(k))),
        _ => Ok(None),
    }
}

/// Decodes the JSON of a graph into `{type, x, series, ...}`; `Err` for malformed data.
fn decode_graph(raw: &str) -> Result<Map<String, Value>, ()> {
    let data: Value = serde_json::from_str(raw).map_err(|_| ())?;
    let Value::Object(data) = data else {
        return Err(());
    };
    let kinds = dict_or_empty(&data, "types");
    let names = dict_or_empty(&data, "names");
    let mut kind = Value::Null;
    let mut x = Vec::new();
    let mut series = Vec::new();
    let columns: &[Value] = match data.get("columns") {
        Some(Value::Array(c)) => c,
        // Any other non-empty value has no column lists in it: malformed.
        Some(v) if truthy(v) => return Err(()),
        _ => &[],
    };
    for column in columns {
        let Value::Array(column) = column else {
            return Err(());
        };
        let Some((key, values)) = column.split_first() else {
            continue;
        };
        if key.as_str() == Some("x") {
            x = format_x(values);
            continue;
        }
        let key_kind = dict_get(kinds?, key)?;
        if key_kind.and_then(Value::as_str) == Some("x") {
            x = format_x(values);
            continue;
        }
        if !truthy(&kind) {
            kind = key_kind.cloned().unwrap_or(Value::Null);
        }
        let names = names?;
        let name = dict_get(names, key)?.unwrap_or(key);
        series.push(json!({
            "name": sanitize_name(&plain_str(name)),
            "values": values.iter().map(number_value).collect::<Vec<_>>(),
        }));
    }
    let mut result = Map::new();
    result.insert("type".into(), kind);
    result.insert("x".into(), Value::Array(x));
    result.insert("series".into(), Value::Array(series));
    for flag in ["percentage", "stacked", "y_scaled"] {
        if data.get(flag).is_some_and(truthy) {
            result.insert(flag.into(), json!(true));
        }
    }
    Ok(result)
}

/// Loads a graph (fetching an async one first): the decoded graph or `{"error": ...}`; `Err` is a
/// flood wait, which fails the whole call.
async fn graph(
    conn: &mut StatsConnection<'_>,
    graph: &enums::StatsGraph,
    tool: &str,
) -> Result<Value, Failure> {
    let loaded;
    let mut graph = graph;
    if let enums::StatsGraph::Async(a) = graph {
        let req = functions::stats::LoadAsyncGraph {
            token: a.token.clone(),
            x: None,
        };
        match conn.send(&req).await {
            Ok(g) => {
                loaded = g;
                graph = &loaded;
            }
            Err(e) => {
                let failure = rpc_failure(e);
                if matches!(failure, Failure::FloodWait { .. }) {
                    return Err(failure);
                }
                return Ok(json!({"error": chat_error(tool, &failure)}));
            }
        }
    }
    Ok(match graph {
        enums::StatsGraph::Error(e) => {
            json!({"error": sanitize_user_content(Some(&e.error), 200, false)})
        }
        enums::StatsGraph::StatsGraph(g) => {
            let enums::DataJSON::DataJSON(data) = &g.json else {
                return Ok(json!({"error": chat_error(tool, &Failure::Other)}));
            };
            match decode_graph(&data.data) {
                Ok(decoded) => Value::Object(decoded),
                Err(()) => json!({"error": chat_error(tool, &Failure::Other)}),
            }
        }
        _ => json!({"error": "Telegram did not return this graph."}),
    })
}

/// Loads the named graphs that the statistics contain, in the order of `names`.
async fn load_graphs(
    conn: &mut StatsConnection<'_>,
    graphs: &[(&str, &enums::StatsGraph)],
    names: &[String],
    tool: &str,
) -> Result<Map<String, Value>, Failure> {
    let mut out = Map::new();
    for name in names {
        let Some((_, g)) = graphs.iter().find(|(n, _)| n == name) else {
            continue;
        };
        out.insert(name.clone(), graph(conn, g, tool).await?);
    }
    Ok(out)
}

/// The reply when the account may not view the chat's statistics.
fn stats_access_error(target: &Target) -> String {
    format!(
        "Error: this account cannot view statistics for {target}. Statistics need an admin \
         with access to them, and Telegram offers them only for large enough channels and \
         supergroups."
    )
}

/// The statistics request for the chat.
enum StatsRequest {
    Broadcast(functions::stats::GetBroadcastStats),
    Megagroup(functions::stats::GetMegagroupStats),
    Message(functions::stats::GetMessageStats),
}

/// What [`prepare`] gives back.
enum Prepared {
    /// The reply to return instead.
    Reply(String),
    /// The chat's marked id, the request and the statistics DC.
    Ready(i64, StatsRequest, Option<i32>),
}

/// Resolves the chat, checks policy, chat kind, graph names and `can_view_stats`, and builds
/// the statistics request.
async fn prepare(
    app: &App,
    acc: &Account,
    target: &Target,
    message_id: Option<i32>,
    graphs: Option<&[String]>,
    tool: &str,
) -> Result<Prepared, Failure> {
    let entity = resolve_entity(acc, target)
        .await
        .map_err(|e| failure_of(&e))?;
    let core = core_entity(&entity);
    if app.policy.has_chat_policy()
        && !app
            .policy
            .is_allowed(Some(target.ident()), Some(&core), PolicyAction::Read)
    {
        let message = app
            .policy
            .check_access(Some(target.ident()), Some(&core), PolicyAction::Read)
            .unwrap_or_default();
        let reply = format_error(
            tool,
            &Failure::AccessDenied {
                public_message: Some(message.clone()),
            },
            CodePrefix::Category(ErrorCategory::Privacy),
            Some(&message),
            |_, _| String::new(),
        );
        return Ok(Prepared::Reply(reply.text));
    }
    let channel = match &entity {
        Entity::Chat(enums::Chat::Channel(c)) => Some(c),
        _ => None,
    };
    let supported = channel.is_some_and(|c| {
        if message_id.is_some() {
            c.broadcast
        } else {
            c.broadcast || c.megagroup
        }
    });
    let Some(channel) = channel.filter(|_| supported) else {
        return Ok(Prepared::Reply(if message_id.is_some() {
            "Error: message statistics are only available for channel posts.".to_owned()
        } else {
            "Error: statistics are only available for channels and supergroups.".to_owned()
        }));
    };
    if let Some(graphs) = graphs {
        let (known, kind): (&[&str], &str) = if channel.broadcast {
            (&CHANNEL_GRAPHS, "channels")
        } else {
            (&SUPERGROUP_GRAPHS, "supergroups")
        };
        let unknown: Vec<&str> = graphs
            .iter()
            .map(String::as_str)
            .filter(|g| !known.contains(g))
            .collect();
        if !unknown.is_empty() {
            return Ok(Prepared::Reply(format!(
                "Error: no graph(s) {} for {kind}. Available: {}.",
                unknown.join(", "),
                known.join(", ")
            )));
        }
    }
    let input = entity.input_peer().ok_or(Failure::Other)?;
    let Some(input_channel) = tg_client::entity::input_channel_of(&input) else {
        return Err(Failure::Other);
    };
    let req = functions::channels::GetFullChannel {
        channel: input_channel.clone(),
    };
    let full = acc.client.invoke(&req).await.map_err(rpc_failure)?;
    let enums::messages::ChatFull::ChatFull(full) = full else {
        return Err(Failure::Other);
    };
    let (can_view_stats, stats_dc) = match &full.full_chat {
        enums::ChatFull::ChannelFull(f) => (f.can_view_stats, f.stats_dc),
        _ => (false, None),
    };
    if !can_view_stats {
        return Ok(Prepared::Reply(stats_access_error(target)));
    }
    let request = if let Some(msg_id) = message_id {
        StatsRequest::Message(functions::stats::GetMessageStats {
            dark: false,
            channel: input_channel,
            msg_id,
        })
    } else if channel.broadcast {
        StatsRequest::Broadcast(functions::stats::GetBroadcastStats {
            dark: false,
            channel: input_channel,
        })
    } else {
        StatsRequest::Megagroup(functions::stats::GetMegagroupStats {
            dark: false,
            channel: input_channel,
        })
    };
    Ok(Prepared::Ready(core.marked_id(), request, stats_dc))
}

/// A failed statistics request: `CHAT_ADMIN_REQUIRED` becomes the access error.
fn primary_error(e: tg_client::Error, target: &Target) -> Result<String, Failure> {
    match e {
        tg_client::Error::Rpc(r) if r.message == "CHAT_ADMIN_REQUIRED" => {
            Ok(stats_access_error(target))
        }
        other => Err(rpc_failure(other)),
    }
}

fn period(p: &enums::StatsDateRangeDays) -> Value {
    let date = |d: i32| {
        if d == 0 {
            Value::Null
        } else {
            json!(isoformat_utc(i64::from(d)))
        }
    };
    match p {
        enums::StatsDateRangeDays::StatsDateRangeDays(p) => {
            json!({"min_date": date(p.min_date), "max_date": date(p.max_date)})
        }
        _ => json!({"min_date": null, "max_date": null}),
    }
}

/// `{<id_field>: id, views, forwards, reactions}` of a recent post or story.
fn counters(id_field: &str, id: i32, views: i32, forwards: i32, reactions: i32) -> Value {
    let mut m = Map::new();
    m.insert(id_field.into(), json!(id));
    m.insert("views".into(), json!(views));
    m.insert("forwards".into(), json!(forwards));
    m.insert("reactions".into(), json!(reactions));
    Value::Object(m)
}

/// Adds the recent posts and stories of channel statistics to `out`.
fn channel_details(s: &types::stats::BroadcastStats, out: &mut Map<String, Value>) {
    let mut posts = Vec::new();
    let mut stories = Vec::new();
    for c in &s.recent_posts_interactions {
        match c {
            enums::PostInteractionCounters::Message(m) => posts.push(counters(
                "message_id",
                m.msg_id,
                m.views,
                m.forwards,
                m.reactions,
            )),
            enums::PostInteractionCounters::Story(m) => stories.push(counters(
                "story_id",
                m.story_id,
                m.views,
                m.forwards,
                m.reactions,
            )),
            _ => {}
        }
    }
    out.insert("recent_posts".into(), Value::Array(posts));
    out.insert("recent_stories".into(), Value::Array(stories));
}

/// A user's sanitized full name, else the username, else `null`.
fn display_name(user: &enums::User) -> Value {
    let enums::User::User(u) = user else {
        return Value::Null;
    };
    let name = person_name(u.first_name.as_deref(), u.last_name.as_deref(), u.deleted);
    let name = if name.is_empty() {
        u.username.clone().unwrap_or_default()
    } else {
        name
    };
    if name.is_empty() {
        Value::Null
    } else {
        json!(sanitize_name(&name))
    }
}

/// Adds the top posters, admins and inviters of supergroup statistics to `out`.
fn supergroup_details(s: &types::stats::MegagroupStats, out: &mut Map<String, Value>) {
    let user_id = |u: &enums::User| match u {
        enums::User::User(u) => Some(u.id),
        enums::User::Empty(u) => Some(u.id),
        _ => None,
    };
    let name = |id: i64| {
        s.users
            .iter()
            .rev()
            .find(|u| user_id(u) == Some(id))
            .map_or(Value::Null, display_name)
    };
    let posters: Vec<Value> = s
        .top_posters
        .iter()
        .filter_map(|p| match p {
            enums::StatsGroupTopPoster::StatsGroupTopPoster(p) => Some(json!({
                "user_id": p.user_id,
                "name": name(p.user_id),
                "messages": p.messages,
                "avg_chars": p.avg_chars,
            })),
            _ => None,
        })
        .collect();
    let admins: Vec<Value> = s
        .top_admins
        .iter()
        .filter_map(|a| match a {
            enums::StatsGroupTopAdmin::StatsGroupTopAdmin(a) => Some(json!({
                "user_id": a.user_id,
                "name": name(a.user_id),
                "deleted": a.deleted,
                "kicked": a.kicked,
                "banned": a.banned,
            })),
            _ => None,
        })
        .collect();
    let inviters: Vec<Value> = s
        .top_inviters
        .iter()
        .filter_map(|i| match i {
            enums::StatsGroupTopInviter::StatsGroupTopInviter(i) => Some(json!({
                "user_id": i.user_id,
                "name": name(i.user_id),
                "invitations": i.invitations,
            })),
            _ => None,
        })
        .collect();
    out.insert("top_posters".into(), Value::Array(posters));
    out.insert("top_admins".into(), Value::Array(admins));
    out.insert("top_inviters".into(), Value::Array(inviters));
}

/// The graphs of channel statistics, in field order.
fn broadcast_graphs(s: &types::stats::BroadcastStats) -> [(&'static str, &enums::StatsGraph); 12] {
    [
        ("growth", &s.growth_graph),
        ("followers", &s.followers_graph),
        ("mute", &s.mute_graph),
        ("top_hours", &s.top_hours_graph),
        ("interactions", &s.interactions_graph),
        ("iv_interactions", &s.iv_interactions_graph),
        ("views_by_source", &s.views_by_source_graph),
        ("new_followers_by_source", &s.new_followers_by_source_graph),
        ("languages", &s.languages_graph),
        ("reactions_by_emotion", &s.reactions_by_emotion_graph),
        ("story_interactions", &s.story_interactions_graph),
        (
            "story_reactions_by_emotion",
            &s.story_reactions_by_emotion_graph,
        ),
    ]
}

/// The graphs of supergroup statistics, in field order.
fn megagroup_graphs(s: &types::stats::MegagroupStats) -> [(&'static str, &enums::StatsGraph); 8] {
    [
        ("growth", &s.growth_graph),
        ("members", &s.members_graph),
        ("new_members_by_source", &s.new_members_by_source_graph),
        ("languages", &s.languages_graph),
        ("messages", &s.messages_graph),
        ("actions", &s.actions_graph),
        ("top_hours", &s.top_hours_graph),
        ("weekdays", &s.weekdays_graph),
    ]
}

/// The graphs to load: the default set among `available` when none were asked for, else the
/// requested names without duplicates.
fn wanted_graphs(available: &[&str], graphs: Option<&[String]>) -> Vec<String> {
    match graphs {
        None => available
            .iter()
            .filter(|g| DEFAULT_STATS_GRAPHS.contains(g))
            .map(|g| (*g).to_owned())
            .collect(),
        Some(graphs) => {
            let mut out: Vec<String> = Vec::new();
            for g in graphs {
                if !out.contains(g) {
                    out.push(g.clone());
                }
            }
            out
        }
    }
}

/// The JSON of `get_channel_stats` once the statistics are loaded.
async fn channel_stats_result(
    conn: &mut StatsConnection<'_>,
    chat_id: i64,
    request: StatsRequest,
    graphs: Option<&[String]>,
    target: &Target,
) -> Result<String, Failure> {
    const TOOL: &str = "get_channel_stats";
    let mut result = Map::new();
    result.insert("chat_id".into(), json!(chat_id));
    match request {
        StatsRequest::Broadcast(req) => {
            let stats = match conn.send(&req).await {
                Ok(enums::stats::BroadcastStats::BroadcastStats(s)) => s,
                Ok(_) => return Err(Failure::Other),
                Err(e) => return primary_error(e, target),
            };
            let all = broadcast_graphs(&stats);
            let available: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
            let wanted = wanted_graphs(&available, graphs);
            result.insert("type".into(), json!("channel"));
            result.insert("period".into(), period(&stats.period));
            let mut values = Map::new();
            for (name, v) in [
                ("followers", &stats.followers),
                ("views_per_post", &stats.views_per_post),
                ("shares_per_post", &stats.shares_per_post),
                ("reactions_per_post", &stats.reactions_per_post),
                ("views_per_story", &stats.views_per_story),
                ("shares_per_story", &stats.shares_per_story),
                ("reactions_per_story", &stats.reactions_per_story),
            ] {
                values.insert(name.into(), abs_value(v));
            }
            result.insert("values".into(), Value::Object(values));
            result.insert(
                "enabled_notifications".into(),
                percent_value(&stats.enabled_notifications),
            );
            let loaded = load_graphs(conn, &all, &wanted, TOOL).await?;
            result.insert("graphs".into(), Value::Object(loaded));
            result.insert("available_graphs".into(), json!(available));
            channel_details(&stats, &mut result);
        }
        StatsRequest::Megagroup(req) => {
            let stats = match conn.send(&req).await {
                Ok(enums::stats::MegagroupStats::MegagroupStats(s)) => s,
                Ok(_) => return Err(Failure::Other),
                Err(e) => return primary_error(e, target),
            };
            let all = megagroup_graphs(&stats);
            let available: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
            let wanted = wanted_graphs(&available, graphs);
            result.insert("type".into(), json!("supergroup"));
            result.insert("period".into(), period(&stats.period));
            let mut values = Map::new();
            for (name, v) in [
                ("members", &stats.members),
                ("messages", &stats.messages),
                ("viewers", &stats.viewers),
                ("posters", &stats.posters),
            ] {
                values.insert(name.into(), abs_value(v));
            }
            result.insert("values".into(), Value::Object(values));
            let loaded = load_graphs(conn, &all, &wanted, TOOL).await?;
            result.insert("graphs".into(), Value::Object(loaded));
            result.insert("available_graphs".into(), json!(available));
            supergroup_details(&stats, &mut result);
        }
        StatsRequest::Message(_) => return Err(Failure::Other),
    }
    Ok(jsonfmt::dumps_value(&Value::Object(result)))
}

async fn get_channel_stats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_channel_stats";
    let app = ctx.state();
    let raw = args.raw("chat_id").cloned().unwrap_or(Value::Null);
    let graphs: Option<Vec<String>> = args.get("graphs")?;
    let (raw, graphs) = (&raw, graphs.as_deref());
    with_account(app, account_arg(&args), true, |acc| async move {
        let target = match validate_target(
            app,
            Some(&acc),
            TOOL,
            "chat_id",
            raw,
            PolicyAction::Read,
        )
        .await
        {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let run = async {
            let (chat_id, request, stats_dc) =
                match prepare(app, &acc, &target, None, graphs, TOOL).await? {
                    Prepared::Reply(text) => return Ok(text),
                    Prepared::Ready(id, req, dc) => (id, req, dc),
                };
            let mut conn = StatsConnection::open(&acc, stats_dc).await;
            channel_stats_result(&mut conn, chat_id, request, graphs, &target).await
        };
        Ok(run.await.unwrap_or_else(|f| chat_error(TOOL, &f)))
    })
    .await
}

async fn get_message_stats(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
    const TOOL: &str = "get_message_stats";
    let app = ctx.state();
    let raw = args.raw("chat_id").cloned().unwrap_or(Value::Null);
    let message_id = args.raw("message_id").and_then(Value::as_i64);
    let raw = &raw;
    with_account(app, account_arg(&args), true, |acc| async move {
        let target = match validate_target(
            app,
            Some(&acc),
            TOOL,
            "chat_id",
            raw,
            PolicyAction::Read,
        )
        .await
        {
            Ok(t) => t,
            Err(reply) => return Ok(reply),
        };
        let Some(message_id) = message_id
            .filter(|&m| 0 < m && m <= MAX_MESSAGE_ID)
            .and_then(|m| i32::try_from(m).ok())
        else {
            return Ok("Error: message_id must be a positive integer.".to_owned());
        };
        let run = async {
            let (chat_id, request, stats_dc) =
                match prepare(app, &acc, &target, Some(message_id), None, TOOL).await? {
                    Prepared::Reply(text) => return Ok(text),
                    Prepared::Ready(id, req, dc) => (id, req, dc),
                };
            let StatsRequest::Message(req) = request else {
                return Err(Failure::Other);
            };
            let mut conn = StatsConnection::open(&acc, stats_dc).await;
            let stats = match conn.send(&req).await {
                Ok(enums::stats::MessageStats::MessageStats(s)) => s,
                Ok(_) => return Err(Failure::Other),
                Err(e) => return primary_error(e, &target),
            };
            let all = [
                ("views", &stats.views_graph),
                ("reactions_by_emotion", &stats.reactions_by_emotion_graph),
            ];
            let names = ["views".to_owned(), "reactions_by_emotion".to_owned()];
            let graphs = load_graphs(&mut conn, &all, &names, TOOL).await?;
            let result = json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "graphs": Value::Object(graphs),
            });
            Ok(jsonfmt::dumps_value(&result))
        };
        Ok(run.await.unwrap_or_else(|f| chat_error(TOOL, &f)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(number_f64(3.0), json!(3));
        assert_eq!(number_f64(2.5), json!(2.5));
        assert_eq!(number_f64(f64::NAN), Value::Null);
        let p = types::StatsPercentValue {
            part: 1.0,
            total: 3.0,
        };
        assert_eq!(
            jsonfmt::dumps_value(&percent_value(
                &enums::StatsPercentValue::StatsPercentValue(Box::new(p))
            )),
            r#"{"part": 1, "total": 3, "percent": 33.33}"#
        );
        let p = types::StatsPercentValue {
            part: 1.0,
            total: 0.0,
        };
        assert_eq!(
            jsonfmt::dumps_value(&percent_value(
                &enums::StatsPercentValue::StatsPercentValue(Box::new(p))
            )),
            r#"{"part": 1, "total": 0, "percent": null}"#
        );
    }

    #[test]
    fn graphs() {
        let raw = r#"{"columns": [["x", 1700000000000, 1700086400500], ["y0", 1.0, 2.5], ["y1", 3, 4]],
            "types": {"x": "x", "y0": "line", "y1": "bar"}, "names": {"y0": "Joined\n"}, "stacked": 1}"#;
        assert_eq!(
            jsonfmt::dumps_value(&Value::Object(decode_graph(raw).unwrap())),
            r#"{"type": "line", "x": ["2023-11-14T22:13:20+00:00", "2023-11-15T22:13:20.500000+00:00"], "series": [{"name": "Joined", "values": [1, 2.5]}, {"name": "y1", "values": [3, 4]}], "stacked": true}"#
        );
        let raw = r#"{"columns": [["x", 1, 2], []]}"#;
        assert_eq!(
            jsonfmt::dumps_value(&Value::Object(decode_graph(raw).unwrap())),
            r#"{"type": null, "x": [1, 2], "series": []}"#
        );
        assert!(decode_graph(r#"{"columns": [1]}"#).is_err());
        assert!(decode_graph("[]").is_err());
        assert!(decode_graph("nope").is_err());
    }

    #[test]
    fn wanted() {
        let available = ["growth", "followers", "top_hours"];
        assert_eq!(wanted_graphs(&available, None), vec!["growth", "followers"]);
        let asked = vec!["mute".to_owned(), "growth".to_owned(), "mute".to_owned()];
        assert_eq!(
            wanted_graphs(&available, Some(&asked)),
            vec!["mute", "growth"]
        );
    }
}
