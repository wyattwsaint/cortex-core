//! Authored — a Memory written deliberately, by the owner or by an agent, as
//! opposed to one *swept* in by a poller.
//!
//! [Unprompted recall](crate::memories::store::MemoryStore::unprompted_recall)
//! selects on this and nothing else. It is a change of *selector*, not another
//! filter: the read used to be "the newest active memories", and the highest
//! frequency writers in the corpus are the mail, calendar and SMS pollers, so
//! selecting by recency alone is structurally biased toward the most personal
//! traffic in the system.
//!
//! Narrowing by Memory *type* was considered and rejected: nearly everything in
//! the corpus is a `fact`, including every ingested email and calendar entry, so
//! type separates almost nothing. Provenance does.
//!
//! # Why an allowlist
//!
//! Authored is named here as an explicit list of `source` values. The opposite
//! shape — a blocklist of known pollers — fails open: a new ingestion path that
//! nobody thought to add would start pushing itself into every session on every
//! machine, which is the exact failure this exists to stop. With an allowlist a
//! new source is simply absent from unprompted recall until someone decides it
//! is authored, and it stays fully searchable in the meantime.
//!
//! A Memory carrying no source at all is likewise not authored: unknown
//! provenance is not a licence to push.
//!
//! # Why exact values, not prefixes
//!
//! Matching `claude-code%` would be shorter and would be wrong. The live corpus
//! contains sources like `claude-code-outlook-since-2026-04-25` — bulk mail
//! imports that an agent labelled with its own name. They are swept mail
//! wearing an authored-looking prefix, and a prefix rule would push them. Every
//! entry below is therefore matched literally.

/// The `source` values that mark a Memory as authored.
///
/// Derived from the live corpus (`SELECT source, count(*) FROM memories GROUP
/// BY 1`) plus the writers in this repository. Everything absent is swept, and
/// swept memories remain fully returnable by search, by a filtered listing and
/// by id — they lose only the unprompted push.
///
/// Excluded on purpose, with the reasoning, so a later reader does not have to
/// re-derive it:
///
/// * `gmail`, `email`, `outlook`, `outlook-pst`, `outlook-email`,
///   `claude-code-outlook-since-*` — mail, swept by the pollers in `email/`.
/// * `cozi` — the family calendar, swept.
/// * `pixel-9-sms`, `sms`, `sms-sync` — messages, swept by `sms-bridge/`.
/// * `chatgpt`, `chatgpt-project`, `claude-memory-import`, `notion` — bulk
///   imports of somebody else's product state, not acts of writing.
/// * `phone-link-recording`, `meeting-transcript-*`, `drip-send` — ambiguous
///   provenance. Fail closed: they can be promoted later by adding them here.
/// * `smoke`, `probe`, `test`, `fallback-test`, `smoke-ingest`, `bench_mcp`,
///   `eval-corpus` — test and benchmark traffic.
pub(crate) const AUTHORED_SOURCES: &[&str] = &[
    // Agents writing through the MCP server and the CLI helper.
    "claude-code",
    "claude-code-memory",
    "claude-code-handoff",
    "work-session",
    "openclaw",
    // The owner deliberately sending something to the Telegram bot.
    "telegram",
    "telegram_voice",
    "telegram_forward",
    "telegram_photo",
    // The owner deliberately dictating or uploading audio.
    "audio_file",
    "audio_transcription",
    "audio-transcription",
    "audio-ingest",
];

/// The allowlist as bound query parameters. Bound rather than interpolated for
/// the same reason the Realm set is: it is the only form in which this policy
/// reaches SQL.
pub(crate) fn authored_params() -> Vec<String> {
    AUTHORED_SOURCES.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule the SQL applies, in Rust: `source = ANY(AUTHORED_SOURCES)`.
    /// A NULL source matches nothing there and is not authored here either —
    /// unknown provenance is not a licence to push.
    fn is_authored(source: Option<&str>) -> bool {
        source.is_some_and(|s| AUTHORED_SOURCES.contains(&s))
    }

    #[test]
    fn agent_and_owner_writes_are_authored() {
        for source in ["claude-code", "openclaw", "telegram", "audio_transcription"] {
            assert!(is_authored(Some(source)), "{source:?} should be authored");
        }
    }

    #[test]
    fn the_high_frequency_pollers_are_swept() {
        for source in [
            "gmail",
            "email",
            "outlook",
            "outlook-pst",
            "outlook-email",
            "cozi",
            "pixel-9-sms",
            "sms",
            "sms-sync",
        ] {
            assert!(!is_authored(Some(source)), "{source:?} should be swept");
        }
    }

    #[test]
    fn swept_mail_wearing_an_authored_prefix_is_still_swept() {
        // The reason the list is matched literally rather than by prefix.
        assert!(!is_authored(Some("claude-code-outlook-since-2026-04-25")));
    }

    #[test]
    fn an_unknown_source_is_not_authored() {
        // Fail closed: a new ingestion path stays out of unprompted recall
        // until somebody decides it belongs there.
        assert!(!is_authored(Some("some-poller-shipped-next-year")));
    }

    #[test]
    fn a_memory_with_no_source_is_not_authored() {
        assert!(!is_authored(None));
    }

    #[test]
    fn the_allowlist_carries_no_duplicates() {
        let mut sorted = AUTHORED_SOURCES.to_vec();
        sorted.sort_unstable();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(before, sorted.len(), "duplicate entry in AUTHORED_SOURCES");
    }

    #[test]
    fn authored_params_carries_the_whole_allowlist() {
        assert_eq!(authored_params().len(), AUTHORED_SOURCES.len());
        assert!(authored_params().iter().any(|s| s == "claude-code"));
    }
}
