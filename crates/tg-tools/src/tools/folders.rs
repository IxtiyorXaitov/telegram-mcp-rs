//! Chat folder tools: list, create, edit, reorder and delete folders, and shared chatlists.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use serde_json::{Map, Value};
use tg_client::{Entity, PeerRef, ResolveError};
use tg_core::aliases::apply_alias;
use tg_core::errors::{CodePrefix, ErrorCategory};
use tg_core::policy::{ChatIdent, PolicyAction};
use tg_core::sanitize::{sanitize_name, sanitize_name_with};
use tg_mcp::{Args, RegistryError, ToolContext, ToolError, ToolRegistry};
use tl_api::runtime::TlReflect as _;
use tl_api::{enums, functions, types};

use super::groups::{Fail, check_arg, fail_reply, raw};
use crate::app::{App, Target, account_arg, core_entity, entity_type, with_account};
use crate::runtime::Account;

/// Registers the tools of this module.
///
/// # Errors
/// A duplicate registration.
pub fn register(reg: &mut ToolRegistry<App>) -> Result<(), RegistryError> {
    reg.register("get_folder_limits", get_folder_limits)?;
    reg.register("get_folder_snapshot", get_folder_snapshot)?;
    reg.register("update_folder", update_folder)?;
    reg.register("list_folders", list_folders)?;
    reg.register("get_folder", get_folder)?;
    reg.register("get_chatlist_invite", get_chatlist_invite)?;
    reg.register("create_folder", create_folder)?;
    reg.register("add_chat_to_folder", add_chat_to_folder)?;
    reg.register("remove_chat_from_folder", remove_chat_from_folder)?;
    reg.register("delete_folder", delete_folder)?;
    reg.register("reorder_folders", reorder_folders)?;
    reg.register("export_folder_invite", export_folder_invite)?;
    reg.register("join_folder_invite", join_folder_invite)?;
    reg.register("leave_shared_folder", leave_shared_folder)?;
    Ok(())
}

const FOLDER: CodePrefix = CodePrefix::Category(ErrorCategory::Folder);

/// The logged error reply of a folder tool, with the folder code prefix.
fn reply(tool: &str, f: &Fail) -> String {
    fail_reply(tool, f, FOLDER, None)
}

macro_rules! tool {
    ($name:ident, $body:ident, $readonly:expr) => {
        async fn $name(ctx: ToolContext<App>, args: Args) -> Result<String, ToolError> {
            let app = ctx.state();
            let args = &args;
            with_account(app, account_arg(args), $readonly, |acc| async move {
                $body(app, &acc, args).await
            })
            .await
        }
    };
}

/// A folder tool failure: a validation message or any other failure.
enum FolderErr {
    Validation(String),
    Fail(Fail),
}

impl<T: Into<Fail>> From<T> for FolderErr {
    fn from(e: T) -> Self {
        Self::Fail(e.into())
    }
}

fn invalid<T>(message: &str) -> Result<T, FolderErr> {
    Err(FolderErr::Validation(message.to_owned()))
}

const INCLUSION_FLAGS: [&str; 5] = ["contacts", "non_contacts", "groups", "broadcasts", "bots"];
const RULE_FLAGS: [&str; 8] = [
    "contacts",
    "non_contacts",
    "groups",
    "broadcasts",
    "bots",
    "exclude_muted",
    "exclude_read",
    "exclude_archived",
];
const FOLDER_FLAGS: [&str; 9] = [
    "contacts",
    "non_contacts",
    "groups",
    "broadcasts",
    "bots",
    "exclude_muted",
    "exclude_read",
    "exclude_archived",
    "title_noanimate",
];
/// The peer list fields, in the order they are applied and reported.
const PEER_FIELDS: [&str; 3] = ["include_chat_ids", "pinned_chat_ids", "exclude_chat_ids"];
const TITLE_LIMIT_UTF16: usize = 12;

// ---------------------------------------------------------------------------------------------
// Peers.
// ---------------------------------------------------------------------------------------------

/// The marked id of an input peer; `None` for `InputPeerSelf` and empty peers.
fn input_peer_id(p: &enums::InputPeer) -> Option<i64> {
    match p {
        enums::InputPeer::User(u) => Some(u.user_id),
        enums::InputPeer::UserFromMessage(u) => Some(u.user_id),
        enums::InputPeer::Chat(c) => Some(-c.chat_id),
        enums::InputPeer::Channel(c) => Some(-1_000_000_000_000 - c.channel_id),
        enums::InputPeer::ChannelFromMessage(c) => Some(-1_000_000_000_000 - c.channel_id),
        _ => None,
    }
}

fn peer_id_or_fail(p: &enums::InputPeer) -> Result<i64, Fail> {
    input_peer_id(p).ok_or(Fail::Other)
}

/// The marked id of a peer (0 for an unknown kind).
fn peer_id(p: &enums::Peer) -> i64 {
    match p {
        enums::Peer::User(u) => u.user_id,
        enums::Peer::Chat(c) => -c.chat_id,
        enums::Peer::Channel(c) => -1_000_000_000_000 - c.channel_id,
        _ => 0,
    }
}

/// The marked id of a folder peer; Saved Messages maps to the account's own id.
fn stable_peer_id(p: &enums::InputPeer, self_id: Option<i64>) -> Result<i64, FolderErr> {
    if matches!(p, enums::InputPeer::InputPeerSelf) {
        return self_id.map_or_else(
            || invalid("Error: Cannot resolve Saved Messages identity for a complete snapshot."),
            Ok,
        );
    }
    Ok(peer_id_or_fail(p)?)
}

/// Resolves a target to an input peer: the lookup, a dialog warm-up on a cold cache, and the
/// marked-id fallback for a bare positive id.
async fn resolve_input(acc: &Account, target: &Target) -> Result<enums::InputPeer, Fail> {
    let c = &acc.client;
    let first = match c.get_input_entity(target.peer_ref()).await {
        Err(ResolveError::NotFound(_)) => {
            if let Ok(mut it) = c.iter_dialogs(tg_client::DialogParams::default()).await {
                while let Ok(Some(_)) = it.next().await {}
            }
            c.get_input_entity(target.peer_ref()).await
        }
        other => other,
    };
    let err = match first {
        Ok(p) => return Ok(p),
        Err(e @ ResolveError::Rpc(_)) => return Err(e.into()),
        Err(e) => e,
    };
    if let Target::Id(id) = target
        && *id > 0
    {
        for m in [-1_000_000_000_000 - id, -id] {
            if let Ok(p) = c.get_input_entity(PeerRef::Id(m)).await {
                return Ok(p);
            }
        }
    }
    Err(err.into())
}

/// The entity of an input peer, warming up the dialogs once on a cold cache.
async fn resolve_peer(acc: &Account, peer: &enums::InputPeer) -> Result<Entity, Fail> {
    let c = &acc.client;
    match c.entity_of_input(peer).await {
        Err(ResolveError::NotFound(_)) => {
            if let Ok(mut it) = c.iter_dialogs(tg_client::DialogParams::default()).await {
                while let Ok(Some(_)) = it.next().await {}
            }
            Ok(c.entity_of_input(peer).await?)
        }
        other => Ok(other?),
    }
}

// ---------------------------------------------------------------------------------------------
// Limits.
// ---------------------------------------------------------------------------------------------

