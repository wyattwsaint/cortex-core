use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::AppError;
use crate::realm::{Realm, RealmAccess};

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: Uuid,    // client ID
    pub name: String, // client name
    pub scopes: Vec<String>,
    /// The single realm this credential stamps onto memories it creates.
    ///
    /// Both realm claims are absent-by-default on the wire, so a credential
    /// carrying no realm mints exactly the token it minted before Realm
    /// existed, and a token issued before this deploy still validates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_realm: Option<Realm>,
    /// The realms this credential may read. Consulted on every read: the store
    /// seam is built from this set, and an empty one is refused rather than
    /// defaulted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_realms: Vec<Realm>,
    pub exp: i64,
    pub iat: i64,
}

impl Claims {
    /// Whether this credential carries no Realm, by the one definition in
    /// [`RealmAccess::is_realmless`]: an empty read set. The auth extractor
    /// asks this; the token exchange asks the same question of the
    /// `api_clients` row. Neither restates it.
    pub fn is_realmless(&self) -> bool {
        RealmAccess::reads_nothing(&self.read_realms)
    }
}

pub fn create_token(
    client_id: Uuid,
    client_name: &str,
    scopes: &[String],
    realms: &RealmAccess,
    secret: &str,
    expiry_hours: i64,
) -> Result<String, AppError> {
    let now = OffsetDateTime::now_utc();
    let exp = now + time::Duration::hours(expiry_hours);

    let claims = Claims {
        sub: client_id,
        name: client_name.to_string(),
        scopes: scopes.to_vec(),
        write_realm: realms.write.clone(),
        read_realms: realms.read.clone(),
        iat: now.unix_timestamp(),
        exp: exp.unix_timestamp(),
    };

    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(AppError::Jwt)
}

pub fn validate_token(token: &str, secret: &str) -> Result<Claims, AppError> {
    let data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )
    .map_err(AppError::Jwt)?;

    Ok(data.claims)
}
