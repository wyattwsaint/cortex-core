//! Sequestered — a Memory that stays reachable by explicit search but is never
//! surfaced unprompted.
//!
//! It is a reserved tag, following the idiom already used for embedding state
//! (`embed:pending`) and enrichment state (`enrich:pending`): a bookkeeping tag
//! the system reads, living in the same array as the caller's own tags.
//!
//! Being a tag makes it caller-settable, and therefore deliberately weaker than
//! [`crate::realm::Realm`]. Realm protects the owner from other people;
//! Sequestering protects the owner from their own context window. A caller who
//! wants a Memory back out of sequestration removes the tag — no endpoint, no
//! privilege.
//!
//! Two ways in: by hand (write the tag), and automatically at ingest for
//! obvious credential shapes. The automatic rule is allowed to be wrong,
//! because being wrong is cheap: a wrongly Sequestered Memory is still
//! returned by search, still fetchable by id, and still listable by any
//! listing that carries a filter. Only the unprompted push loses it.

/// The reserved tag. A Memory carrying it is Sequestered.
pub(crate) const SEQUESTERED_TAG: &str = "sequestered";

/// Does this tag list mark the Memory as Sequestered?
fn is_sequestered(tags: &[String]) -> bool {
    tags.iter().any(|t| t == SEQUESTERED_TAG)
}

/// Add the reserved tag if `content` has an obvious credential shape and the
/// tag is not already present. Idempotent, and never removes a tag a caller
/// set by hand.
pub(crate) fn sequester_if_credential(content: &str, mut tags: Vec<String>) -> Vec<String> {
    if !is_sequestered(&tags) && looks_like_credential(content) {
        tags.push(SEQUESTERED_TAG.to_string());
    }
    tags
}

/// Words that name a secret. A line pairing one of these with a value is the
/// commonest way a credential ends up stored as an ordinary Memory — the
/// registrar password that prompted this module was exactly this shape.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "api key",
    "api-key",
    "apikey",
    "access key",
    "access-key",
    "auth token",
    "access token",
    "bearer token",
    "private key",
    "credentials",
];

/// Literal prefixes of issued tokens that are self-identifying wherever they
/// appear, with no surrounding sentence needed.
const TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "akia",
    "aiza",
    "-----begin",
];

/// The shortest run of non-space characters after `password:` that is worth
/// treating as an actual secret. Keeps "password: see the vault" and
/// "password reset email" from matching.
const MIN_SECRET_VALUE_LEN: usize = 6;

/// Whether `content` has an obvious credential shape.
///
/// Deliberately shallow: two rules, both literal, no classifier. The cost of a
/// false negative is the status quo, and the cost of a false positive is that
/// one Memory stops being pushed unprompted while remaining fully searchable —
/// so this errs toward matching, but not toward cleverness that would be hard
/// to explain when it fires.
fn looks_like_credential(content: &str) -> bool {
    let lower = content.to_lowercase();
    if lower
        .split_whitespace()
        .any(|word| TOKEN_PREFIXES.iter().any(|p| word.starts_with(p)))
    {
        return true;
    }
    lower.lines().any(line_assigns_a_secret)
}

/// A single line naming a secret and then giving one: a secret word, a `:` or
/// `=` immediately after its label, and a value long enough to be a secret
/// rather than a pointer at one.
fn line_assigns_a_secret(line: &str) -> bool {
    SECRET_WORDS.iter().any(|word| match line.find(word) {
        Some(at) => {
            let rest = &line[at + word.len()..];
            let Some(sep) = rest.find([':', '=']) else {
                return false;
            };
            // Only the label may sit between the word and the separator —
            // "password is stored in: the vault" is prose, not an assignment.
            if rest[..sep].split_whitespace().count() > 1 {
                return false;
            }
            let value = rest[sep + 1..].trim();
            let first = value.split_whitespace().next().unwrap_or("");
            first.len() >= MIN_SECRET_VALUE_LEN
        }
        None => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_assigned_password_is_a_credential() {
        assert!(looks_like_credential("registrar password: hunter2sesame"));
        assert!(looks_like_credential("PASSWORD=Tr0ub4dor&3xyz"));
        assert!(looks_like_credential(
            "notes about the move\napi key: abc123def456\nand the rest"
        ));
        // A trailing note after the value does not stop it being a secret.
        assert!(looks_like_credential(
            "password: hunter2sesame (rotate soon)"
        ));
    }

    #[test]
    fn an_issued_token_is_a_credential_wherever_it_sits() {
        for content in [
            "ghp_16C7e42F292c6912E7710c838347Ae178B4a",
            "use sk-proj-abc123 for the call",
            "AKIAIOSFODNN7EXAMPLE is the access id",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ] {
            assert!(looks_like_credential(content), "{content:?} should match");
        }
    }

    #[test]
    fn prose_about_secrets_is_not_a_credential() {
        for content in [
            "reset the password on the registrar account tomorrow",
            "the password is stored in the vault",
            "password: vault",
            "we agreed api keys should live in 1Password",
            "the token bucket refills every 30 seconds",
        ] {
            assert!(
                !looks_like_credential(content),
                "{content:?} should not match"
            );
        }
    }

    #[test]
    fn ordinary_memories_are_not_credentials() {
        assert!(!looks_like_credential(
            "greenhouse was 75F this morning, vents opened at 09:12"
        ));
        assert!(!looks_like_credential(""));
    }

    #[test]
    fn sequester_if_credential_tags_a_credential() {
        let out = sequester_if_credential("password: hunter2sesame", tags(&["registrar"]));
        assert_eq!(out, tags(&["registrar", SEQUESTERED_TAG]));
    }

    #[test]
    fn sequester_if_credential_leaves_an_ordinary_memory_alone() {
        let out = sequester_if_credential("the vents opened at 09:12", tags(&["greenhouse"]));
        assert_eq!(out, tags(&["greenhouse"]));
    }

    #[test]
    fn sequester_if_credential_is_idempotent() {
        let already = tags(&[SEQUESTERED_TAG]);
        let out = sequester_if_credential("password: hunter2sesame", already.clone());
        assert_eq!(out, already);
    }

    #[test]
    fn is_sequestered_reads_the_reserved_tag_only() {
        assert!(is_sequestered(&tags(&["a", SEQUESTERED_TAG])));
        assert!(!is_sequestered(&tags(&["a", "sequester"])));
        assert!(!is_sequestered(&[]));
    }
}
