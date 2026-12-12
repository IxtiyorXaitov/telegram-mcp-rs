//! Transcript prefetch: with `TELEGRAM_TRANSCRIBE=auto`, the read tools transcribe the voice
//! and video notes they are about to show, within a per-call budget.

use tg_client::{Entity, Message};

use super::render::{is_transcribable, log_cache_unavailable, voice_duration};
use crate::runtime::Account;
use crate::tools::transcription::{
    Mode, default_engine, get_cached_transcript, transcribe_cached, transcribe_mode,
};

/// How many notes, and how many seconds of them, one call may pay for.
struct Budget {
    max_voices: i64,
    max_seconds: i64,
    used_voices: i64,
    used_seconds: i64,
}

fn env_int(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| tg_core::strconv::parse_int(&v).and_then(|n| n.as_i64()))
        .unwrap_or(default)
}

impl Budget {
    fn from_env() -> Self {
        Self {
            max_voices: env_int("TELEGRAM_TRANSCRIBE_MAX_VOICES", 5),
            max_seconds: env_int("TELEGRAM_TRANSCRIBE_MAX_SECONDS", 300),
            used_voices: 0,
            used_seconds: 0,
        }
    }

    fn can_afford(&self, duration: Option<i64>) -> bool {
        self.used_voices < self.max_voices
            && self.used_seconds.saturating_add(duration.unwrap_or(0)) <= self.max_seconds
    }

    fn charge(&mut self, duration: Option<i64>) {
        self.used_voices += 1;
        self.used_seconds = self.used_seconds.saturating_add(duration.unwrap_or(0));
    }
}

/// Fills the transcript cache for notes without text or a cached transcript. Failures are
/// skipped; an unreadable cache stops it.
pub(crate) async fn prefetch_transcripts(
    acc: &Account,
    entity: &Entity,
    chat_id: Option<i64>,
    messages: &[Message],
) {
    if transcribe_mode().ok() != Some(Mode::Auto) {
        return;
    }
    let Some(chat_id) = chat_id else { return };
    let Ok(engine) = default_engine() else { return };
    let mut budget = Budget::from_env();
    for msg in messages {
        if !is_transcribable(msg) || !msg.text().is_empty() {
            continue;
        }
        match get_cached_transcript(chat_id, i64::from(msg.id()), None).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(_) => {
                log_cache_unavailable();
                return;
            }
        }
        let duration = voice_duration(msg);
        if !budget.can_afford(duration) {
            continue;
        }
        budget.charge(duration);
        // Shares the lock with transcribe_voice: the two pay for one recording once.
        let _ = transcribe_cached(acc, entity, msg, engine, chat_id, duration).await;
    }
}

#[cfg(test)]
mod tests {
    use super::Budget;

    #[test]
    fn budget_counts_notes_and_seconds() {
        let mut b = Budget {
            max_voices: 2,
            max_seconds: 60,
            used_voices: 0,
            used_seconds: 0,
        };
        assert!(b.can_afford(Some(40)));
        b.charge(Some(40));
        assert!(!b.can_afford(Some(30)));
        assert!(b.can_afford(None));
        b.charge(None);
        assert!(!b.can_afford(Some(1)));
    }
}
