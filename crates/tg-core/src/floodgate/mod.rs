//! Flood prevention: proactive rate-limit gate and reactive circuit breaker.
//!
//! Two layers guard the account behind the server:
//!
//! 1. [`RateLimitGate`]: a sliding-window bucket per (account, category), checked before the
//!    call. A deferral turns into a rate-limit reply instead of an RPC, so the client
//!    reschedules and the account stays out of the multi-hour ban zone.
//! 2. [`FloodCircuitBreaker`]: repeated real flood waits on one (tool, account) suspend the
//!    pair instead of hammering a half-limited endpoint.
//!
//! [`Floodgate`] wires both together the way the tool wrapper uses them.
//!
//! Each bucket keeps the timestamps of recent calls; a call is admitted when the window holds
//! fewer than its limit, otherwise the caller gets the time until enough old entries expire,
//! plus a little jitter. The breaker is a three-state machine: closed, open for a cooldown after
//! repeated flood waits, then half-open with a single trial call.

mod breaker;
mod clock;
mod error;
mod gate;
mod limiter;

pub use breaker::{
    BreakerState, DEFAULT_COOLDOWN_SECONDS, DEFAULT_FLOOD_THRESHOLD, FloodCircuitBreaker,
};
pub use clock::{Clock, Jitter, ManualClock, NoJitter, SplitMixJitter, SystemClock};
pub use error::{FloodgateError, RateLimitKind, RateLimited};
pub use gate::{
    ADMIN_ACTION_SPEC, CHANNEL_LIFECYCLE_SPEC, CategorySnapshot, DEFAULT_SPEC,
    DIALOG_PAGE_MAX_CALLS, DIALOG_PAGE_SPEC, DIALOG_SWEEP_MAX_CALLS, DIALOG_SWEEP_SPEC,
    DIALOGS_SPEC, GateConfig, GateSnapshot, HISTORY_SPEC, PeerSnapshot, RateLimitGate,
    SEND_PEER_CHANNEL_SPEC, SEND_PEER_CHAT_SPEC, SEND_PEER_USER_SPEC, SEND_SPEC,
    TRANSIENT_FLOOD_WAIT_MAX_SEC,
};
pub use limiter::{RateLimitSpec, ResolveRateLimiter};

use std::sync::Arc;

use crate::account::canonical_account_label;
use crate::strconv::{format_fixed, lower, strip};

/// The breaker operation that guards live username resolution.
pub const RESOLVE_USERNAME_OPERATION: &str = "resolve_username";

/// Gate category for uncached username lookups.
pub const RESOLVE_GUARD_CATEGORY: &str = "resolve_guard";

/// `resolve_guard`: 20 per minute and 60 per hour (`auth.resolveUsername` escalates to
/// 15-18 hour bans).
pub const RESOLVE_GUARD_SPEC: RateLimitSpec =
    RateLimitSpec::new(20, 60.0).with_sustained(60, 3600.0);

/// Prefix of the reply to a real Telegram flood wait.
pub const FLOOD_WAIT_REPLY_PREFIX: &str = "Rate limit exceeded (FloodWait)";