/// A positive whole number from the app config, else `null`.
fn positive_number(v: &enums::JSONValue) -> Value {
    let enums::JSONValue::JsonNumber(n) = v else {
        return Value::Null;
    };
    let f = n.value;
    if !f.is_finite() || f <= 0.0 || f.fract() != 0.0 {
        return Value::Null;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let int = f as u64;
    Value::from(int)
}

/// The folder limits from the app config, for the account's premium status.
async fn read_folder_limits(acc: &Account) -> Map<String, Value> {
    let premium = match acc.client.get_me().await {
        Ok(Some(me)) => Some(me.premium),
        _ => None,
    };
    let mut values: HashMap<String, Value> = HashMap::new();
    let mut available = false;
    if let Ok(enums::help::AppConfig::AppConfig(cfg)) = acc
        .client
        .invoke(&functions::help::GetAppConfig { hash: 0 })
        .await
        && let enums::JSONValue::JsonObject(obj) = &cfg.config
    {
        available = true;
        for entry in &obj.value {
            if let enums::JSONObjectValue::JsonObjectValue(e) = entry {
                values.insert(e.key.clone(), positive_number(&e.value));
            }
        }
    }
    let keys = [
        ("folders", "dialog_filters_limit"),
        ("chats_per_folder", "dialog_filters_chats_limit"),
        ("pinned_per_folder", "dialogs_folder_pinned_limit"),
    ];
    let tier = premium.map(|p| if p { "premium" } else { "default" });
    let mut limits = Map::new();
    let mut config_keys = Map::new();
    for (name, key) in keys {
        let full = tier.map(|t| format!("{key}_{t}"));
        let limit = full
            .as_ref()
            .and_then(|k| values.get(k).cloned())
            .unwrap_or(Value::Null);
        limits.insert(name.into(), limit);
        config_keys.insert(name.into(), full.map_or(Value::Null, Value::from));
    }
    let mut out = Map::new();
    out.insert("premium".into(), premium.map_or(Value::Null, Value::from));
    out.insert("config_available".into(), Value::from(available));
    out.insert("limits".into(), Value::Object(limits));
    out.insert("config_keys".into(), Value::Object(config_keys));
    out.insert("title_limit_utf16".into(), Value::from(TITLE_LIMIT_UTF16));
    out.insert(
        "unknown_limits".into(),
        Value::from("Unknown limits defer to Telegram's server validation."),
    );
    out
}

fn limit_of(limits: &Map<String, Value>, name: &str) -> Option<u64> {
    limits
        .get("limits")
        .and_then(|l| l.get(name))
        .and_then(Value::as_u64)
}

tool!(get_folder_limits, get_folder_limits_on, true);

async fn get_folder_limits_on(
    _app: &App,
    acc: &Account,
    _args: &Args,
) -> Result<String, ToolError> {
    let limits = read_folder_limits(acc).await;
    Ok(tg_core::json::dumps_indent2(&Value::Object(limits)).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Folder model and revisions.
// ---------------------------------------------------------------------------------------------

/// A custom folder, either a plain `DialogFilter` or a shared `DialogFilterChatlist`.
#[derive(Debug, Clone)]
struct Folder {
    shared: bool,
    has_my_invites: bool,
    id: i32,
    title: String,
    entities: Vec<enums::MessageEntity>,
    emoticon: Option<String>,
    color: Option<i64>,
    /// [`FOLDER_FLAGS`], which a patch may set to `None`.
    flags: [Option<bool>; 9],
    pinned: Vec<enums::InputPeer>,
    include: Vec<enums::InputPeer>,
    exclude: Vec<enums::InputPeer>,
}

fn title_parts(t: &enums::TextWithEntities) -> (String, Vec<enums::MessageEntity>) {
    match t {
        enums::TextWithEntities::TextWithEntities(t) => (t.text.clone(), t.entities.clone()),
        _ => (String::new(), Vec::new()),
    }
}

impl Folder {
    /// A custom folder; `None` for the default (system) filter.
    fn from_tl(f: &enums::DialogFilter) -> Option<Self> {
        match f {
            enums::DialogFilter::DialogFilter(f) => {
                let (title, entities) = title_parts(&f.title);
                Some(Self {
                    shared: false,
                    has_my_invites: false,
                    id: f.id,
                    title,
                    entities,
                    emoticon: f.emoticon.clone(),
                    color: f.color.map(i64::from),
                    flags: [
                        Some(f.contacts),
                        Some(f.non_contacts),
                        Some(f.groups),
                        Some(f.broadcasts),
                        Some(f.bots),
                        Some(f.exclude_muted),
                        Some(f.exclude_read),
                        Some(f.exclude_archived),
                        Some(f.title_noanimate),
                    ],
                    pinned: f.pinned_peers.clone(),
                    include: f.include_peers.clone(),
                    exclude: f.exclude_peers.clone(),
                })
            }
            enums::DialogFilter::Chatlist(f) => {
                let (title, entities) = title_parts(&f.title);
                Some(Self {
                    shared: true,
                    has_my_invites: f.has_my_invites,
                    id: f.id,
                    title,
                    entities,
                    emoticon: f.emoticon.clone(),
                    color: f.color.map(i64::from),
                    flags: [
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(f.title_noanimate),
                    ],
                    pinned: f.pinned_peers.clone(),
                    include: f.include_peers.clone(),
                    exclude: Vec::new(),
                })
            }
            _ => None,
        }
    }

    fn flag(&self, name: &str) -> Option<bool> {
        FOLDER_FLAGS
            .iter()
            .position(|n| *n == name)
            .and_then(|i| self.flags.get(i).copied().flatten())
    }

    fn set_flag(&mut self, name: &str, value: Option<bool>) {
        if let Some(slot) = FOLDER_FLAGS
            .iter()
            .position(|n| *n == name)
            .and_then(|i| self.flags.get_mut(i))
        {
            *slot = value;
        }
    }

    fn rule_flags(&self) -> Map<String, Value> {
        RULE_FLAGS
            .iter()
            .map(|n| ((*n).to_owned(), Value::from(self.flag(n).unwrap_or(false))))
            .collect()
    }

    fn display_fields(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("id".into(), Value::from(self.id));
        m.insert("title".into(), Value::from(sanitize_name(&self.title)));
        m.insert(
            "emoticon".into(),
            self.emoticon.clone().map_or(Value::Null, Value::from),
        );
        m
    }

    fn title_tl(&self) -> enums::TextWithEntities {
        enums::TextWithEntities::TextWithEntities(Box::new(types::TextWithEntities {
            text: self.title.clone(),
            entities: self.entities.clone(),
        }))
    }

    /// The TL object sent to Telegram.
    fn to_tl(&self) -> Result<enums::DialogFilter, Fail> {
        let color = self
            .color
            .map(i32::try_from)
            .transpose()
            .map_err(|_| Fail::Other)?;
        let flag = |n: &str| self.flag(n).unwrap_or(false);
        if self.shared {
            return Ok(enums::DialogFilter::Chatlist(Box::new(
                types::DialogFilterChatlist {
                    has_my_invites: false,
                    title_noanimate: flag("title_noanimate"),
                    id: self.id,
                    title: self.title_tl(),
                    emoticon: self.emoticon.clone(),
                    color,
                    pinned_peers: self.pinned.clone(),
                    include_peers: self.include.clone(),
                },
            )));
        }
        Ok(enums::DialogFilter::DialogFilter(Box::new(
            types::DialogFilter {
                contacts: flag("contacts"),
                non_contacts: flag("non_contacts"),
                groups: flag("groups"),
                broadcasts: flag("broadcasts"),
                bots: flag("bots"),
                exclude_muted: flag("exclude_muted"),
                exclude_read: flag("exclude_read"),
                exclude_archived: flag("exclude_archived"),
                title_noanimate: flag("title_noanimate"),
                id: self.id,
                title: self.title_tl(),
                emoticon: self.emoticon.clone(),
                color,
                pinned_peers: self.pinned.clone(),
                include_peers: self.include.clone(),
                exclude_peers: self.exclude.clone(),
            },
        )))
    }

    fn peers(&self, field: &str) -> &[enums::InputPeer] {
        match field {
            "include_chat_ids" => &self.include,
            "pinned_chat_ids" => &self.pinned,
            _ => &self.exclude,
        }
    }

    fn peers_mut(&mut self, field: &str) -> &mut Vec<enums::InputPeer> {
        match field {
            "include_chat_ids" => &mut self.include,
            "pinned_chat_ids" => &mut self.pinned,
            _ => &mut self.exclude,
        }
    }

    fn has_self(&self) -> bool {
        self.include
            .iter()
            .chain(&self.pinned)
            .chain(&self.exclude)
            .any(|p| matches!(p, enums::InputPeer::InputPeerSelf))
    }

    /// The JSON snapshot of the folder: definition, flags and peers.
    fn state(&self, self_id: Option<i64>) -> Result<Map<String, Value>, FolderErr> {
        let flag_value = |v: Option<bool>| v.map_or(Value::Null, Value::from);
        let mut def = Map::new();
        def.insert("title".into(), Value::from(self.title.clone()));
        def.insert(
            "title_entities".into(),
            Value::Array(
                self.entities
                    .iter()
                    .map(|e| raw_json_text(&e.reflect()))
                    .collect(),
            ),
        );
        def.insert(
            "emoticon".into(),
            self.emoticon.clone().map_or(Value::Null, Value::from),
        );
        def.insert("color".into(), self.color.map_or(Value::Null, Value::from));
        def.insert(
            "title_noanimate".into(),
            flag_value(self.flag("title_noanimate")),
        );
        for name in PEER_FIELDS {
            if self.shared && name == "exclude_chat_ids" {
                continue;
            }
            let mut ids = Vec::new();
            for p in self.peers(name) {
                ids.push(Value::from(stable_peer_id(p, self_id)?));
            }
            def.insert(name.into(), Value::Array(ids));
        }
        if !self.shared {
            for name in FOLDER_FLAGS {
                def.insert(name.into(), flag_value(self.flag(name)));
            }
        }
        let kind = if self.shared { "shared" } else { "private" };
        let mut state = Map::new();
        state.insert("id".into(), Value::from(self.id));
        state.insert("type".into(), Value::from(kind));
        state.insert("editable".into(), Value::from(!self.shared));
        state.insert("definition".into(), Value::Object(def.clone()));
        if self.shared {
            state.insert("has_my_invites".into(), Value::from(self.has_my_invites));
        }
        let mut canonical = def;
        for field in ["include_chat_ids", "exclude_chat_ids"] {
            if let Some(Value::Array(ids)) = canonical.get_mut(field) {
                ids.sort_by_key(|v| v.as_i64().unwrap_or(0));
            }
        }
        let mut hashed = Map::new();
        hashed.insert("id".into(), Value::from(self.id));
        hashed.insert("type".into(), Value::from(kind));
        hashed.insert("definition".into(), Value::Object(canonical));
        let text = canonical_json(&Value::Object(hashed));
        state.insert(
            "revision".into(),
            Value::from(hex(&sha256(text.as_bytes()))),
        );
        Ok(state)
    }

    fn revision(&self, self_id: Option<i64>) -> Result<String, FolderErr> {
        Ok(self
            .state(self_id)?
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
}

/// A reflected TL value as JSON, unsanitized.
fn raw_json_text(v: &tl_api::pretty::PrettyValue) -> Value {
    use tl_api::pretty::PrettyValue;
    match v {
        PrettyValue::None | PrettyValue::Date(0) => Value::Null,
        PrettyValue::Bool(b) => Value::Bool(*b),
        PrettyValue::Int(i) => Value::from(*i),
        PrettyValue::BigInt(s) => s
            .parse::<i64>()
            .map_or_else(|_| Value::from(s.as_str()), Value::from),
        PrettyValue::Float(f) => {
            serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number)
        }
        PrettyValue::Str(s) => Value::from(s.as_str()),
        PrettyValue::Bytes(b) => Value::from(String::from_utf8_lossy(b).into_owned()),
        PrettyValue::Date(ts) => Value::from(tl_api::pretty::date_isoformat(*ts)),
        PrettyValue::List(items) => Value::Array(items.iter().map(raw_json_text).collect()),
        PrettyValue::Object { name, fields } => {
            let mut m = Map::new();
            m.insert("_".into(), Value::from(*name));
            for (k, val) in fields {
                m.insert((*k).to_owned(), raw_json_text(val));
            }
            Value::Object(m)
        }
    }
}

/// Compact JSON with sorted keys and non-ASCII escaped.
fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|_| n.is_f64()) {
                out.push_str(&tg_core::strconv::float_repr(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_ascii_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_ascii_str(k, out);
                out.push_str(": ");
                if let Some(val) = m.get(k) {
                    write_canonical(val, out);
                }
            }
            out.push('}');
        }
    }
}

fn write_ascii_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (' '..='\u{7f}').contains(&c) => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// SHA-256 (FIPS 180-4).
#[allow(clippy::many_single_char_names)]
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Loading folders.
// ---------------------------------------------------------------------------------------------

async fn dialog_filters(acc: &Account) -> Result<types::messages::DialogFilters, Fail> {
    match acc
        .client
        .invoke(&functions::messages::GetDialogFilters)
        .await?
    {
        enums::messages::DialogFilters::DialogFilters(f) => Ok(*f),
        _ => Err(Fail::Other),
    }
}

/// The custom folders among the dialog filters.
fn custom_folders(filters: &[enums::DialogFilter]) -> Vec<Folder> {
    filters.iter().filter_map(Folder::from_tl).collect()
}

/// The custom folder with the given id, if any.
async fn load_folder(acc: &Account, folder_id: i64) -> Result<Option<Folder>, Fail> {
    let filters = dialog_filters(acc).await?;
    Ok(custom_folders(&filters.filters)
        .into_iter()
        .find(|f| i64::from(f.id) == folder_id))
}

/// The account's own id when a folder contains Saved Messages, else `None`.
async fn snapshot_self_id(acc: &Account, folders: &[&Folder]) -> Result<Option<i64>, FolderErr> {
    if !folders.iter().any(|f| f.has_self()) {
        return Ok(None);
    }
    match acc.client.get_me().await? {
        Some(me) => Ok(Some(me.id)),
        None => invalid("Error: Account identity is unavailable; snapshot would be incomplete."),
    }
}

// ---------------------------------------------------------------------------------------------
// get_folder_snapshot, update_folder.
// ---------------------------------------------------------------------------------------------

tool!(get_folder_snapshot, get_folder_snapshot_on, true);

async fn get_folder_snapshot_on(
    app: &App,
    acc: &Account,
    _args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_folder_snapshot";
    if app.policy.allowlist_enabled() {
        return Ok(
            "Error: complete folder snapshots are unavailable with a chat allowlist.".into(),
        );
    }
    if app.policy.blocklist_enabled() {
        return Ok(
            "Error: complete folder snapshots are unavailable with a chat blocklist.".into(),
        );
    }
    let res: Result<String, FolderErr> = async {
        let result = dialog_filters(acc).await?;
        let folders: Vec<Option<Folder>> = result.filters.iter().map(Folder::from_tl).collect();
        let custom: Vec<&Folder> = folders.iter().flatten().collect();
        let self_id = snapshot_self_id(acc, &custom).await?;
        let mut states = Vec::new();
        let mut order = Vec::new();
        for f in &folders {
            if let Some(f) = f {
                states.push(Value::Object(f.state(self_id)?));
                order.push(Value::from(f.id));
            } else {
                let mut m = Map::new();
                m.insert("id".into(), Value::from(0));
                m.insert("type".into(), Value::from("system"));
                m.insert("editable".into(), Value::from(false));
                states.push(Value::Object(m));
                order.push(Value::from(0));
            }
        }
        let mut out = Map::new();
        out.insert("schema_version".into(), Value::from(1));
        out.insert("folders".into(), Value::Array(states));
        out.insert("folder_order".into(), Value::Array(order));
        out.insert("tags_enabled".into(), Value::from(result.tags_enabled));
        out.insert(
            "scope".into(),
            Value::from(
                "folder definitions only; shared invite state and chat state are not restorable",
            ),
        );
        Ok(tg_core::json::dumps_indent2(&Value::Object(out)).unwrap_or_default())
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(FolderErr::Validation(message)) => fail_reply(T, &Fail::Other, FOLDER, Some(&message)),
        Err(FolderErr::Fail(f)) => reply(T, &f),
    })
}

fn is_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

/// Checks the folder id and the keys and values of a patch.
fn validate_folder_patch(folder_id: i64, patch: &Map<String, Value>) -> Result<(), FolderErr> {
    if !(2..2_147_483_648).contains(&folder_id) {
        return invalid("Error: folder_id must be an existing private folder ID (2..2147483647).");
    }
    let allowed = |k: &str| {
        FOLDER_FLAGS.contains(&k)
            || PEER_FIELDS.contains(&k)
            || matches!(k, "title" | "title_entities" | "emoticon" | "color")
    };
    if patch.keys().any(|k| !allowed(k)) {
        return invalid("Error: patch contains unsupported folder fields.");
    }
    if let Some(title) = patch.get("title") {
        let ok = title.as_str().is_some_and(|t| {
            !tg_core::strconv::strip(t).is_empty() && t.encode_utf16().count() <= TITLE_LIMIT_UTF16
        });
        if !ok {
            return invalid("Error: title must be nonempty and at most 12 UTF-16 units.");
        }
    }
    for name in FOLDER_FLAGS {
        if let Some(v) = patch.get(name)
            && !v.is_null()
            && !v.is_boolean()
        {
            return invalid("Error: folder rules must be boolean or null.");
        }
    }
    if let Some(v) = patch.get("color")
        && !v.is_null()
        && !(is_int(v) && v.as_i64().is_some_and(|c| (-1..=6).contains(&c)))
    {
        return invalid("Error: folder color must be -1..6 or null.");
    }
    if let Some(v) = patch.get("emoticon")
        && !v.is_null()
        && !v.is_string()
    {
        return invalid("Error: emoticon must be text or null.");
    }
    for name in PEER_FIELDS {
        let Some(v) = patch.get(name) else { continue };
        let ok = v.as_array().is_some_and(|ids| {
            let mut seen = HashSet::new();
            ids.iter().all(|i| {
                i.as_i64()
                    .is_some_and(|n| n != 0 && v.is_array() && seen.insert(n))
                    && is_int(i)
            })
        });
        if !ok {
            return invalid("Error: peer lists require unique, nonzero marked integer chat IDs.");
        }
    }
    if let Some(v) = patch.get("title_entities")
        && !v.is_array()
    {
        return invalid("Error: title_entities must be a list.");
    }
    Ok(())
}

fn int_field(values: &Map<String, Value>, name: &str) -> Option<i64> {
    values
        .get(name)
        .filter(|v| is_int(v))
        .and_then(Value::as_i64)
}

/// Builds one `MessageEntity*` from its fields; `None` for missing or unknown fields.
fn build_entity(name: &str, values: &Map<String, Value>) -> Option<enums::MessageEntity> {
    let offset = i32::try_from(int_field(values, "offset")?).ok()?;
    let length = i32::try_from(int_field(values, "length")?).ok()?;
    let allowed: &[&str] = match name {
        "MessageEntityPre" => &["language"],
        "MessageEntityTextUrl" => &["url"],
        "MessageEntityMentionName" => &["user_id"],
        "MessageEntityCustomEmoji" => &["document_id"],
        "MessageEntityBlockquote" => &["collapsed"],
        "MessageEntityDiffReplace" => &["old_text"],
        "MessageEntityFormattedDate" => &[
            "date",
            "relative",
            "short_time",
            "long_time",
            "short_date",
            "long_date",
            "day_of_week",
        ],
        _ => &[],
    };
    if values
        .keys()
        .any(|k| k != "offset" && k != "length" && !allowed.contains(&k.as_str()))
    {
        return None;
    }
    let text = |k: &str| values.get(k).and_then(Value::as_str).map(str::to_owned);
    macro_rules! plain {
        ($variant:ident, $ty:ident) => {
            enums::MessageEntity::$variant(Box::new(types::$ty { offset, length }))
        };
    }
    Some(match name {
        "MessageEntityUnknown" => plain!(Unknown, MessageEntityUnknown),
        "MessageEntityMention" => plain!(Mention, MessageEntityMention),
        "MessageEntityHashtag" => plain!(Hashtag, MessageEntityHashtag),
        "MessageEntityBotCommand" => plain!(BotCommand, MessageEntityBotCommand),
        "MessageEntityUrl" => plain!(Url, MessageEntityUrl),
        "MessageEntityEmail" => plain!(Email, MessageEntityEmail),
        "MessageEntityBold" => plain!(Bold, MessageEntityBold),
        "MessageEntityItalic" => plain!(Italic, MessageEntityItalic),
        "MessageEntityCode" => plain!(Code, MessageEntityCode),
        "MessageEntityPhone" => plain!(Phone, MessageEntityPhone),
        "MessageEntityCashtag" => plain!(Cashtag, MessageEntityCashtag),
        "MessageEntityUnderline" => plain!(Underline, MessageEntityUnderline),
        "MessageEntityStrike" => plain!(Strike, MessageEntityStrike),
        "MessageEntityBankCard" => plain!(BankCard, MessageEntityBankCard),
        "MessageEntitySpoiler" => plain!(Spoiler, MessageEntitySpoiler),
        "MessageEntityDiffInsert" => plain!(DiffInsert, MessageEntityDiffInsert),
        "MessageEntityDiffDelete" => plain!(DiffDelete, MessageEntityDiffDelete),
        "MessageEntityTonAddress" => plain!(TonAddress, MessageEntityTonAddress),
        "MessageEntityFormattedDate" => {
            let flag = |k: &str| values.get(k).is_some_and(super::groups::truthy);
            enums::MessageEntity::FormattedDate(Box::new(types::MessageEntityFormattedDate {
                relative: flag("relative"),
                short_time: flag("short_time"),
                long_time: flag("long_time"),
                short_date: flag("short_date"),
                long_date: flag("long_date"),
                day_of_week: flag("day_of_week"),
                offset,
                length,
                date: i32::try_from(int_field(values, "date")?).ok()?,
            }))
        }
        "MessageEntityPre" => enums::MessageEntity::Pre(Box::new(types::MessageEntityPre {
            offset,
            length,
            language: text("language")?,
        })),
        "MessageEntityTextUrl" => {
            enums::MessageEntity::TextUrl(Box::new(types::MessageEntityTextUrl {
                offset,
                length,
                url: text("url")?,
            }))
        }
        "MessageEntityDiffReplace" => {
            enums::MessageEntity::DiffReplace(Box::new(types::MessageEntityDiffReplace {
                offset,
                length,
                old_text: text("old_text")?,
            }))
        }
        "MessageEntityMentionName" => {
            enums::MessageEntity::MentionName(Box::new(types::MessageEntityMentionName {
                offset,
                length,
                user_id: int_field(values, "user_id")?,
            }))
        }
        "MessageEntityCustomEmoji" => {
            enums::MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                offset,
                length,
                document_id: int_field(values, "document_id")?,
            }))
        }
        "MessageEntityBlockquote" => {
            enums::MessageEntity::Blockquote(Box::new(types::MessageEntityBlockquote {
                collapsed: values.get("collapsed").is_some_and(super::groups::truthy),
                offset,
                length,
            }))
        }
        _ => return None,
    })
}

