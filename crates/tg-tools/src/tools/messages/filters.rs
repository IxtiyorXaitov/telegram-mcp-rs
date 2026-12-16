//! Argument helpers of the message search tools: media filters, date bounds and the
//! global-search chat scope.

use tl_api::enums;

use super::read::parse_utc_day;

/// The media filter names the search tools accept, in the order counters are reported.
pub(crate) const FILTER_NAMES: [&str; 13] = [
    "photos",
    "videos",
    "photo_video",
    "documents",
    "links",
    "voice",
    "round_video",
    "music",
    "gifs",
    "polls",
    "locations",
    "contacts",
    "mentions",
];

/// The Telegram filter for a filter name.
pub(crate) fn messages_filter(name: &str) -> Option<enums::MessagesFilter> {
    use enums::MessagesFilter as F;
    Some(match name {
        "photos" => F::InputMessagesFilterPhotos,
        "videos" => F::InputMessagesFilterVideo,
        "photo_video" => F::InputMessagesFilterPhotoVideo,
        "documents" => F::InputMessagesFilterDocument,
        "links" => F::InputMessagesFilterUrl,
        "voice" => F::InputMessagesFilterVoice,
        "round_video" => F::InputMessagesFilterRoundVideo,
        "music" => F::InputMessagesFilterMusic,
        "gifs" => F::InputMessagesFilterGif,
        "polls" => F::InputMessagesFilterPoll,
        "locations" => F::InputMessagesFilterGeo,
        "contacts" => F::InputMessagesFilterContacts,
        "mentions" => F::InputMessagesFilterMyMentions,
        _ => return None,
    })
}

/// The filter name of a Telegram filter (the inverse of [`messages_filter`]).
pub(crate) fn filter_name(filter: &enums::MessagesFilter) -> Option<&'static str> {
    FILTER_NAMES
        .iter()
        .copied()
        .find(|name| messages_filter(name).as_ref() == Some(filter))
}

/// The `filter` argument: `Ok(None)` when absent or empty.
///
/// # Errors
/// The reply for an unknown name.
pub(crate) fn filter_arg(value: Option<&str>) -> Result<Option<enums::MessagesFilter>, String> {
    match value.filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(name) => messages_filter(name).map(Some).ok_or_else(|| {
            format!(
                "Error: Unknown filter '{name}'. Use one of: {}.",
                FILTER_NAMES.join(", ")
            )
        }),
    }
}

/// Which end of a day a bare `YYYY-MM-DD` date stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DayEnd {
    /// Midnight at the start of the day (for lower bounds).
    Start,
    /// Midnight at the end of the day, so the whole day is included (for upper bounds).
    End,
}

/// Unix seconds of a date argument: `YYYY-MM-DD` (UTC) or an ISO 8601 date-time (UTC when it
/// has no offset). `None` when it does not parse or does not fit a Telegram date.
pub(crate) fn date_arg(value: &str, end: DayEnd) -> Option<i32> {
    let value = value.trim();
    let unix = match parse_utc_day(value) {
        Some(day) => match end {
            DayEnd::Start => day,
            DayEnd::End => day.checked_add(86_400)?,
        },
        None => tg_core::time::parse_isoformat(&value.replace('Z', "+00:00"))?
            .0
            .msg_timestamp(),
    };
    i32::try_from(unix).ok().filter(|t| *t > 0)
}

/// The reply for a date argument that does not parse.
pub(crate) fn date_error(name: &str) -> String {
    format!(
        "Error: Invalid {name}. Use YYYY-MM-DD (UTC) or an ISO date-time such as \
         2024-05-06T14:30:00+02:00."
    )
}

/// An optional date argument; `Err` is the reply.
///
/// # Errors
/// The [`date_error`] reply.
pub(crate) fn opt_date(
    value: Option<&str>,
    name: &str,
    end: DayEnd,
) -> Result<Option<i32>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => date_arg(v, end).map(Some).ok_or_else(|| date_error(name)),
    }
}

/// The `min_date`/`max_date` pair of a search; `Err` is the reply.
///
/// # Errors
/// A date that does not parse, or a range that ends before it starts.
pub(crate) fn date_range(
    min_date: Option<&str>,
    max_date: Option<&str>,
) -> Result<(Option<i32>, Option<i32>), String> {
    let min = opt_date(min_date, "min_date", DayEnd::Start)?;
    let max = opt_date(max_date, "max_date", DayEnd::End)?;
    if let (Some(lo), Some(hi)) = (min, max)
        && hi <= lo
    {
        return Err("Error: max_date must be after min_date.".to_owned());
    }
    Ok((min, max))
}