/// Tool name to gate category.
/// Sorted by tool name. Tools not listed use `default`.
const TOOL_CATEGORIES: &[(&str, &str)] = &[
    ("ban_user", "admin_action"),
    ("block_user", "admin_action"),
    ("clear_draft", "send"),
    ("create_channel", "channel_lifecycle"),
    ("create_forum_topic", "admin_action"),
    ("create_group", "channel_lifecycle"),
    ("create_poll", "send"),
    ("delete_chat_history", "channel_lifecycle"),
    ("delete_chat_photo", "admin_action"),
    ("delete_forum_topic", "admin_action"),
    ("delete_invite_link", "admin_action"),
    ("delete_message", "send"),
    ("delete_messages_bulk", "send"),
    ("delete_scheduled_message", "history"),
    ("delete_stories", "send"),
    ("demote_admin", "admin_action"),
    ("edit_admin_rights", "admin_action"),
    ("edit_chat_about", "admin_action"),
    ("edit_chat_photo", "admin_action"),
    ("edit_chat_title", "admin_action"),
    ("edit_forum_topic", "admin_action"),
    ("edit_invite_link", "admin_action"),
    ("edit_message", "send"),
    ("edit_story", "send"),
    ("export_chat_invite", "admin_action"),
    ("export_folder_invite", "admin_action"),
    ("export_unread_messages", "history"),
    ("forward_message", "send"),
    ("forward_messages", "send"),
    ("get_history", "history"),
    ("get_media_counts", "history"),
    ("get_message_context", "history"),
    ("get_message_reactions", "history"),
    ("get_message_read_by", "history"),
    ("get_message_read_time", "history"),
    ("get_message_views", "history"),
    ("get_messages", "history"),
    ("get_messages_after", "history"),
    ("get_messages_after_batch", "history"),
    ("get_pinned_messages", "history"),
    ("get_poll_results", "history"),
    ("get_post_comments", "history"),
    ("get_saved_history", "history"),
    ("get_scheduled_messages", "history"),
    ("get_stories", "history"),
    ("get_story", "history"),
    ("get_story_viewers", "history"),
    ("get_unread_mentions", "history"),
    ("get_unread_reactions", "history"),
    ("handle_join_requests", "admin_action"),
    ("import_chat_invite", "channel_lifecycle"),
    ("invite_to_group", "admin_action"),
    ("join_chat_by_link", "channel_lifecycle"),
    ("join_folder_invite", "channel_lifecycle"),
    ("leave_chat", "channel_lifecycle"),
    ("leave_shared_folder", "channel_lifecycle"),
    ("list_calls", "history"),
    ("list_inline_buttons", "history"),
    ("list_messages", "history"),
    ("list_saved_dialogs", "history"),
    ("list_saved_tags", "history"),
    ("mark_as_read", "send"),
    ("mark_messages_read", "send"),
    ("mark_stories_read", "send"),
    ("pin_message", "send"),
    ("pin_stories", "send"),
    ("post_story", "send"),
    ("press_inline_button", "send"),
    ("promote_admin", "admin_action"),
    ("react_to_story", "send"),
    ("remove_reaction", "send"),
    ("remove_user", "admin_action"),
    ("reply_to_message", "send"),
    ("report_spam", "admin_action"),
    ("reschedule_message", "send"),
    ("resolve_username", "resolve_guard"),
    ("save_draft", "send"),
    ("search_messages", "history"),
    ("search_public_chats", "resolve_guard"),
    ("send_album", "send"),
    ("send_contact", "send"),
    ("send_dice", "send"),
    ("send_file", "send"),
    ("send_gif", "send"),
    ("send_location", "send"),
    ("send_message", "send"),
    ("send_reaction", "send"),
    ("send_scheduled_message", "send"),
    ("send_scheduled_now", "send"),
    ("send_sticker", "send"),
    ("send_typing", "send"),
    ("send_voice", "send"),
    ("set_auto_delete", "admin_action"),
    ("set_bot_commands", "admin_action"),
    ("set_default_chat_permissions", "admin_action"),
    ("set_default_send_as", "admin_action"),
    ("set_privacy_settings", "admin_action"),
    ("set_username", "admin_action"),
    ("subscribe_public_channel", "channel_lifecycle"),
    ("terminate_session", "admin_action"),
    ("toggle_slow_mode", "admin_action"),
    ("translate_messages", "history"),
    ("unban_user", "admin_action"),
    ("unblock_user", "admin_action"),
    ("unpin_all_messages", "send"),
    ("unpin_message", "send"),
    ("upgrade_group_to_supergroup", "channel_lifecycle"),
    ("upload_file", "send"),
    ("vote_poll", "send"),
];

/// Gate category of a tool; tools without a declared category use `default`.
#[must_use]
pub fn category_for_tool(tool: &str) -> &'static str {
    TOOL_CATEGORIES
        .binary_search_by_key(&tool, |&(name, _)| name)
        .ok()
        .and_then(|i| TOOL_CATEGORIES.get(i))
        .map_or("default", |&(_, category)| category)
}

/// Every tool with a declared category, sorted by name.
#[must_use]
pub fn tool_categories() -> &'static [(&'static str, &'static str)] {
    TOOL_CATEGORIES
}

/// `TELEGRAM_FLOODGATE`: `0/false/no/off` disables the floodgate; unset, empty,
/// `1/true/yes/on` and anything unrecognised keep it on.
#[must_use]
pub fn floodgate_enabled_from_env(raw: Option<&str>) -> bool {
    let value = lower(strip(raw.unwrap_or("1")));
    if matches!(value.as_str(), "0" | "false" | "no" | "off") {
        return false;
    }
    if !matches!(value.as_str(), "" | "1" | "true" | "yes" | "on") {
        tracing::warn!("Invalid TELEGRAM_FLOODGATE value; keeping the floodgate enabled");
    }
    true
}

/// Start of [`rate_limited_message`].
pub const RATE_LIMITED_PREFIX: &str = "Rate limit exceeded (FloodGate)";