const KNOWN_ENTITIES: [&str; 25] = [
    "MessageEntityUnknown",
    "MessageEntityMention",
    "MessageEntityHashtag",
    "MessageEntityBotCommand",
    "MessageEntityUrl",
    "MessageEntityEmail",
    "MessageEntityBold",
    "MessageEntityItalic",
    "MessageEntityCode",
    "MessageEntityPre",
    "MessageEntityTextUrl",
    "MessageEntityMentionName",
    "MessageEntityPhone",
    "MessageEntityCashtag",
    "MessageEntityUnderline",
    "MessageEntityStrike",
    "MessageEntityBankCard",
    "MessageEntitySpoiler",
    "MessageEntityCustomEmoji",
    "MessageEntityBlockquote",
    "MessageEntityFormattedDate",
    "MessageEntityDiffInsert",
    "MessageEntityDiffReplace",
    "MessageEntityDiffDelete",
    "MessageEntityTonAddress",
];

/// The title entities of a patch, checked against the title's UTF-16 length.
fn title_entities(data: &[Value], text: &str) -> Result<Vec<enums::MessageEntity>, FolderErr> {
    let units = i64::try_from(text.encode_utf16().count()).unwrap_or(i64::MAX);
    let mut out = Vec::new();
    for item in data {
        let Some(item) = item.as_object() else {
            return invalid("Error: invalid title entity.");
        };
        let name = item.get("_").and_then(Value::as_str);
        let known = name.is_some_and(|n| KNOWN_ENTITIES.contains(&n));
        let values: Map<String, Value> = item
            .iter()
            .filter(|(k, _)| *k != "_")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !known || values.values().any(|v| v.is_object() || v.is_array()) {
            return invalid("Error: unsupported title entity.");
        }
        let (offset, length) = (int_field(&values, "offset"), int_field(&values, "length"));
        let (Some(offset), Some(length)) = (offset, length) else {
            return invalid("Error: title entity is outside the UTF-16 text range.");
        };
        if offset < 0 || length <= 0 || offset.saturating_add(length) > units {
            return invalid("Error: title entity is outside the UTF-16 text range.");
        }
        match build_entity(name.unwrap_or_default(), &values) {
            Some(e) => out.push(e),
            None => return invalid("Error: invalid title entity fields."),
        }
    }
    Ok(out)
}

/// Applies a patch to a copy of the folder, resolving any new peers.
async fn apply_folder_patch(
    acc: &Account,
    target: &Folder,
    patch: &Map<String, Value>,
    mut self_id: Option<i64>,
) -> Result<(Folder, Option<i64>), FolderErr> {
    let mut updated = target.clone();
    if let Some(title) = patch.get("title").and_then(Value::as_str) {
        updated.title = title.to_owned();
        updated.entities = Vec::new();
    }
    if let Some(Value::Array(data)) = patch.get("title_entities") {
        updated.entities = title_entities(data, &updated.title)?;
    }
    for name in FOLDER_FLAGS {
        if let Some(v) = patch.get(name) {
            updated.set_flag(name, v.as_bool());
        }
    }
    if let Some(v) = patch.get("emoticon") {
        updated.emoticon = v.as_str().map(str::to_owned);
    }
    if let Some(v) = patch.get("color") {
        updated.color = v.as_i64();
    }
    let mut known: HashMap<i64, enums::InputPeer> = HashMap::new();
    for name in PEER_FIELDS {
        for p in target.peers(name) {
            known.insert(stable_peer_id(p, self_id)?, p.clone());
        }
    }
    for name in PEER_FIELDS {
        let Some(Value::Array(ids)) = patch.get(name) else {
            continue;
        };
        let mut peers = Vec::new();
        for id in ids {
            let peer_id = id.as_i64().unwrap_or(0);
            let peer = match known.get(&peer_id) {
                Some(p) => p.clone(),
                None => resolve_input(acc, &Target::Id(peer_id)).await?,
            };
            if matches!(peer, enums::InputPeer::InputPeerSelf) && self_id.is_none() {
                match acc.client.get_me().await? {
                    Some(me) => self_id = Some(me.id),
                    None => return invalid("Error: account identity is unavailable."),
                }
            }
            if stable_peer_id(&peer, self_id)? != peer_id {
                return invalid("Error: resolved peer identity differs from requested ID.");
            }
            peers.push(peer);
        }
        *updated.peers_mut(name) = peers;
    }
    Ok((updated, self_id))
}

