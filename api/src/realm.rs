//! Realm — the disclosure scope of a Memory.
//!
//! A Realm answers "who may see this" and never "what is this about". Two
//! realms exist today, `aa` and `private`, but a third must be an added value
//! rather than a schema change — so this is a validated newtype over a string,
//! not an enum, matching the `TEXT` column it maps to.
//!
//! A Realm is carried by a credential, stamped onto a Memory at creation, and
//! enforced on every read at the Memory store seam. The
//! enforcement itself lives there, not here; this module supplies the values
//! the seam is built from, including [`ReadRealms`], which cannot be
//! constructed empty.

use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// Longest accepted realm name. Generous for a hand-written label, short
/// enough that a malformed row cannot become an unbounded log line.
const MAX_LEN: usize = 64;

/// The Realm a Memory carrying none is read as. Fail-closed: a row written by
/// an ingestion path that forgot to stamp is withheld from every credential
/// that cannot read `private`, rather than shown to all of them.
pub const UNCLASSIFIED_READS_AS: &str = "private";

/// A realm name: lowercase, `a`–`z`, `0`–`9` and `-`, non-empty.
///
/// Construct with [`Realm::parse`] at the boundary where an untyped string
/// arrives. Decoding from Postgres and from JWT claims is transparent and does
/// **not** re-validate: both are values this system wrote itself, and a signed
/// token is trusted by the time it deserializes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(transparent)]
#[sqlx(transparent)]
pub struct Realm(String);

