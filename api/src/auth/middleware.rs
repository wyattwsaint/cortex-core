use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use super::access_log::{AccessKind, AccessLogEntry};
use super::jwt::{validate_token, Claims};
use crate::error::AppError;
use crate::state::AppState;

/// Extracts and validates JWT from Authorization: Bearer <token> header.
pub struct AuthExtractor(pub Claims);

impl FromRequestParts<AppState> for AuthExtractor {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| AppError::Unauthorized("Missing authorization header".to_string()))?;

        let token = header
            .strip_prefix("Bearer ")
            .ok_or_else(|| AppError::Unauthorized("Invalid authorization format".to_string()))?;

        let claims = validate_token(token, &state.config().jwt_secret)?;

        // Writer inventory: observability only; it never rejects
        // or alters the request it describes. Emitted before the Realm check
        // below, deliberately: a credential carrying no Realm authenticated
        // fine, and during the rotation the log line naming it is
        // how an operator finds the client still holding an unrotated key.
        let entry = AccessLogEntry::from_request(&claims, parts);
        entry.emit();
        let access = entry.access;

        // A credential carrying no Realm at all is refused here, once, for
        // every authenticated request — reads and writes alike.
        // Until rotation this was shadow mode: the token authenticated and was
        // stopped further in, at the read seam. Refusing at the auth seam means
        // there is no route, present or future, on which an undecided audience
        // is a thing a handler has to remember to check.
        //
        // Authenticated, and unauthorised: 403, not 401. Re-presenting the same
        // credential will never help; it has to be reissued with a Realm.
        //
        // "Carries no Realm" is asked once, of `RealmAccess::is_realmless`, and
        // the token exchange asks the same question of the `api_clients` row —
        // the two doors cannot drift. An empty read set is the whole test: it
        // is what the store seam is built from, so a token that reaches a
        // handler here can always build a `CallerRealms`.
        if claims.is_realmless() {
            return Err(AppError::Forbidden(
                "This credential carries no realm and must be reissued".to_string(),
            ));
        }

        // A read-only credential (read Realms, no write Realm) is refused every
        // write here, once, by the same classification the access log uses.
        // The store seam already refused it on Memory writes, but
        // contexts, sessions and `reembed` never reach that seam, so a key
        // meant to be unable to write could still write through them. An
        // unattended caller driven by untrusted text holds such a key; the
        // server, not the caller's tool list, is what keeps it read-only.
        //
        // Classification is deny-by-default: anything but a safe method or a
        // listed read-only route is a write, so a route added later is closed
        // to read-only keys without anyone remembering to close it.
        if access == AccessKind::Write && claims.write_realm.is_none() {
            return Err(AppError::Forbidden(
                "This credential is read-only and cannot write".to_string(),
            ));
        }

        Ok(AuthExtractor(claims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use sqlx::postgres::PgPoolOptions;

    use crate::auth::jwt::create_token;
    use crate::config::Config;
    use crate::realm::{Realm, RealmAccess};

    const SECRET: &str = "middleware-test-secret";

    /// The extractor never touches the database, so a lazy pool pointed at an
    /// address nothing listens on is enough to build state without a live
    /// Postgres — and keeps credential-shaped strings out of the source.
    fn state() -> AppState {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool should build");
        AppState::new(pool, Config::for_tests(SECRET, "http://127.0.0.1:11434"))
            .expect("AppState::new should succeed")
    }

    fn parts(auth: Option<&str>) -> Parts {
        parts_for("POST", "/api/v1/memories", auth)
    }

    fn parts_for(method: &str, uri: &str, auth: Option<&str>) -> Parts {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(value) = auth {
            builder = builder.header("authorization", value);
        }
        builder
            .body(Body::empty())
            .expect("request should build")
            .into_parts()
            .0
    }

    /// An ordinary credential: issued for a realm, as every live credential
    /// now is. The default for tests that are not about Realm.
    fn token() -> String {
        token_for(RealmAccess {
            write: Some(Realm::parse("private").unwrap()),
            read: vec![Realm::parse("private").unwrap()],
        })
    }

    fn token_for(realms: RealmAccess) -> String {
        create_token(
            uuid::Uuid::new_v4(),
            "sms-bridge",
            &["read".to_string(), "write".to_string()],
            &realms,
            SECRET,
            1,
        )
        .expect("token should be created")
    }

    #[tokio::test]
    async fn valid_token_is_still_accepted_with_access_logging_in_place() {
        let mut parts = parts(Some(&format!("Bearer {}", token())));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        let claims = extracted
            .expect("a valid token should still authenticate")
            .0;
        assert_eq!(claims.name, "sms-bridge");
    }

    /// Knowing the caller and knowing the caller's realms is one act: the
    /// realms ride the same token the extractor already validates.
    #[tokio::test]
    async fn realms_carried_by_the_token_reach_the_extractor() {
        let realms = RealmAccess {
            write: Some(Realm::parse("aa").unwrap()),
            read: vec![
                Realm::parse("aa").unwrap(),
                Realm::parse("private").unwrap(),
            ],
        };
        let mut parts = parts(Some(&format!("Bearer {}", token_for(realms.clone()))));

        let claims = AuthExtractor::from_request_parts(&mut parts, &state())
            .await
            .expect("a realm-carrying token should authenticate")
            .0;

        assert_eq!(claims.write_realm, realms.write);
        assert_eq!(claims.read_realms, realms.read);
    }

    /// The enforcing half. A credential carrying no realm is
    /// refused at the auth seam, so no handler downstream ever sees one —
    /// where before rotation it authenticated and was stopped later, at the
    /// read seam only.
    #[tokio::test]
    async fn a_token_without_realms_is_refused() {
        let realmless = token_for(RealmAccess::default());
        let mut parts = parts(Some(&format!("Bearer {realmless}")));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(
            matches!(extracted, Err(AppError::Forbidden(_))),
            "a realm-less token must be refused as authenticated-but-unauthorised"
        );
    }

    /// A write realm over an empty read set is realm-less by the one
    /// definition both doors use: the credential could stamp a row and then
    /// read nothing at all, so it is stopped here rather than at the store
    /// seam on whichever route happened to touch Memory data first.
    #[tokio::test]
    async fn a_write_realm_over_an_empty_read_set_is_refused() {
        let realms = RealmAccess {
            write: Some(Realm::parse("aa").unwrap()),
            read: vec![],
        };
        let mut parts = parts(Some(&format!("Bearer {}", token_for(realms))));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(
            matches!(extracted, Err(AppError::Forbidden(_))),
            "a credential that can read nothing must be refused"
        );
    }

    fn read_only_token() -> String {
        token_for(RealmAccess {
            write: None,
            read: vec![Realm::parse("aa").unwrap()],
        })
    }

    /// Read-only is a coherent credential and stays one: nothing to stamp is
    /// not the same as no realm at all, and only the latter is refused here.
    #[tokio::test]
    async fn a_read_only_token_still_authenticates() {
        let header = format!("Bearer {}", read_only_token());
        let mut parts = parts_for("GET", "/api/v1/memories", Some(&header));

        let claims = AuthExtractor::from_request_parts(&mut parts, &state())
            .await
            .expect("a read-only credential must authenticate")
            .0;

        assert_eq!(claims.write_realm, None);
        assert_eq!(claims.read_realms.len(), 1);
    }

    /// A read-only credential is refused every write at the auth
    /// seam, including the routes that never reach the Memory store.
    #[tokio::test]
    async fn a_read_only_token_is_refused_on_writes() {
        let header = format!("Bearer {}", read_only_token());
        for (method, uri) in [
            ("POST", "/api/v1/memories"),
            ("POST", "/api/v1/contexts"),
            ("PUT", "/api/v1/sessions/00000000-0000-0000-0000-000000000000"),
            ("POST", "/api/v1/memories/00000000-0000-0000-0000-000000000000/reembed"),
            ("PATCH", "/api/v1/anything-added-later"),
        ] {
            let mut parts = parts_for(method, uri, Some(&header));

            let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

            assert!(
                matches!(extracted, Err(AppError::Forbidden(_))),
                "{method} {uri} must be refused to a read-only credential"
            );
        }
    }

    /// `/search` is a POST that writes nothing; a read-only key exists to use it.
    #[tokio::test]
    async fn a_read_only_token_may_search() {
        let header = format!("Bearer {}", read_only_token());
        let mut parts = parts_for("POST", "/api/v1/search", Some(&header));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(extracted.is_ok(), "search must stay open to a read-only key");
    }

    #[tokio::test]
    async fn request_head_is_left_untouched_by_access_logging() {
        let header = format!("Bearer {}", token());
        let mut parts = parts(Some(&header));

        let _ = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert_eq!(parts.method, "POST");
        assert_eq!(parts.uri.path(), "/api/v1/memories");
        assert_eq!(
            parts
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some(header.as_str()),
            "the extractor must not consume or rewrite the request head"
        );
    }

    #[tokio::test]
    async fn missing_authorization_header_is_still_rejected() {
        let mut parts = parts(None);

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(
            extracted.is_err(),
            "an unauthenticated request must be rejected"
        );
    }

    #[tokio::test]
    async fn non_bearer_authorization_is_still_rejected() {
        let mut parts = parts(Some("Basic dXNlcjpwYXNz"));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(extracted.is_err(), "a non-bearer scheme must be rejected");
    }

    #[tokio::test]
    async fn token_signed_with_another_secret_is_still_rejected() {
        let forged = create_token(
            uuid::Uuid::new_v4(),
            "attacker",
            &[],
            &RealmAccess::default(),
            "wrong-secret",
            1,
        )
        .expect("token should be created");
        let mut parts = parts(Some(&format!("Bearer {forged}")));

        let extracted = AuthExtractor::from_request_parts(&mut parts, &state()).await;

        assert!(extracted.is_err(), "a forged token must be rejected");
    }
}