/// Why the folder's membership cannot be saved (no peers or rules, limits, a peer both
/// included and excluded), or `None`.
async fn folder_membership_error(
    acc: &Account,
    folder: &Folder,
    self_id: Option<i64>,
) -> Result<Option<String>, FolderErr> {
    if folder.include.is_empty()
        && folder.pinned.is_empty()
        && !INCLUSION_FLAGS
            .iter()
            .any(|n| folder.flag(n).unwrap_or(false))
    {
        return Ok(Some(
            "Error: folder needs at least one included peer or inclusion rule.".into(),
        ));
    }
    let limits = read_folder_limits(acc).await;
    let mut included = HashSet::new();
    for p in folder.include.iter().chain(&folder.pinned) {
        included.insert(stable_peer_id(p, self_id)?);
    }
    let mut excluded = HashSet::new();
    for p in &folder.exclude {
        excluded.insert(stable_peer_id(p, self_id)?);
    }
    if !included.is_disjoint(&excluded) {
        return Ok(Some(
            "Error: included/pinned and excluded peer lists must not overlap.".into(),
        ));
    }
    if let Some(limit) = limit_of(&limits, "chats_per_folder") {
        let over = |n: usize| u64::try_from(n).unwrap_or(u64::MAX) > limit;
        if over(included.len()) || over(excluded.len()) {
            return Ok(Some(format!(
                "Error: explicit peer count exceeds the configured per-folder limit ({limit})."
            )));
        }
    }
    if let Some(limit) = limit_of(&limits, "pinned_per_folder")
        && u64::try_from(folder.pinned.len()).unwrap_or(u64::MAX) > limit
    {
        return Ok(Some(format!(
            "Error: pinned peer count exceeds the configured per-folder limit ({limit})."
        )));
    }
    Ok(None)
}

tool!(update_folder, update_folder_on, false);

async fn update_folder_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "update_folder";
    let folder_id: i64 = args.get("folder_id")?;
    let patch = match args.raw("patch") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let expected: Option<String> = args.get("expected_revision")?;
    let res: Result<String, FolderErr> = async {
        validate_folder_patch(folder_id, &patch)?;
        if app.policy.allowlist_enabled() {
            return Ok(
                "Error: complete folder updates are unavailable with a chat allowlist.".into(),
            );
        }
        let Some(target) = load_folder(acc, folder_id).await? else {
            return Ok(format!("Error: folder {folder_id} not found."));
        };
        if target.shared {
            return Ok("Error: shared folders cannot be edited by update_folder.".into());
        }
        let self_id = snapshot_self_id(acc, &[&target]).await?;
        let before = target.revision(self_id)?;
        if expected.as_ref().is_some_and(|e| *e != before) {
            return Ok(
                "Error: folder changed since the snapshot; read a fresh snapshot first.".into(),
            );
        }
        let (updated, self_id) = apply_folder_patch(acc, &target, &patch, self_id).await?;
        if let Some(error) = folder_membership_error(acc, &updated, self_id).await? {
            return Ok(error);
        }
        let revision = updated.revision(self_id)?;
        let changed = revision != before;
        if changed {
            let current = load_folder(acc, folder_id).await?;
            let same = match &current {
                Some(c) if !c.shared => c.revision(self_id)? == before,
                _ => false,
            };
            if !same {
                return Ok(
                    "Error: folder changed while preparing the update; read a fresh \
                           snapshot first."
                        .into(),
                );
            }
            acc.client
                .invoke(&functions::messages::UpdateDialogFilter {
                    id: i32::try_from(folder_id).map_err(|_| Fail::Other)?,
                    filter: Some(updated.to_tl()?),
                })
                .await?;
        }
        let mut out = Map::new();
        out.insert("success".into(), Value::from(true));
        out.insert("folder_id".into(), Value::from(folder_id));
        out.insert("changed".into(), Value::from(changed));
        out.insert("revision".into(), Value::from(revision));
        Ok(tg_core::json::dumps_value(&Value::Object(out)))
    }
    .await;
    Ok(match res {
        Ok(text) => text,
        Err(FolderErr::Validation(message)) => fail_reply(T, &Fail::Other, FOLDER, Some(&message)),
        Err(FolderErr::Fail(f)) => reply(T, &f),
    })
}

// ---------------------------------------------------------------------------------------------
// list_folders, get_folder.
// ---------------------------------------------------------------------------------------------

tool!(list_folders, list_folders_on, true);

async fn list_folders_on(_app: &App, acc: &Account, _args: &Args) -> Result<String, ToolError> {
    const T: &str = "list_folders";
    let filters = match dialog_filters(acc).await {
        Ok(f) => f,
        Err(f) => return Ok(reply(T, &f)),
    };
    let mut folders = Vec::new();
    for f in custom_folders(&filters.filters) {
        let mut data = f.display_fields();
        if f.shared {
            data.insert("type".into(), Value::from("shared"));
        } else {
            data.extend(f.rule_flags());
        }
        data.insert("included_peers_count".into(), Value::from(f.include.len()));
        if !f.shared {
            data.insert("excluded_peers_count".into(), Value::from(f.exclude.len()));
        }
        data.insert("pinned_peers_count".into(), Value::from(f.pinned.len()));
        folders.push(Value::Object(data));
    }
    if folders.is_empty() {
        return Ok("No folders found. Create one with create_folder tool.".into());
    }
    let count = folders.len();
    let mut out = Map::new();
    out.insert("folders".into(), Value::Array(folders));
    out.insert("count".into(), Value::from(count));
    Ok(tg_core::json::dumps_indent2(&Value::Object(out)).unwrap_or_default())
}

/// Whether the chat policy hides a folder chat.
fn hidden_by_allowlist(app: &App, entity: &Entity) -> bool {
    if !(app.policy.allowlist_enabled() || app.policy.blocklist_enabled()) {
        return false;
    }
    let core = core_entity(entity);
    let marked = entity.marked_id().unwrap_or(core.id);
    !app.policy.is_allowed(
        Some(ChatIdent::Int(marked)),
        Some(&core),
        PolicyAction::Read,
    )
}

/// Whether a folder peer that did not resolve is hidden.
fn hidden_unknown_peer(app: &App, peer_id: Option<i64>) -> bool {
    app.policy.is_blocked(peer_id.map(ChatIdent::Int), None) || app.policy.allowlist_enabled()
}

/// The records of a folder's chats, without those the policy hides.
async fn folder_chats(
    app: &App,
    acc: &Account,
    peers: &[enums::InputPeer],
    include_username: bool,
) -> Vec<Value> {
    let mut chats = Vec::new();
    for peer in peers {
        match resolve_peer(acc, peer).await {
            Ok(entity) => {
                if hidden_by_allowlist(app, &entity) {
                    continue;
                }
                let name = match &entity {
                    Entity::User(u) => sanitize_name_with(u.first_name.as_deref(), 256),
                    Entity::Chat(_) => {
                        let title = super::groups::entity_title(&entity).unwrap_or_default();
                        sanitize_name(if title.is_empty() { "Unknown" } else { title })
                    }
                };
                let mut info = Map::new();
                info.insert("id".into(), Value::from(entity.marked_id().unwrap_or(0)));
                info.insert("name".into(), Value::from(name));
                info.insert("type".into(), Value::from(entity_type(&entity)));
                let username = match &entity {
                    Entity::User(u) => u.username.as_deref(),
                    Entity::Chat(enums::Chat::Channel(c)) => c.username.as_deref(),
                    Entity::Chat(_) => None,
                };
                if include_username && let Some(u) = username.filter(|u| !u.is_empty()) {
                    info.insert("username".into(), Value::from(u));
                }
                chats.push(Value::Object(info));
            }
            Err(_) => {
                if !hidden_unknown_peer(app, input_peer_id(peer)) {
                    let mut info = Map::new();
                    info.insert(
                        "id".into(),
                        input_peer_id(peer).map_or(Value::Null, Value::from),
                    );
                    info.insert("name".into(), Value::from("Unknown"));
                    info.insert("type".into(), Value::from("Unknown"));
                    chats.push(Value::Object(info));
                }
            }
        }
    }
    chats
}

fn not_found(folder_id: i64) -> String {
    format!(
        "Error: Folder with ID {folder_id} not found. Use list_folders to see available folders."
    )
}

tool!(get_folder, get_folder_on, true);

async fn get_folder_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "get_folder";
    let folder_id: i64 = args.get("folder_id")?;
    let folder = match load_folder(acc, folder_id).await {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(not_found(folder_id)),
        Err(f) => return Ok(reply(T, &f)),
    };
    let included = folder_chats(app, acc, &folder.include, true).await;
    let excluded = folder_chats(app, acc, &folder.exclude, false).await;
    let pinned = folder_chats(app, acc, &folder.pinned, false).await;
    let mut data = folder.display_fields();
    data.insert("included_chats".into(), Value::Array(included));
    data.insert("excluded_chats".into(), Value::Array(excluded));
    data.insert("pinned_chats".into(), Value::Array(pinned));
    if folder.shared {
        data.insert("type".into(), Value::from("shared"));
    } else {
        data.insert("filters".into(), Value::Object(folder.rule_flags()));
    }
    Ok(tg_core::json::dumps_indent2(&Value::Object(data)).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// create_folder, add_chat_to_folder, remove_chat_from_folder, delete_folder, reorder_folders.
// ---------------------------------------------------------------------------------------------

/// A raw (unvalidated) chat reference, after `apply_alias`.
fn raw_target(app: &App, v: &Value) -> Option<Target> {
    match v {
        Value::Number(n) => n.as_i64().map(Target::Id),
        Value::String(s) => Some(match apply_alias(s, &app.load_aliases()) {
            Some(id) => Target::Alias {
                id,
                wording: s.clone(),
            },
            None => Target::Handle(s.clone()),
        }),
        _ => None,
    }
}

fn raw_ident(v: &Value) -> Option<ChatIdent<'_>> {
    match v {
        Value::Number(n) => n.as_i64().map(ChatIdent::Int),
        Value::String(s) => Some(ChatIdent::Str(s)),
        _ => None,
    }
}

tool!(create_folder, create_folder_on, false);