impl Realm {
    /// Validate an untrusted string into a Realm. Surrounding whitespace is
    /// trimmed; anything else outside the accepted shape is rejected rather
    /// than normalised, so a typo surfaces as an error instead of silently
    /// becoming a different realm.
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        let name = raw.trim();
        if name.is_empty() {
            return Err(AppError::BadRequest("Realm cannot be empty".to_string()));
        }
        if name.len() > MAX_LEN {
            return Err(AppError::BadRequest(format!(
                "Realm cannot exceed {MAX_LEN} characters"
            )));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(AppError::BadRequest(format!(
                "Realm {name:?} must be lowercase letters, digits or hyphens"
            )));
        }
        Ok(Self(name.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Realm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What one credential may do with realms: the single realm it writes into,
/// and the set it may read.
///
/// The write realm is optional-by-absence on the wire; the read set is not
/// allowed to be empty at the seam, and [`ReadRealms::new`] is where that is
/// refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RealmAccess {
    pub write: Option<Realm>,
    pub read: Vec<Realm>,
}

impl RealmAccess {
    /// The one statement of what "carries no realm" means, for both doors:
    /// a credential is realm-less iff its read-Realm set is empty.
    ///
    /// Read Realms are what the store seam is built from — [`ReadRealms::new`]
    /// below already refuses an empty set — so a credential that can read
    /// nothing can do nothing, and issuing it a token only defers the 403 to
    /// every later request. A missing write Realm is *not* realm-less: it is
    /// "nothing to stamp", the coherent read-only shape that `CallerRealms`
    /// authenticates and then refuses on writes alone.
    pub fn is_realmless(&self) -> bool {
        Self::reads_nothing(&self.read)
    }

    /// The predicate over a bare read set, for holders of the two realm
    /// fields that are not a `RealmAccess` — `Claims` off the wire. Exists so
    /// the token exchange and the auth extractor cannot drift apart by
    /// open-coding the field test twice.
    pub fn reads_nothing(read: &[Realm]) -> bool {
        read.is_empty()
    }

    /// Build from the raw `write_realm` / `read_realms` columns of an
    /// `api_clients` row, rejecting a malformed value rather than issuing a
    /// token that carries it.
    pub fn from_columns(write: Option<String>, read: Vec<String>) -> Result<Self, AppError> {
        Ok(Self {
            write: write.as_deref().map(Realm::parse).transpose()?,
            read: read
                .iter()
                .map(|r| Realm::parse(r))
                .collect::<Result<Vec<_>, _>>()?,
        })
    }
}

/// The realms one caller may read: a non-empty set, by construction.
///
/// This is the value the Memory store seam is built from, and the reason a
/// handler that has not established who is calling cannot build a query at
/// all — there is no way to obtain a `ReadRealms` from nothing, and no
/// `Default`. A credential carrying no realm is refused here, once, rather
/// than defaulted to something at each call site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRealms(Vec<Realm>);

impl ReadRealms {
    /// Refuse an empty set rather than grandfathering it. A pre-Realm token is
    /// a credential whose audience nobody has decided, and deciding it here —
    /// as `private`, or as everything — is exactly the silent widening the
    /// boundary exists to prevent.
    pub fn new(realms: Vec<Realm>) -> Result<Self, AppError> {
        if realms.is_empty() {
            return Err(AppError::Forbidden(
                "This credential carries no realm and cannot read memories".to_string(),
            ));
        }
        Ok(Self(realms))
    }

    /// True when a Memory carrying `realm` is readable. A Memory with no Realm
    /// reads as [`UNCLASSIFIED_READS_AS`].
    pub fn admits(&self, realm: Option<&Realm>) -> bool {
        let effective = realm.map(Realm::as_str).unwrap_or(UNCLASSIFIED_READS_AS);
        self.0.iter().any(|r| r.as_str() == effective)
    }

    /// The set as bound query parameters. Bound, never interpolated: it is the
    /// only realm value that reaches SQL, and it comes from the credential.
    pub fn as_params(&self) -> Vec<String> {
        self.0.iter().map(|r| r.0.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn realms(names: &[&str]) -> ReadRealms {
        ReadRealms::new(names.iter().map(|n| Realm::parse(n).unwrap()).collect()).unwrap()
    }

    #[test]
    fn read_realms_refuses_an_empty_set() {
        assert!(ReadRealms::new(vec![]).is_err());
    }

    #[test]
    fn read_realms_admits_only_what_it_carries() {
        let aa = realms(&["aa"]);
        assert!(aa.admits(Some(&Realm::parse("aa").unwrap())));
        assert!(!aa.admits(Some(&Realm::parse("private").unwrap())));
    }

    #[test]
    fn a_memory_with_no_realm_reads_as_private() {
        assert!(realms(&["private"]).admits(None));
        assert!(!realms(&["aa"]).admits(None));
    }

    #[test]
    fn a_reader_of_every_realm_admits_the_union() {
        let both = realms(&["aa", "private"]);
        assert!(both.admits(Some(&Realm::parse("aa").unwrap())));
        assert!(both.admits(Some(&Realm::parse("private").unwrap())));
        assert!(both.admits(None));
    }

    #[test]
    fn parse_accepts_the_two_realms_in_use_today() {
        assert_eq!(Realm::parse("aa").unwrap().as_str(), "aa");
        assert_eq!(Realm::parse("private").unwrap().as_str(), "private");
    }

    #[test]
    fn parse_accepts_a_realm_that_does_not_exist_yet() {
        // The whole point of a string newtype: onboarding a third realm is a
        // value, not a migration.
        assert_eq!(
            Realm::parse("other-venture").unwrap().as_str(),
            "other-venture"
        );
    }

    #[test]
    fn parse_trims_surrounding_whitespace() {
        assert_eq!(Realm::parse("  aa\n").unwrap().as_str(), "aa");
    }

    #[test]
    fn parse_rejects_empty_and_whitespace_only() {
        assert!(Realm::parse("").is_err());
        assert!(Realm::parse("   ").is_err());
    }

    #[test]
    fn parse_rejects_uppercase_rather_than_normalising_it() {
        // Rejecting means `AA` is an error the operator sees, not a silent
        // second spelling of `aa`.
        assert!(Realm::parse("AA").is_err());
    }

    #[test]
    fn parse_rejects_shapes_that_are_not_realm_names() {
        for bad in ["aa private", "aa,private", "aa/private", "aa'", "réalm"] {
            assert!(Realm::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn parse_rejects_an_over_long_name() {
        assert!(Realm::parse(&"a".repeat(MAX_LEN)).is_ok());
        assert!(Realm::parse(&"a".repeat(MAX_LEN + 1)).is_err());
    }

    #[test]
    fn realm_access_defaults_to_carrying_nothing() {
        let access = RealmAccess::default();
        assert_eq!(access.write, None);
        assert!(access.read.is_empty());
    }

    #[test]
    fn from_columns_maps_both_sides() {
        let access =
            RealmAccess::from_columns(Some("aa".into()), vec!["aa".into(), "private".into()])
                .unwrap();
        assert_eq!(access.write.unwrap().as_str(), "aa");
        assert_eq!(access.read.len(), 2);
    }

    #[test]
    fn from_columns_rejects_a_malformed_stored_value() {
        assert!(RealmAccess::from_columns(Some("Not A Realm".into()), vec![]).is_err());
        assert!(RealmAccess::from_columns(None, vec!["also bad".into()]).is_err());
    }

    #[test]
    fn realm_less_means_an_empty_read_set() {
        let aa = Realm::parse("aa").unwrap();

        assert!(RealmAccess::default().is_realmless());
        assert!(RealmAccess {
            write: Some(aa.clone()),
            read: vec![],
        }
        .is_realmless());
        // Read-only is a realm, not the absence of one.
        assert!(!RealmAccess {
            write: None,
            read: vec![aa.clone()],
        }
        .is_realmless());
        assert!(!RealmAccess {
            write: Some(aa.clone()),
            read: vec![aa],
        }
        .is_realmless());
    }

    #[test]
    fn the_bare_read_set_predicate_agrees_with_the_method() {
        let access = RealmAccess::from_columns(Some("aa".into()), vec!["aa".into()]).unwrap();
        assert_eq!(
            access.is_realmless(),
            RealmAccess::reads_nothing(&access.read)
        );
    }

    #[test]
    fn a_realm_serializes_as_a_bare_string() {
        let json = serde_json::to_string(&Realm::parse("aa").unwrap()).unwrap();
        assert_eq!(json, r#""aa""#);
    }
}