/// The chats a global search covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChatScope {
    /// Every chat.
    #[default]
    All,
    /// Private chats only.
    Users,
    /// Groups only.
    Groups,
    /// Channels only.
    Channels,
}

impl ChatScope {
    /// The scope of a `chat_type` argument (`None` and `""` mean all chats).
    ///
    /// # Errors
    /// The reply for an unknown value.
    pub(crate) fn parse(value: Option<&str>) -> Result<Self, String> {
        Ok(match value.unwrap_or("all") {
            "" | "all" => Self::All,
            "users" => Self::Users,
            "groups" => Self::Groups,
            "channels" => Self::Channels,
            other => {
                return Err(format!(
                    "Error: Unknown chat_type '{other}'. Use all, users, groups or channels."
                ));
            }
        })
    }

    /// The `(users_only, groups_only, broadcasts_only)` flags of `messages.searchGlobal`.
    pub(crate) const fn flags(self) -> (bool, bool, bool) {
        match self {
            Self::All => (false, false, false),
            Self::Users => (true, false, false),
            Self::Groups => (false, true, false),
            Self::Channels => (false, false, true),
        }
    }

    /// The argument value of this scope.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Users => "users",
            Self::Groups => "groups",
            Self::Channels => "channels",
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn filters_round_trip() {
        for name in FILTER_NAMES {
            let f = messages_filter(name).unwrap();
            assert_eq!(filter_name(&f), Some(name));
        }
        assert!(matches!(
            messages_filter("links"),
            Some(enums::MessagesFilter::InputMessagesFilterUrl)
        ));
        assert!(matches!(
            messages_filter("mentions"),
            Some(enums::MessagesFilter::InputMessagesFilterMyMentions)
        ));
        assert_eq!(messages_filter("stickers"), None);
        assert_eq!(filter_arg(None), Ok(None));
        assert_eq!(filter_arg(Some("")), Ok(None));
        assert!(
            filter_arg(Some("x"))
                .unwrap_err()
                .starts_with("Error: Unknown filter 'x'.")
        );
    }

    #[test]
    fn dates() {
        assert_eq!(date_arg("2024-05-06", DayEnd::Start), Some(1_714_953_600));
        assert_eq!(date_arg("2024-05-06", DayEnd::End), Some(1_715_040_000));
        assert_eq!(
            date_arg("2024-05-06T14:30:00", DayEnd::End),
            Some(1_714_953_600 + 14 * 3600 + 30 * 60)
        );
        assert_eq!(
            date_arg("2024-05-06T14:30:00Z", DayEnd::Start),
            Some(1_714_953_600 + 14 * 3600 + 30 * 60)
        );
        assert_eq!(
            date_arg("2024-05-06T14:30:00+02:00", DayEnd::Start),
            Some(1_714_953_600 + 12 * 3600 + 30 * 60)
        );
        assert_eq!(date_arg("yesterday", DayEnd::Start), None);
        assert_eq!(date_arg("1960-01-01", DayEnd::Start), None);
        assert_eq!(opt_date(Some(" "), "x", DayEnd::Start), Ok(None));
        assert_eq!(
            opt_date(Some("06/05/2024"), "offset_date", DayEnd::End),
            Err(date_error("offset_date"))
        );
        assert_eq!(
            date_range(Some("2024-05-06"), Some("2024-05-06")),
            Ok((Some(1_714_953_600), Some(1_715_040_000)))
        );
        assert_eq!(
            date_range(Some("2024-05-07"), Some("2024-05-05")),
            Err("Error: max_date must be after min_date.".to_owned())
        );
        assert_eq!(date_range(Some("bad"), None), Err(date_error("min_date")));
    }

    #[test]
    fn scopes() {
        assert_eq!(ChatScope::parse(None), Ok(ChatScope::All));
        assert_eq!(
            ChatScope::parse(Some("users")).map(ChatScope::flags),
            Ok((true, false, false))
        );
        assert_eq!(
            ChatScope::parse(Some("groups")).map(ChatScope::flags),
            Ok((false, true, false))
        );
        assert_eq!(
            ChatScope::parse(Some("channels")).map(ChatScope::flags),
            Ok((false, false, true))
        );
        assert!(ChatScope::parse(Some("bots")).is_err());
        assert_eq!(ChatScope::Channels.name(), "channels");
    }
}