async fn create_folder_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "create_folder";
    let title: String = args.get("title")?;
    let emoticon: Option<String> = args.get("emoticon")?;
    let chat_ids = match args.raw("chat_ids") {
        Some(Value::Array(ids)) => ids.clone(),
        _ => Vec::new(),
    };
    let mut flags = HashMap::new();
    for name in RULE_FLAGS {
        flags.insert(name, args.get::<bool>(name)?);
    }
    let res: Result<String, Fail> = async {
        let filters = dialog_filters(acc).await?;
        let ids: Vec<i32> = custom_folders(&filters.filters)
            .iter()
            .map(|f| f.id)
            .collect();
        let count = ids.len();
        let limits = read_folder_limits(acc).await;
        if let Some(limit) = limit_of(&limits, "folders")
            && u64::try_from(count).unwrap_or(u64::MAX) >= limit
        {
            let premium = limits.get("premium").and_then(Value::as_bool) == Some(true);
            let tier = if premium { "Premium" } else { "regular" };
            return Ok(format!(
                "Error: Cannot create folder: you've reached Telegram's folder limit of {limit} \
                 for your {tier} account ({count} folders). Delete a folder first."
            ));
        }
        let occupied: HashSet<i32> = ids.into_iter().collect();
        let mut new_id = 2;
        while occupied.contains(&new_id) {
            new_id += 1;
        }
        let mut include = Vec::new();
        for chat in &chat_ids {
            let peer = match raw_target(app, chat) {
                Some(t) => resolve_input(acc, &t).await.ok(),
                None => None,
            };
            let Some(peer) = peer else {
                return Ok("Error: Failed to resolve a requested chat.".into());
            };
            if app.policy.blocklist_enabled() && !matches!(peer, enums::InputPeer::InputPeerSelf) {
                let resolved = Some(ChatIdent::Int(peer_id_or_fail(&peer)?));
                for ident in [raw_ident(chat), resolved] {
                    if app.policy.is_blocked(ident, None) {
                        return Ok(app
                            .policy
                            .check_access(ident, None, PolicyAction::Write)
                            .unwrap_or_default());
                    }
                }
            }
            if app.policy.allowlist_enabled()
                && !matches!(peer, enums::InputPeer::InputPeerSelf)
                && !(app
                    .policy
                    .is_allowed(raw_ident(chat), None, PolicyAction::Write)
                    || app.policy.is_allowed(
                        Some(ChatIdent::Int(peer_id_or_fail(&peer)?)),
                        None,
                        PolicyAction::Write,
                    ))
            {
                return Ok(app
                    .policy
                    .check_access(raw_ident(chat), None, PolicyAction::Write)
                    .unwrap_or_default());
            }
            include.push(peer);
        }
        let flag = |n: &str| flags.get(n).copied().unwrap_or(false);
        let filter = enums::DialogFilter::DialogFilter(Box::new(types::DialogFilter {
            contacts: flag("contacts"),
            non_contacts: flag("non_contacts"),
            groups: flag("groups"),
            broadcasts: flag("broadcasts"),
            bots: flag("bots"),
            exclude_muted: flag("exclude_muted"),
            exclude_read: flag("exclude_read"),
            exclude_archived: flag("exclude_archived"),
            title_noanimate: false,
            id: new_id,
            title: enums::TextWithEntities::TextWithEntities(Box::new(types::TextWithEntities {
                text: title.clone(),
                entities: Vec::new(),
            })),
            emoticon: emoticon.clone(),
            color: None,
            pinned_peers: Vec::new(),
            include_peers: include.clone(),
            exclude_peers: Vec::new(),
        }));
        let sent = acc
            .client
            .invoke(&functions::messages::UpdateDialogFilter {
                id: new_id,
                filter: Some(filter),
            })
            .await;
        if let Err(e) = sent {
            let f = Fail::from(e);
            if f.rpc()
                .is_some_and(|r| r.code == 400 && r.message.contains("DIALOG_FILTERS_TOO_MUCH"))
            {
                return Ok(
                    "Error: Cannot create folder: you've reached Telegram's folder limit for \
                           your account. Delete a folder first."
                        .into(),
                );
            }
            return Err(f);
        }
        let mut out = Map::new();
        out.insert("success".into(), Value::from(true));
        out.insert("folder_id".into(), Value::from(new_id));
        out.insert("title".into(), Value::from(title.clone()));
        out.insert(
            "emoticon".into(),
            emoticon.clone().map_or(Value::Null, Value::from),
        );
        out.insert("included_chats_count".into(), Value::from(include.len()));
        Ok(tg_core::json::dumps_indent2(&Value::Object(out)).unwrap_or_default())
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

/// A copy of the folder with new pinned and included peers and no invites.
fn copy_with_peers(
    folder: &Folder,
    pinned: Vec<enums::InputPeer>,
    include: Vec<enums::InputPeer>,
) -> Folder {
    let mut copy = folder.clone();
    copy.pinned = pinned;
    copy.include = include;
    copy.has_my_invites = false;
    copy
}

tool!(add_chat_to_folder, add_chat_to_folder_on, false);

async fn add_chat_to_folder_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "add_chat_to_folder";
    let chat = match check_arg(app, acc, T, "chat_id", &raw(args, "chat_id"), false).await {
        Ok(t) => t,
        Err(text) => return Ok(text),
    };
    let folder_id: i64 = args.get("folder_id")?;
    let pinned: bool = args.get("pinned")?;
    let res: Result<String, Fail> = async {
        let Some(folder) = load_folder(acc, folder_id).await? else {
            return Ok(not_found(folder_id));
        };
        let Ok(peer) = resolve_input(acc, &chat).await else {
            return Ok("Error: Failed to resolve a requested chat.".into());
        };
        let mut include = folder.include.clone();
        let mut pins = folder.pinned.clone();
        let id = peer_id_or_fail(&peer)?;
        let mut already_included = false;
        for p in &include {
            if peer_id_or_fail(p)? == id {
                already_included = true;
                break;
            }
        }
        let mut already_pinned = false;
        for p in &pins {
            if peer_id_or_fail(p)? == id {
                already_pinned = true;
                break;
            }
        }
        if already_included && (!pinned || already_pinned) {
            return Ok(format!("Chat {chat} is already in folder {folder_id}."));
        }
        if !already_included {
            include.push(peer.clone());
        }
        if pinned && !already_pinned {
            pins.push(peer);
        }
        let updated = copy_with_peers(&folder, pins, include);
        acc.client
            .invoke(&functions::messages::UpdateDialogFilter {
                id: i32::try_from(folder_id).map_err(|_| Fail::Other)?,
                filter: Some(updated.to_tl()?),
            })
            .await?;
        Ok(format!(
            "Chat {chat} added to folder {folder_id}{}.",
            if pinned { " (pinned)" } else { "" }
        ))
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

tool!(remove_chat_from_folder, remove_chat_from_folder_on, false);

async fn remove_chat_from_folder_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "remove_chat_from_folder";
    let chat = match check_arg(app, acc, T, "chat_id", &raw(args, "chat_id"), false).await {
        Ok(t) => t,
        Err(text) => return Ok(text),
    };
    let folder_id: i64 = args.get("folder_id")?;
    let res: Result<String, Fail> = async {
        let Some(folder) = load_folder(acc, folder_id).await? else {
            return Ok(not_found(folder_id));
        };
        let Ok(Some(id)) = resolve_input(acc, &chat).await.map(|p| input_peer_id(&p)) else {
            return Ok("Error: Failed to resolve a requested chat.".into());
        };
        let mut include = Vec::new();
        for p in &folder.include {
            if peer_id_or_fail(p)? != id {
                include.push(p.clone());
            }
        }
        let mut pins = Vec::new();
        for p in &folder.pinned {
            if peer_id_or_fail(p)? != id {
                pins.push(p.clone());
            }
        }
        if include.len() == folder.include.len() && pins.len() == folder.pinned.len() {
            return Ok(format!("Chat {chat} was not in folder {folder_id}."));
        }
        let updated = copy_with_peers(&folder, pins, include);
        acc.client
            .invoke(&functions::messages::UpdateDialogFilter {
                id: i32::try_from(folder_id).map_err(|_| Fail::Other)?,
                filter: Some(updated.to_tl()?),
            })
            .await?;
        Ok(format!("Chat {chat} removed from folder {folder_id}."))
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

tool!(delete_folder, delete_folder_on, false);

async fn delete_folder_on(_app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "delete_folder";
    let folder_id: i64 = args.get("folder_id")?;
    if folder_id < 2 {
        return Ok(format!(
            "Error: Cannot delete system folder (ID {folder_id}). Only custom folders can be \
             deleted."
        ));
    }
    let res: Result<String, Fail> = async {
        let Some(folder) = load_folder(acc, folder_id).await? else {
            return Ok(format!(
                "Error: Folder with ID {folder_id} not found (may already be deleted)."
            ));
        };
        acc.client
            .invoke(&functions::messages::UpdateDialogFilter {
                id: i32::try_from(folder_id).map_err(|_| Fail::Other)?,
                filter: None,
            })
            .await?;
        Ok(format!(
            "Folder '{}' (ID {folder_id}) deleted. Chats are preserved.",
            sanitize_name(&folder.title)
        ))
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

/// An open-addressing hash set of small non-negative ints, kept only for its iteration order:
/// the "Missing: {...}" reply lists folder ids in that order.
struct IterSet {
    table: Vec<Option<i64>>,
    fill: usize,
}

impl IterSet {
    const LINEAR_PROBES: usize = 9;

    fn new() -> Self {
        Self {
            table: vec![None; 8],
            fill: 0,
        }
    }

    fn from_iter(items: impl IntoIterator<Item = i64>) -> Self {
        let mut s = Self::new();
        for i in items {
            s.add(i);
        }
        s
    }

    fn mask(&self) -> usize {
        self.table.len() - 1
    }

    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    fn hash(v: i64) -> usize {
        (if v == -1 { -2 } else { v }) as usize
    }

    fn contains(&self, v: i64) -> bool {
        self.table.contains(&Some(v))
    }

    fn insert_clean(table: &mut [Option<i64>], v: i64) {
        let mask = table.len() - 1;
        let mut perturb = Self::hash(v);
        let mut i = perturb & mask;
        loop {
            if table[i].is_none() {
                table[i] = Some(v);
                return;
            }
            if i + Self::LINEAR_PROBES <= mask {
                for j in 1..=Self::LINEAR_PROBES {
                    if table[i + j].is_none() {
                        table[i + j] = Some(v);
                        return;
                    }
                }
            }
            perturb >>= 5;
            i = (i.wrapping_mul(5).wrapping_add(1).wrapping_add(perturb)) & mask;
        }
    }

    fn resize(&mut self, minused: usize) {
        let mut size = 8;
        while size <= minused {
            size <<= 1;
        }
        let old = std::mem::replace(&mut self.table, vec![None; size]);
        for v in old.into_iter().flatten() {
            Self::insert_clean(&mut self.table, v);
        }
    }

    fn add(&mut self, v: i64) {
        if self.contains(v) {
            return;
        }
        Self::insert_clean(&mut self.table, v);
        self.fill += 1;
        if self.fill * 5 >= self.mask() * 3 {
            let used = self.fill;
            self.resize(if used > 50_000 { used * 2 } else { used * 4 });
        }
    }

    fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.table.iter().flatten().copied()
    }

    fn len(&self) -> usize {
        self.fill
    }

    /// The items of `self` not in `other`, in this set's iteration order.
    fn difference(&self, other: &Self) -> Vec<i64> {
        if (self.len() >> 2) > other.len() {
            // Copy the table, then drop the items of `other`.
            let mut copy = Self::new();
            if (copy.fill + self.len()) * 5 >= copy.mask() * 3 {
                copy.resize(self.len() * 2);
            }
            if copy.table.len() == self.table.len() {
                copy.table.clone_from(&self.table);
            } else {
                for v in self.iter() {
                    Self::insert_clean(&mut copy.table, v);
                }
            }
            return copy.iter().filter(|v| !other.contains(*v)).collect();
        }
        let mut out = Self::new();
        for v in self.iter() {
            if !other.contains(v) {
                out.add(v);
            }
        }
        out.iter().collect()
    }
}

tool!(reorder_folders, reorder_folders_on, false);

async fn reorder_folders_on(_app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "reorder_folders";
    let folder_ids: Vec<i64> = args.get("folder_ids")?;
    let res: Result<String, Fail> = async {
        let filters = dialog_filters(acc).await?;
        let existing: Vec<i64> = custom_folders(&filters.filters)
            .iter()
            .map(|f| i64::from(f.id))
            .collect();
        let existing_set: BTreeSet<i64> = existing.iter().copied().collect();
        for fid in &folder_ids {
            if !existing_set.contains(fid) {
                return Ok(format!(
                    "Error: Folder ID {fid} not found. Use list_folders to see available folders."
                ));
            }
        }
        let given: BTreeSet<i64> = folder_ids.iter().copied().collect();
        if given != existing_set {
            let missing = IterSet::from_iter(existing.iter().copied())
                .difference(&IterSet::from_iter(folder_ids.iter().copied()));
            let shown: Vec<String> = missing.iter().map(ToString::to_string).collect();
            return Ok(format!(
                "Error: All folder IDs must be included. Missing: {{{}}}",
                shown.join(", ")
            ));
        }
        let order = folder_ids
            .iter()
            .map(|i| i32::try_from(*i))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Fail::Other)?;
        acc.client
            .invoke(&functions::messages::UpdateDialogFiltersOrder { order })
            .await?;
        let shown: Vec<String> = folder_ids.iter().map(ToString::to_string).collect();
        Ok(format!("Folders reordered: [{}]", shown.join(", ")))
    }
    .await;
    Ok(res.unwrap_or_else(|f| reply(T, &f)))
}

// ---------------------------------------------------------------------------------------------
// get_chatlist_invite.
// ---------------------------------------------------------------------------------------------

fn is_slug_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_slug(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_slug_char)
}

/// Percent-decodes a URL query part, with `+` as a space.
fn unquote_plus(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hexs = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hexs, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The rest of a link after the slug: `/?(?:[?#].*)?`.
fn slug_tail_ok(rest: &str) -> bool {
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    rest.is_empty() || ((rest.starts_with('?') || rest.starts_with('#')) && !rest.contains('\n'))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| s.get(prefix.len()..))
        .flatten()
}

/// The slug of a chatlist invite link (`t.me/addlist/<slug>` or `tg:` form).
fn parse_chatlist_slug(link: &str) -> Option<String> {
    let text = tg_core::strconv::strip(link);
    if strip_prefix_ci(text, "tg:").is_some() {
        let no_fragment = text.split('#').next().unwrap_or_default();
        let query = no_fragment.split_once('?').map_or("", |(_, q)| q);
        let slug = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .filter(|(k, v)| unquote_plus(k) == "slug" && !v.is_empty())
            .map(|(_, v)| unquote_plus(v))
            .next()
            .unwrap_or_default();
        return is_slug(&slug).then_some(slug);
    }
    let mut candidates = Vec::new();
    for scheme in ["https://", "http://", ""] {
        for www in ["www.", ""] {
            for host in ["t.me/addlist/", "telegram.me/addlist/"] {
                let prefix = format!("{scheme}{www}{host}");
                if let Some(rest) = strip_prefix_ci(text, &prefix) {
                    candidates.push(rest);
                }
            }
        }
    }
    candidates.push(text);
    for rest in candidates {
        let end = rest.find(|c: char| !is_slug_char(c)).unwrap_or(rest.len());
        let (slug, tail) = rest.split_at(end);
        if !slug.is_empty() && slug_tail_ok(tail) {
            return Some(slug.to_owned());
        }
    }
    None
}

/// The kind of a chatlist entity (`bot`, `user`, `group`, `supergroup`, ...).
fn chatlist_kind(e: &Entity) -> &'static str {
    match e {
        Entity::User(u) if u.bot => "bot",
        Entity::User(_) => "user",
        Entity::Chat(enums::Chat::Chat(_)) => "group",
        Entity::Chat(enums::Chat::Channel(c)) if c.megagroup => "supergroup",
        Entity::Chat(enums::Chat::Channel(_)) => "channel",
        Entity::Chat(enums::Chat::Forbidden(_)) => "chatforbidden",
        Entity::Chat(enums::Chat::ChannelForbidden(_)) => "channelforbidden",
        Entity::Chat(_) => "chatempty",
    }
}

/// The display name of a chatlist entity.
fn chatlist_name(e: &Entity) -> String {
    let title = match e {
        Entity::User(u) => [u.first_name.as_deref(), u.last_name.as_deref()]
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Entity::Chat(_) => super::groups::entity_title(e)
            .unwrap_or_default()
            .to_owned(),
    };
    sanitize_name(&title)
}

fn chatlist_line(peer: &enums::Peer, entities: &HashMap<i64, Entity>) -> String {
    let id = peer_id(peer);
    let Some(entity) = entities.get(&id) else {
        return format!("unknown | - | - | {id}");
    };
    let username = match entity {
        Entity::User(u) => u.username.as_deref(),
        Entity::Chat(enums::Chat::Channel(c)) => c.username.as_deref(),
        Entity::Chat(_) => None,
    };
    let handle = username
        .filter(|u| !u.is_empty())
        .map_or_else(|| "-".to_owned(), |u| format!("@{}", sanitize_name(u)));
    format!(
        "{} | {} | {handle} | {}",
        chatlist_kind(entity),
        chatlist_name(entity),
        match entity {
            Entity::Chat(enums::Chat::Empty(c)) => c.id,
            _ => entity.marked_id().unwrap_or(id),
        }
    )
}

fn chatlist_section(
    app: &App,
    heading: &str,
    peers: &[enums::Peer],
    entities: &HashMap<i64, Entity>,
) -> Vec<String> {
    let visible: Vec<&enums::Peer> = peers
        .iter()
        .filter(|p| {
            let id = peer_id(p);
            !entities.get(&id).map_or_else(
                || hidden_unknown_peer(app, Some(id)),
                |e| hidden_by_allowlist(app, e),
            )
        })
        .collect();
    let mut lines = vec![format!("{heading} ({}):", visible.len())];
    lines.extend(
        visible
            .iter()
            .map(|p| format!("- {}", chatlist_line(p, entities))),
    );
    if visible.len() < peers.len() {
        lines.push(format!(
            "({} more hidden by the chat allowlist)",
            peers.len() - visible.len()
        ));
    }
    lines
}

fn entities_by_id(chats: &[enums::Chat], users: &[enums::User]) -> HashMap<i64, Entity> {
    let mut map = HashMap::new();
    for c in chats {
        let e = Entity::Chat(c.clone());
        let id = e.marked_id().unwrap_or(match c {
            enums::Chat::Empty(c) => -c.id,
            _ => 0,
        });
        map.insert(id, e);
    }
    for u in users {
        if let enums::User::User(u) = u {
            map.insert(u.id, Entity::User(u.clone()));
        }
    }
    map
}

tool!(get_chatlist_invite, get_chatlist_invite_on, true);

async fn get_chatlist_invite_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "get_chatlist_invite";
    let link: String = args.get("link")?;
    let Some(slug) = parse_chatlist_slug(&link) else {
        return Ok("Error: link is not a valid shared folder slug or t.me/addlist link.".into());
    };
    let res = acc
        .client
        .invoke(&functions::chatlists::CheckChatlistInvite { slug })
        .await;
    Ok(match res {
        Ok(enums::chatlists::ChatlistInvite::Already(r)) => {
            let entities = entities_by_id(&r.chats, &r.users);
            let mut lines = vec![format!(
                "Shared folder already added (folder ID: {})",
                r.filter_id
            )];
            lines.extend(chatlist_section(
                app,
                "Already joined",
                &r.already_peers,
                &entities,
            ));
            lines.extend(chatlist_section(
                app,
                "Not joined yet",
                &r.missing_peers,
                &entities,
            ));
            lines.join("\n")
        }
        Ok(enums::chatlists::ChatlistInvite::ChatlistInvite(r)) => {
            let entities = entities_by_id(&r.chats, &r.users);
            let (title, _) = title_parts(&r.title);
            let mut lines = vec![format!(
                "Shared folder '{}' (not added yet)",
                sanitize_name(&title)
            )];
            lines.extend(chatlist_section(app, "Chats", &r.peers, &entities));
            lines.join("\n")
        }
        Ok(_) => reply(T, &Fail::Other),
        Err(e) => {
            let f = Fail::from(e);
            let slug_error = f
                .rpc()
                .map_or_else(String::new, |r| format!("{} {}", r.class_name, r.message))
                .to_uppercase()
                .replace('_', "");
            if slug_error.contains("INVITESLUG") {
                if slug_error.contains("EXPIRED") {
                    "Error: the shared folder invite has expired or was revoked.".into()
                } else {
                    "Error: the shared folder invite slug is invalid or empty.".into()
                }
            } else {
                reply(T, &f)
            }
        }
    })
}