/// The reply returned instead of running a deferred tool, in the shape clients already honour
/// for real flood waits: `S` is whole seconds below 90 and minutes with one decimal above.
#[must_use]
pub fn rate_limited_message(tool: &str, retry_after: f64) -> String {
    let wait_clause = if retry_after < 90.0 {
        format!("{} seconds", format_fixed(retry_after, 0))
    } else {
        format!("{} minutes", format_fixed(retry_after / 60.0, 1))
    };
    let code = crc32fast::hash(tool.as_bytes()) % 1000;
    format!(
        "{RATE_LIMITED_PREFIX}: local pacing requires waiting {wait_clause} \
         before repeating {tool}. Do NOT retry immediately (code: FLOODGATE-ERR-{code:03})."
    )
}

/// A tool call the floodgate holds back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Deferral {
    /// Seconds to wait.
    pub seconds: f64,
    /// True when the breaker suspended the pair (nothing was granted, so the caller must not
    /// settle it as a success); false for a gate deferral.
    pub suspended: bool,
}

/// The gate and the breaker as one per-server object. Share it behind a mutex; no method
/// awaits.
#[derive(Debug)]
pub struct Floodgate {
    enabled: bool,
    gate: Option<RateLimitGate>,
    breaker: FloodCircuitBreaker,
}

impl Floodgate {
    /// A floodgate on the system clock with random jitter.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self::with_sources(
            enabled,
            Arc::new(SystemClock::new()),
            Box::new(SplitMixJitter::from_entropy()),
        )
    }

    /// A floodgate whose gate and breaker read the same injected clock.
    #[must_use]
    pub fn with_sources(enabled: bool, clock: Arc<dyn Clock>, jitter: Box<dyn Jitter>) -> Self {
        let config = GateConfig {
            category_limits: vec![(RESOLVE_GUARD_CATEGORY.to_owned(), RESOLVE_GUARD_SPEC)],
            flood_backoff: true,
            ..GateConfig::default()
        };
        // The built-in specs are valid, so this cannot fail; if it ever did, the floodgate
        // fails open and lets every call through.
        let gate = RateLimitGate::with_sources(config, Box::new(clock.clone()), jitter).ok();
        Self {
            enabled,
            gate,
            breaker: FloodCircuitBreaker::new(
                DEFAULT_FLOOD_THRESHOLD,
                DEFAULT_COOLDOWN_SECONDS,
                Box::new(clock),
            ),
        }
    }

    /// Whether the floodgate is on.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The gate (for snapshots and resets).
    pub fn gate_mut(&mut self) -> Option<&mut RateLimitGate> {
        self.gate.as_mut()
    }

    /// The breaker (for resets).
    pub fn breaker_mut(&mut self) -> &mut FloodCircuitBreaker {
        &mut self.breaker
    }

    /// Whether to hold back `tool` for `label`.
    ///
    /// The breaker is asked first, so no gate slot is burned while the pair is suspended;
    /// then one slot of the tool's category is reserved. Any internal failure lets the call
    /// through. After a gate deferral (not a suspension) the caller must
    /// [`settle`](Self::settle) the call as not flooded, which releases a trial the breaker
    /// may have just granted; [`Floodgate::admit`] does both.
    pub fn defer(&mut self, tool: &str, label: &str) -> Option<Deferral> {
        if !self.enabled {
            return None;
        }
        let label = canonical_account_label(label);
        if let Err(suspended) = self.breaker.check(tool, Some(&label)) {
            return Some(Deferral {
                seconds: suspended.retry_after_sec,
                suspended: true,
            });
        }
        let gate = self.gate.as_mut()?;
        match gate.try_acquire(&label, category_for_tool(tool), 1, None) {
            Ok(wait) if wait != 0.0 => Some(Deferral {
                seconds: wait,
                suspended: false,
            }),
            Ok(_) => None,
            Err(_) => {
                tracing::warn!("Floodgate check failed; letting the tool call through.");
                None
            }
        }
    }

    /// Admission for one tool call: `Some(reply)` when the call must not run. A gate deferral
    /// is settled as not flooded before returning.
    pub fn admit(&mut self, tool: &str, label: &str) -> Option<String> {
        let deferral = self.defer(tool, label)?;
        tracing::warn!("Floodgate defers the tool call; returning a rate-limit reply.");
        if !deferral.suspended {
            self.settle(tool, Some(label), false);
        }
        Some(rate_limited_message(tool, deferral.seconds))
    }

    /// After a call, a completion that did not hit a real flood wait releases the breaker
    /// trial and clears the flood count. Success is decided by the `flooded` flag of this
    /// call, never by the result text.
    pub fn settle(&mut self, tool: &str, label: Option<&str>, flooded: bool) {
        let Some(label) = label.filter(|l| !l.is_empty()) else {
            return;
        };
        if !self.enabled || flooded {
            return;
        }
        self.breaker.record_success(tool, Some(label));
    }

    /// Feeds a real flood wait into the gate backoff and
    /// the tool's breaker. When the request that flooded was `contacts.resolveUsername` and
    /// the tool is not `resolve_username` itself, the `resolve_username` breaker is charged
    /// too. The caller marks the call as flooded for [`settle`](Self::settle) regardless.
    pub fn report_flood(
        &mut self,
        tool: &str,
        label: Option<&str>,
        seconds: f64,
        resolve_username_request: bool,
    ) {
        if !self.enabled {
            return;
        }
        let Some(label) = label.filter(|l| !l.is_empty()) else {
            return;
        };
        if let Some(gate) = self.gate.as_mut() {
            gate.note_flood(label, Some(seconds));
        }
        self.breaker.record_flood(tool, Some(label), Some(seconds));
        if resolve_username_request && tool != RESOLVE_USERNAME_OPERATION {
            self.breaker
                .record_flood(RESOLVE_USERNAME_OPERATION, Some(label), Some(seconds));
        }
    }

    /// Guard for username resolution, charged only for uncached lookups.
    ///
    /// # Errors
    /// [`RateLimited`] when the `resolve_username` breaker is open or the `resolve_guard`
    /// bucket is full.
    pub fn check_resolve_guard(&mut self, label: Option<&str>) -> Result<(), RateLimited> {
        if !self.enabled {
            return Ok(());
        }
        let Some(label) = label.filter(|l| !l.is_empty()) else {
            return Ok(());
        };
        self.breaker
            .check(RESOLVE_USERNAME_OPERATION, Some(label))?;
        let Some(gate) = self.gate.as_mut() else {
            return Ok(());
        };
        match gate.try_acquire(label, RESOLVE_GUARD_CATEGORY, 1, None) {
            Ok(wait) if wait != 0.0 => Err(RateLimited::gate(label, RESOLVE_GUARD_CATEGORY, wait)),
            _ => Ok(()),
        }
    }

    /// Reserves one slot of `category` for a single RPC of a
    /// multi-RPC tool, without the breaker. `None` when the floodgate is off or there is no
    /// account; otherwise the wait (`0.0` means admitted).
    pub fn budget_admission(&mut self, account: Option<&str>, category: &str) -> Option<f64> {
        if !self.enabled {
            return None;
        }
        let label = canonical_account_label(account?);
        self.gate
            .as_mut()?
            .try_acquire(&label, category, 1, None)
            .ok()
    }
}