// ---------------------------------------------------------------------------------------------
// export_folder_invite, join_folder_invite, leave_shared_folder.
// ---------------------------------------------------------------------------------------------

/// The shared folder with the given id.
fn input_chatlist(folder_id: i32) -> enums::InputChatlist {
    enums::InputChatlist::DialogFilter(Box::new(types::InputChatlistDialogFilter {
        filter_id: folder_id,
    }))
}

/// Whether a folder peer can be shared: groups and channels only.
fn shareable(p: &enums::InputPeer) -> bool {
    matches!(
        p,
        enums::InputPeer::Chat(_)
            | enums::InputPeer::Channel(_)
            | enums::InputPeer::ChannelFromMessage(_)
    )
}

/// The chats to put in a folder invite: those named (each must be a group or channel in
/// the folder), or every group and channel the folder includes that the chat policy does not
/// hide (`hidden` holds their ids). The second value counts the chats left out.
fn folder_invite_peers(
    include: &[enums::InputPeer],
    named: Option<&[i64]>,
    hidden: &HashSet<i64>,
) -> Result<(Vec<enums::InputPeer>, usize), String> {
    if let Some(named) = named {
        let mut peers = Vec::with_capacity(named.len());
        for id in named {
            let Some(p) = include.iter().find(|p| input_peer_id(p) == Some(*id)) else {
                return Err(format!(
                    "Error: chat {id} is not in this folder. Add it with add_chat_to_folder first."
                ));
            };
            if !shareable(p) {
                return Err(format!(
                    "Error: chat {id} cannot be shared: folder invites hold only groups and \
                     channels."
                ));
            }
            peers.push(p.clone());
        }
        return Ok((peers, 0));
    }
    let mut peers = Vec::new();
    let mut left_out = 0;
    for p in include {
        if !shareable(p) {
            continue;
        }
        if input_peer_id(p).is_some_and(|id| hidden.contains(&id)) {
            left_out += 1;
            continue;
        }
        peers.push(p.clone());
    }
    Ok((peers, left_out))
}