/// What one account's run of a fanned-out tool returned.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolOutput<T> {
    /// A text result.
    Text(String),
    /// One non-text content item (an image, for example).
    Item(T),
    /// A list of content items.
    Items(Vec<T>),
}

/// One account's outcome in a multi-account fan-out.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountOutcome<T> {
    /// Canonical account label.
    pub label: String,
    /// What the tool returned (a failure carries its error text).
    pub output: ToolOutput<T>,
    /// True when the tool raised a tool error; deferrals and rate limits are not failures.
    pub failed: bool,
}

/// An element of a mixed fan-out result.
#[derive(Debug, Clone, PartialEq)]
pub enum FanOutItem<T> {
    /// Text (a `[label]` header or a text result).
    Text(String),
    /// A content item.
    Item(T),
}

/// The combined result of a read-only tool fanned out over every account.
#[derive(Debug, Clone, PartialEq)]
pub enum FanOut<T> {
    /// Every result was text: `"[label]\nresult"` blocks joined by blank lines.
    Text(String),
    /// Mixed content: a `[label]` text before each account's items.
    Items(Vec<FanOutItem<T>>),
    /// Every account failed; the joined text becomes the tool error.
    AllFailed(String),
}

fn joined_text<T>(outcomes: &[AccountOutcome<T>]) -> Option<String> {
    let mut parts = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        let ToolOutput::Text(text) = &outcome.output else {
            return None;
        };
        parts.push(format!("[{}]\n{text}", outcome.label));
    }
    Some(parts.join("\n\n"))
}

/// Combines the outcomes of a call run on several accounts (in account order).
#[must_use]
pub fn combine_fan_out<T>(outcomes: Vec<AccountOutcome<T>>) -> FanOut<T> {
    if outcomes.iter().all(|o| o.failed) {
        // Failed outcomes always carry text.
        return FanOut::AllFailed(joined_text(&outcomes).unwrap_or_default());
    }
    if let Some(text) = joined_text(&outcomes) {
        return FanOut::Text(text);
    }
    let mut items = Vec::new();
    for outcome in outcomes {
        items.push(FanOutItem::Text(format!("[{}]", outcome.label)));
        match outcome.output {
            ToolOutput::Text(text) => items.push(FanOutItem::Text(text)),
            ToolOutput::Item(item) => items.push(FanOutItem::Item(item)),
            ToolOutput::Items(list) => items.extend(list.into_iter().map(FanOutItem::Item)),
        }
    }
    FanOut::Items(items)
}

#[cfg(test)]
mod tests;