/// The ids of the folder's groups and channels that the chat policy hides.
async fn hidden_folder_chats(
    app: &App,
    acc: &Account,
    include: &[enums::InputPeer],
) -> HashSet<i64> {
    let mut hidden = HashSet::new();
    if !app.policy.has_chat_policy() {
        return hidden;
    }
    for p in include.iter().filter(|p| shareable(p)) {
        let Some(id) = input_peer_id(p) else {
            continue;
        };
        let hide = match resolve_peer(acc, p).await {
            Ok(entity) => hidden_by_allowlist(app, &entity),
            Err(_) => hidden_unknown_peer(app, Some(id)),
        };
        if hide {
            hidden.insert(id);
        }
    }
    hidden
}

/// A folder invite link as JSON.
fn folder_invite_record(invite: &enums::ExportedChatlistInvite) -> Value {
    let enums::ExportedChatlistInvite::ExportedChatlistInvite(i) = invite else {
        return Value::Null;
    };
    let mut m = Map::new();
    m.insert("url".into(), Value::from(i.url.as_str()));
    if !i.title.is_empty() {
        m.insert("title".into(), Value::from(sanitize_name(&i.title)));
    }
    m.insert("chats".into(), Value::from(i.peers.len()));
    m.insert("revoked".into(), Value::Bool(i.revoked));
    Value::Object(m)
}

/// The marked ids of the `chat_ids` argument, checked against the chat policy.
async fn named_chat_ids(
    app: &App,
    acc: &Account,
    tool: &str,
    args: &Args,
) -> Result<Option<Vec<i64>>, String> {
    let Some(Value::Array(items)) = args.raw("chat_ids") else {
        return Ok(None);
    };
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let target = check_arg(app, acc, tool, "chat_ids", item, false).await?;
        let entity = super::groups::resolve(app, acc, &target)
            .await
            .map_err(|f| reply(tool, &f))?;
        ids.push(
            entity
                .marked_id()
                .ok_or(Fail::Other)
                .map_err(|f| reply(tool, &f))?,
        );
    }
    Ok(Some(ids))
}

/// The filters a plain folder loses when it becomes a shared one, or why it cannot: shared
/// folders hold chosen chats only, without chat types, filters or excluded chats.
fn folder_shareable(folder: &Folder) -> Result<Vec<&'static str>, String> {
    let by_type = ["contacts", "non_contacts", "groups", "broadcasts", "bots"]
        .iter()
        .any(|n| folder.flag(n).unwrap_or(false));
    if by_type || !folder.exclude.is_empty() {
        return Err(
            "Error: only a folder of chosen chats can be shared. Remove its chat types \
             (contacts, groups, channels...) and excluded chats first."
                .to_owned(),
        );
    }
    Ok(["exclude_muted", "exclude_read", "exclude_archived"]
        .into_iter()
        .filter(|n| folder.flag(n).unwrap_or(false))
        .collect())
}

/// Saves `folder` as it is.
async fn put_folder(acc: &Account, folder: &Folder) -> Result<(), Fail> {
    acc.client
        .invoke(&functions::messages::UpdateDialogFilter {
            id: folder.id,
            filter: Some(folder.to_tl()?),
        })
        .await?;
    Ok(())
}

tool!(export_folder_invite, export_folder_invite_on, false);

async fn export_folder_invite_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "export_folder_invite";
    let folder_id: i64 = args.get("folder_id")?;
    let list_only: bool = args.get("list_only")?;
    let title = args
        .raw("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let named = match named_chat_ids(app, acc, T, args).await {
        Ok(n) => n,
        Err(text) => return Ok(text),
    };
    let folder = match load_folder(acc, folder_id).await {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(not_found(folder_id)),
        Err(f) => return Ok(reply(T, &f)),
    };
    let chatlist = input_chatlist(folder.id);
    if list_only {
        if !folder.shared {
            return Ok(format!(
                "Folder '{}' (ID {folder_id}) is not shared: it has no invite links.",
                sanitize_name(&folder.title)
            ));
        }
        let res = acc
            .client
            .invoke(&functions::chatlists::GetExportedInvites { chatlist })
            .await;
        return Ok(match res {
            Ok(enums::chatlists::ExportedInvites::ExportedInvites(r)) => {
                let invites: Vec<Value> = r.invites.iter().map(folder_invite_record).collect();
                tg_core::json::dumps_indent2(&serde_json::json!({
                    "folder_id": folder_id,
                    "title": sanitize_name(&folder.title),
                    "invites": invites,
                }))
                .unwrap_or_default()
            }
            Ok(_) => reply(T, &Fail::Other),
            Err(e) => reply(T, &Fail::from(e)),
        });
    }
    let hidden = if named.is_some() {
        HashSet::new()
    } else {
        hidden_folder_chats(app, acc, &folder.include).await
    };
    let (peers, left_out) = match folder_invite_peers(&folder.include, named.as_deref(), &hidden) {
        Ok(p) => p,
        Err(m) => return Ok(tg_core::errors::validation_refusal(T, &m)),
    };
    if peers.is_empty() {
        return Ok(tg_core::errors::validation_refusal(
            T,
            "Error: the folder has no groups or channels to share.",
        ));
    }
    let count = peers.len();
    // Telegram shares only chat-list folders: a plain folder made of chosen chats is turned
    // into one first (and back again if the link cannot be made).
    let mut dropped = Vec::new();
    let converted = if folder.shared {
        None
    } else {
        dropped = match folder_shareable(&folder) {
            Ok(d) => d,
            Err(why) => return Ok(tg_core::errors::validation_refusal(T, &why)),
        };
        let mut shared = folder.clone();
        shared.shared = true;
        if let Err(f) = put_folder(acc, &shared).await {
            return Ok(reply(T, &f));
        }
        Some(folder.clone())
    };
    let res = acc
        .client
        .invoke(&functions::chatlists::ExportChatlistInvite {
            chatlist,
            title,
            peers,
        })
        .await;
    if res.is_err()
        && let Some(original) = &converted
        && let Err(f) = put_folder(acc, original).await
    {
        tracing::warn!(folder_id, error = ?f, "could not turn the folder back after a failed share");
    }
    Ok(match res {
        Ok(enums::chatlists::ExportedChatlistInvite::ExportedChatlistInvite(r)) => {
            let url = match &r.invite {
                enums::ExportedChatlistInvite::ExportedChatlistInvite(i) => i.url.clone(),
                _ => String::new(),
            };
            let mut text = format!(
                "Invite link for folder '{}' (ID {folder_id}): {url} ({count} chats).",
                sanitize_name(&folder.title)
            );
            if left_out > 0 {
                let _ = write!(text, " {left_out} chats left out by the chat policy.");
            }
            if !dropped.is_empty() {
                let _ = write!(
                    text,
                    " The folder is now shared, which dropped its filters: {}.",
                    dropped.join(", ")
                );
            }
            text
        }
        Ok(_) => reply(T, &Fail::Other),
        Err(e) => reply(T, &Fail::from(e)),
    })
}

/// The chats of a folder invite to join: the invite's missing chats, without those the chat
/// policy hides, narrowed to `named` (marked ids) when given. The second value counts the
/// chats the policy left out.
fn chatlist_peers_to_join(
    app: &App,
    candidates: &[enums::Peer],
    entities: &HashMap<i64, Entity>,
    named: Option<&[i64]>,
) -> Result<(Vec<enums::InputPeer>, usize), String> {
    if let Some(named) = named
        && let Some(id) = named
            .iter()
            .find(|id| !candidates.iter().any(|p| peer_id(p) == **id))
    {
        return Err(format!(
            "Error: chat {id} is not among the chats this invite adds (see get_chatlist_invite)."
        ));
    }
    let mut peers = Vec::new();
    let mut left_out = 0;
    for p in candidates {
        let id = peer_id(p);
        if named.is_some_and(|n| !n.contains(&id)) {
            continue;
        }
        match entities.get(&id) {
            Some(e) if hidden_by_allowlist(app, e) => left_out += 1,
            Some(e) => {
                if let Some(input) = e.input_peer() {
                    peers.push(input);
                }
            }
            None => left_out += 1,
        }
    }
    Ok((peers, left_out))
}

tool!(join_folder_invite, join_folder_invite_on, false);

async fn join_folder_invite_on(app: &App, acc: &Account, args: &Args) -> Result<String, ToolError> {
    const T: &str = "join_folder_invite";
    let link: String = args.get("link")?;
    let Some(slug) = parse_chatlist_slug(&link) else {
        return Ok("Error: link is not a valid shared folder slug or t.me/addlist link.".into());
    };
    let named = match named_chat_ids(app, acc, T, args).await {
        Ok(n) => n,
        Err(text) => return Ok(text),
    };
    let invite = match acc
        .client
        .invoke(&functions::chatlists::CheckChatlistInvite { slug: slug.clone() })
        .await
    {
        Ok(i) => i,
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    };
    let (heading, candidates, entities) = match &invite {
        enums::chatlists::ChatlistInvite::ChatlistInvite(r) => {
            let (title, _) = title_parts(&r.title);
            (
                format!("Joined shared folder '{}'", sanitize_name(&title)),
                &r.peers,
                entities_by_id(&r.chats, &r.users),
            )
        }
        enums::chatlists::ChatlistInvite::Already(r) => (
            format!("Updated shared folder {}", r.filter_id),
            &r.missing_peers,
            entities_by_id(&r.chats, &r.users),
        ),
        _ => return Ok(reply(T, &Fail::Other)),
    };
    if candidates.is_empty() {
        return Ok("You already have this shared folder and all of its chats.".into());
    }
    let (peers, left_out) =
        match chatlist_peers_to_join(app, candidates, &entities, named.as_deref()) {
            Ok(p) => p,
            Err(m) => return Ok(tg_core::errors::validation_refusal(T, &m)),
        };
    if peers.is_empty() {
        return Ok(tg_core::errors::validation_refusal(
            T,
            "Error: no chat of this invite can be joined under the chat policy.",
        ));
    }
    let count = peers.len();
    match acc
        .client
        .invoke(&functions::chatlists::JoinChatlistInvite { slug, peers })
        .await
    {
        Ok(updates) => acc.client.feed_own_updates(&updates),
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    }
    let mut text = format!("{heading}: {count} chats added.");
    if left_out > 0 {
        let _ = write!(text, " {left_out} chats left out by the chat policy.");
    }
    Ok(text)
}

tool!(leave_shared_folder, leave_shared_folder_on, false);

async fn leave_shared_folder_on(
    app: &App,
    acc: &Account,
    args: &Args,
) -> Result<String, ToolError> {
    const T: &str = "leave_shared_folder";
    let folder_id: i64 = args.get("folder_id")?;
    let leave_chats: bool = args.get("leave_chats")?;
    let folder = match load_folder(acc, folder_id).await {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(not_found(folder_id)),
        Err(f) => return Ok(reply(T, &f)),
    };
    if !folder.shared {
        return Ok(tg_core::errors::validation_refusal(
            T,
            &format!(
                "Error: folder {folder_id} is not a shared folder; use delete_folder to remove it."
            ),
        ));
    }
    let chatlist = input_chatlist(folder.id);
    let mut peers = Vec::new();
    let mut kept = 0;
    if leave_chats {
        let suggested = match acc
            .client
            .invoke(&functions::chatlists::GetLeaveChatlistSuggestions {
                chatlist: chatlist.clone(),
            })
            .await
        {
            Ok(s) => s,
            Err(e) => return Ok(reply(T, &Fail::from(e))),
        };
        for p in &suggested {
            let id = peer_id(p);
            let Ok(input) = acc.client.get_input_entity(PeerRef::Id(id)).await else {
                kept += 1;
                continue;
            };
            // A chat the policy blocks is left alone.
            let blocked = match resolve_peer(acc, &input).await {
                Ok(e) => app
                    .policy
                    .is_blocked(Some(ChatIdent::Int(id)), Some(&core_entity(&e))),
                Err(_) => app.policy.is_blocked(Some(ChatIdent::Int(id)), None),
            };
            if blocked {
                kept += 1;
            } else {
                peers.push(input);
            }
        }
    }
    let left = peers.len();
    match acc
        .client
        .invoke(&functions::chatlists::LeaveChatlist { chatlist, peers })
        .await
    {
        Ok(updates) => acc.client.feed_own_updates(&updates),
        Err(e) => return Ok(reply(T, &Fail::from(e))),
    }
    let mut text = format!(
        "Left shared folder '{}' (ID {folder_id}).",
        sanitize_name(&folder.title)
    );
    if leave_chats {
        let _ = write!(text, " Also left {left} of its chats.");
        if kept > 0 {
            let _ = write!(text, " {kept} chats were kept (chat policy or not found).");
        }
    }
    Ok(text)
}

#[cfg(test)]
mod folder_invite_tests {
    use super::*;
    use crate::runtime::Accounts;
    use crate::tools::test_users::{basic_chat, channel, user};

    fn app(blocked: &str) -> App {
        let blocked = blocked.to_owned();
        App::from_env(Accounts::default(), move |k| match k {
            "TELEGRAM_BLOCKED_CHAT_IDS" => Some(blocked.clone()),
            "TELEGRAM_ALIASES_FILE" => Some("/nonexistent/aliases.json".to_owned()),
            _ => None,
        })
    }

    fn chat_peer(id: i64) -> enums::InputPeer {
        enums::InputPeer::Chat(Box::new(types::InputPeerChat { chat_id: id }))
    }

    fn channel_peer(id: i64) -> enums::InputPeer {
        enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
            channel_id: id,
            access_hash: 1,
        }))
    }

    fn user_peer(id: i64) -> enums::InputPeer {
        enums::InputPeer::User(Box::new(types::InputPeerUser {
            user_id: id,
            access_hash: 1,
        }))
    }

    #[test]
    fn folder_invite_chats() {
        let include = vec![chat_peer(5), user_peer(7), channel_peer(11), chat_peer(6)];
        let none = HashSet::new();
        let (peers, left_out) = folder_invite_peers(&include, None, &none).unwrap();
        assert_eq!(peers, vec![chat_peer(5), channel_peer(11), chat_peer(6)]);
        assert_eq!(left_out, 0);
        let hidden = HashSet::from([-6]);
        let (peers, left_out) = folder_invite_peers(&include, None, &hidden).unwrap();
        assert_eq!(peers, vec![chat_peer(5), channel_peer(11)]);
        assert_eq!(left_out, 1);
        let (peers, _) = folder_invite_peers(&include, Some(&[-1_000_000_000_011]), &none).unwrap();
        assert_eq!(peers, vec![channel_peer(11)]);
        assert!(
            folder_invite_peers(&include, Some(&[7]), &none)
                .unwrap_err()
                .contains("only groups and")
        );
        assert!(
            folder_invite_peers(&include, Some(&[-99]), &none)
                .unwrap_err()
                .contains("not in this folder")
        );
        assert_eq!(
            input_chatlist(4),
            enums::InputChatlist::DialogFilter(Box::new(types::InputChatlistDialogFilter {
                filter_id: 4
            }))
        );
    }

    #[test]
    fn folder_invite_links() {
        let invite = enums::ExportedChatlistInvite::ExportedChatlistInvite(Box::new(
            types::ExportedChatlistInvite {
                revoked: false,
                title: "Work".into(),
                url: "https://t.me/addlist/abc".into(),
                peers: vec![enums::Peer::Chat(Box::new(types::PeerChat { chat_id: 5 }))],
            },
        ));
        assert_eq!(
            folder_invite_record(&invite),
            serde_json::json!({
                "url": "https://t.me/addlist/abc",
                "title": "Work",
                "chats": 1,
                "revoked": false,
            })
        );
    }

    #[test]
    fn chats_to_join() {
        let peers = vec![
            enums::Peer::Chat(Box::new(types::PeerChat { chat_id: 5 })),
            enums::Peer::Channel(Box::new(types::PeerChannel { channel_id: 11 })),
            enums::Peer::Channel(Box::new(types::PeerChannel { channel_id: 12 })),
            enums::Peer::Chat(Box::new(types::PeerChat { chat_id: 99 })),
        ];
        let entities = entities_by_id(
            &[
                basic_chat(5, "Group"),
                channel(11, "News", Some("news"), false),
                channel(12, "Blocked", None, true),
            ],
            &[enums::User::User(Box::new(user(1, "Ann", None)))],
        );
        let (join, left_out) =
            chatlist_peers_to_join(&app("-1000000000012"), &peers, &entities, None).unwrap();
        assert_eq!(join, vec![chat_peer(5), channel_peer_hash(11)]);
        // The blocked channel and the chat Telegram sent no object for.
        assert_eq!(left_out, 2);
        let (join, _) = chatlist_peers_to_join(&app(""), &peers, &entities, Some(&[-5])).unwrap();
        assert_eq!(join, vec![chat_peer(5)]);
        assert!(chatlist_peers_to_join(&app(""), &peers, &entities, Some(&[-6])).is_err());
    }

    fn channel_peer_hash(id: i64) -> enums::InputPeer {
        enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
            channel_id: id,
            access_hash: id * 3,
        }))
    }

    #[tokio::test]
    async fn blocked_chats_are_refused() {
        let app = std::sync::Arc::new(app("-5"));
        let mut reg = ToolRegistry::<App>::new();
        register(&mut reg).unwrap();
        let wrapped = crate::app::with_call_scope(&reg);
        for (tool, call) in [
            (
                "export_folder_invite",
                serde_json::json!({"folder_id": 2, "chat_ids": [6, -5]}),
            ),
            (
                "join_folder_invite",
                serde_json::json!({"link": "abc", "chat_ids": [-5]}),
            ),
        ] {
            let handler = wrapped.get(tool).unwrap();
            let ctx = ToolContext::new(std::sync::Arc::clone(&app), tool);
            let Value::Object(map) = call else {
                panic!("not an object")
            };
            let out = handler.call(ctx, Args::from_validated(map)).await.unwrap();
            assert!(
                matches!(&out, tg_mcp::ToolOutput::Error(t) if t.contains("TELEGRAM_BLOCKED_CHAT_IDS")),
                "{tool}: {out:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn canonical_json_sorts_and_escapes() {
        let v = serde_json::json!({"b": [1, true, null], "a": "é😀\n\u{7f}"});
        assert_eq!(
            canonical_json(&v),
            "{\"a\": \"\\u00e9\\ud83d\\ude00\\n\u{7f}\", \"b\": [1, true, null]}"
        );
    }

    #[test]
    fn only_folders_of_chosen_chats_can_be_shared() {
        let mut folder = Folder {
            shared: false,
            has_my_invites: false,
            id: 6,
            title: "Team".into(),
            entities: Vec::new(),
            emoticon: None,
            color: None,
            flags: [Some(false); 9],
            pinned: Vec::new(),
            include: vec![enums::InputPeer::Chat(Box::new(types::InputPeerChat {
                chat_id: 5,
            }))],
            exclude: Vec::new(),
        };
        assert_eq!(folder_shareable(&folder), Ok(Vec::new()));
        // Filters are dropped; the title animation flag is kept.
        folder.flags[7] = Some(true);
        folder.flags[8] = Some(true);
        assert_eq!(folder_shareable(&folder), Ok(vec!["exclude_archived"]));
        folder.flags[2] = Some(true);
        assert!(
            folder_shareable(&folder)
                .unwrap_err()
                .contains("chosen chats")
        );
        folder.flags[2] = Some(false);
        folder.exclude = folder.include.clone();
        assert!(folder_shareable(&folder).is_err());
        // Shared, it is sent as a chat-list folder.
        folder.exclude.clear();
        folder.shared = true;
        assert!(matches!(
            folder.to_tl(),
            Ok(enums::DialogFilter::Chatlist(_))
        ));
    }

    #[test]
    fn folder_revision_matches_reference() {
        let folder = Folder {
            shared: false,
            has_my_invites: false,
            id: 2,
            title: "Work \u{1f600}".into(),
            entities: vec![enums::MessageEntity::Bold(Box::new(
                types::MessageEntityBold {
                    offset: 0,
                    length: 4,
                },
            ))],
            emoticon: None,
            color: None,
            flags: [
                Some(true),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
            ],
            pinned: Vec::new(),
            include: vec![
                enums::InputPeer::User(Box::new(types::InputPeerUser {
                    user_id: 5,
                    access_hash: 1,
                })),
                enums::InputPeer::Channel(Box::new(types::InputPeerChannel {
                    channel_id: 123,
                    access_hash: 1,
                })),
            ],
            exclude: Vec::new(),
        };
        assert_eq!(
            folder.revision(None).ok().as_deref(),
            Some("78147fa3a67086be26fb69abe075887aaec512d6051646fb4ac217bca0da20a5")
        );
    }

    #[test]
    fn chatlist_slugs() {
        assert_eq!(parse_chatlist_slug("abc_D-1").as_deref(), Some("abc_D-1"));
        assert_eq!(
            parse_chatlist_slug(" https://t.me/addlist/xYz/?a=1 ").as_deref(),
            Some("xYz")
        );
        assert_eq!(
            parse_chatlist_slug("HTTP://WWW.Telegram.ME/addlist/q").as_deref(),
            Some("q")
        );
        assert_eq!(
            parse_chatlist_slug("tg://addlist?slug=s1&x=2").as_deref(),
            Some("s1")
        );
        assert_eq!(parse_chatlist_slug("tg://addlist?slug="), None);
        assert_eq!(parse_chatlist_slug("t.me/joinchat/abc"), None);
        assert_eq!(parse_chatlist_slug(""), None);
    }

    #[test]
    fn set_order() {
        // {2, 9} iterates as 9, 2; {2, 3, 4} comes out sorted.
        let s = IterSet::from_iter([2, 9]);
        assert_eq!(s.iter().collect::<Vec<_>>(), vec![9, 2]);
        let d = IterSet::from_iter([2, 3, 4, 10]).difference(&IterSet::from_iter([10]));
        assert_eq!(d, vec![2, 3, 4]);
        let e = || IterSet::from_iter([2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 40, 77]);
        assert_eq!(
            e().difference(&IterSet::from_iter([2])),
            vec![3, 4, 5, 6, 7, 8, 9, 10, 11, 40, 77]
        );
        assert_eq!(
            e().difference(&IterSet::from_iter([2, 3, 4, 5])),
            vec![6, 7, 8, 9, 10, 11, 40, 77]
        );
        assert_eq!(
            IterSet::from_iter([100, 3, 37, 12]).difference(&IterSet::from_iter([3])),
            vec![100, 12, 37]
        );
    }
}
