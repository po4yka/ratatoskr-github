//! Credential registration primitives.

use std::fmt;

use aes_gcm::aead::{Aead as _, Generate as _, Payload, consts::U12};
use aes_gcm::{Aes256Gcm, KeyInit as _, Nonce};
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::Database;
use crate::config::OAuthAppCredentials;
use crate::provider::{TokenPermission, TokenPermissions};

/// Verified GitHub identity and scopes returned by provider authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedGithubAccount {
    /// Stable numeric GitHub user identity.
    pub provider_user_id: i64,
    /// Current GitHub login.
    pub login: String,
    /// Classic scopes that GitHub names for the credential; empty for a fine-grained token.
    pub granted_scopes: Vec<String>,
    /// What the check of the credential established about each needed permission.
    pub permissions: TokenPermissions,
}

/// Versioned encryption material for a catalog credential.
#[derive(Clone)]
pub struct CredentialKey {
    bytes: [u8; 32],
    version: String,
}

impl fmt::Debug for CredentialKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialKey")
            .field("version", &self.version)
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

impl CredentialKey {
    /// Parses one configured AES-256 key and its non-secret version label.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::InvalidKey`] when the key is not 32 bytes of hex.
    pub fn from_hex(value: &str, version: &str) -> Result<Self, CredentialError> {
        if value.len() != 64
            || version.is_empty()
            || version.len() > 64
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(CredentialError::InvalidKey);
        }

        let mut bytes = [0_u8; 32];
        for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let [high, low] = pair;
            let high = hex_nibble(*high).ok_or(CredentialError::InvalidKey)?;
            let low = hex_nibble(*low).ok_or(CredentialError::InvalidKey)?;
            *bytes.get_mut(index).ok_or(CredentialError::InvalidKey)? = (high << 4) | low;
        }

        Ok(Self {
            bytes,
            version: version.to_owned(),
        })
    }
}

/// Credential registration failure with no secret material.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// Configured key material was malformed.
    #[error("credential encryption key is invalid")]
    InvalidKey,
    /// The account does not exist or was revoked.
    #[error("the account does not exist or was revoked")]
    AccountUnavailable,
    /// The token belongs to another GitHub user than the account.
    #[error("the token belongs to another GitHub user than the account")]
    DifferentGithubUser,
    /// The Ratatoskr user already has an account.
    #[error("the user already has an account; run: reconnect-pat {account_id}")]
    AccountExists {
        /// The account that takes the new token.
        account_id: Uuid,
    },
    /// The provider identity is not usable.
    #[error("the verified GitHub identity is invalid")]
    InvalidIdentity,
    /// Encrypting the supplied credential failed.
    #[error("credential encryption failed")]
    Encryption,
    /// No active credential exists for the requested connected account.
    #[error("active account credential is unavailable")]
    Unavailable,
    /// Decrypting stored credential material failed.
    #[error("stored account credential could not be decrypted")]
    Decryption,
    /// Persisting the credential or account state failed.
    #[error(transparent)]
    Persistence(#[from] crate::PersistenceError),
}

/// Loads one active credential for an authenticated provider call.
///
/// The plaintext remains a redacting secret value and is never logged or
/// serialized by this function.
///
/// # Errors
///
/// Returns [`CredentialError`] when no active credential exists or its
/// authenticated encryption cannot be verified.
pub async fn load_active_pat(
    database: &Database,
    account_id: Uuid,
    key: &CredentialKey,
) -> Result<SecretString, CredentialError> {
    load_active_credential(database, account_id, key, "pat", None).await
}

/// Loads one active OAuth credential issued to the expected application.
///
/// # Errors
///
/// Returns [`CredentialError`] when the credential is unavailable or cannot be decrypted.
pub async fn load_active_oauth(
    database: &Database,
    account_id: Uuid,
    key: &CredentialKey,
    oauth_client_id: &str,
) -> Result<SecretString, CredentialError> {
    load_active_credential(database, account_id, key, "oauth", Some(oauth_client_id)).await
}

async fn load_active_credential(
    database: &Database,
    account_id: Uuid,
    key: &CredentialKey,
    credential_kind: &str,
    oauth_client_id: Option<&str>,
) -> Result<SecretString, CredentialError> {
    let stored: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "select credential.encrypted_token, credential.nonce
         from github_catalog.github_account_credentials credential
         join github_catalog.github_accounts account on account.account_id = credential.account_id
         where credential.account_id = $1
           and credential.credential_kind = $2
           and credential.oauth_client_id is not distinct from $3
           and account.status = 'connected'",
    )
    .bind(account_id)
    .bind(credential_kind)
    .bind(oauth_client_id)
    .fetch_optional(database.pool())
    .await
    .map_err(crate::PersistenceError::Query)?;
    let (ciphertext, nonce) = stored.ok_or(CredentialError::Unavailable)?;
    let nonce =
        Nonce::<U12>::try_from(nonce.as_slice()).map_err(|_| CredentialError::Decryption)?;
    let cipher = Aes256Gcm::new_from_slice(&key.bytes).map_err(|_| CredentialError::Decryption)?;
    let plaintext = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &ciphertext,
                aad: account_id.as_bytes(),
            },
        )
        .map_err(|_| CredentialError::Decryption)?;
    let plaintext = String::from_utf8(plaintext).map_err(|_| CredentialError::Decryption)?;
    Ok(SecretString::from(plaintext))
}

/// Registers an already provider-verified replacement PAT for one account.
///
/// # Errors
///
/// Returns [`CredentialError`] when registration cannot complete.
pub async fn register_pat(
    database: &Database,
    account_id: Uuid,
    pat: SecretString,
    key: &CredentialKey,
    verified: &VerifiedGithubAccount,
) -> Result<(), CredentialError> {
    register_credential(
        database,
        account_id,
        pat,
        key,
        verified,
        CredentialProvenance::Pat,
    )
    .await
}

/// Registers an already provider-verified OAuth access token for one account.
///
/// # Errors
///
/// Returns [`CredentialError`] when registration cannot complete.
pub async fn register_oauth(
    database: &Database,
    account_id: Uuid,
    access_token: SecretString,
    key: &CredentialKey,
    verified: &VerifiedGithubAccount,
    oauth_app: &OAuthAppCredentials,
) -> Result<(), CredentialError> {
    register_credential(
        database,
        account_id,
        access_token,
        key,
        verified,
        CredentialProvenance::OAuth(&oauth_app.client_id),
    )
    .await
}

enum CredentialProvenance<'a> {
    Pat,
    OAuth(&'a str),
}

impl CredentialProvenance<'_> {
    fn kind(&self) -> &'static str {
        match self {
            Self::Pat => "pat",
            Self::OAuth(_) => "oauth",
        }
    }

    fn oauth_client_id(&self) -> Option<&str> {
        match self {
            Self::Pat => None,
            Self::OAuth(client_id) => Some(*client_id),
        }
    }
}

/// Refuses a Ratatoskr user who already has an account.
///
/// # Errors
///
/// Returns [`CredentialError::AccountExists`] with the account that `reconnect-pat` takes.
pub async fn ensure_no_account(database: &Database, user_id: Uuid) -> Result<(), CredentialError> {
    let mut connection = database
        .pool()
        .acquire()
        .await
        .map_err(crate::PersistenceError::Query)?;
    refuse_existing_account(&mut connection, &owner_ref(user_id)).await
}

/// Creates the connected account of a Ratatoskr user with an already provider-verified PAT.
///
/// # Errors
///
/// Returns [`CredentialError::AccountExists`] when the user already has an account, and another
/// [`CredentialError`] when the credential cannot be stored.
pub async fn connect_pat(
    database: &Database,
    user_id: Uuid,
    pat: SecretString,
    key: &CredentialKey,
    verified: &VerifiedGithubAccount,
) -> Result<Uuid, CredentialError> {
    ensure_identity(verified)?;
    let account_id = Uuid::now_v7();
    let owner_ref = owner_ref(user_id);
    let sealed = seal(account_id, &pat, key)?;
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(crate::PersistenceError::Query)?;
    // Two commands for one user must not both find no account.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&owner_ref)
        .execute(&mut *transaction)
        .await
        .map_err(crate::PersistenceError::Query)?;
    refuse_existing_account(&mut transaction, &owner_ref).await?;
    sqlx::query(
        "insert into github_catalog.github_accounts
             (account_id, owner_ref, status, provider_user_id, provider_login, granted_scopes,
              missing_permissions, unverified_permissions)
         values ($1, $2, 'connected', $3, $4, $5, $6, $7)",
    )
    .bind(account_id)
    .bind(owner_ref)
    .bind(verified.provider_user_id)
    .bind(&verified.login)
    .bind(granted_names(verified))
    .bind(names(&verified.permissions.missing))
    .bind(names(&verified.permissions.unverified))
    .execute(&mut *transaction)
    .await
    .map_err(crate::PersistenceError::Query)?;
    store_credential(
        &mut transaction,
        account_id,
        key,
        &CredentialProvenance::Pat,
        sealed,
    )
    .await?;
    transaction
        .commit()
        .await
        .map_err(crate::PersistenceError::Query)?;
    Ok(account_id)
}

fn owner_ref(user_id: Uuid) -> String {
    format!("user:{user_id}")
}

async fn refuse_existing_account(
    connection: &mut sqlx::PgConnection,
    owner_ref: &str,
) -> Result<(), CredentialError> {
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select account_id from github_catalog.github_accounts
         where owner_ref = $1 order by account_id limit 1",
    )
    .bind(owner_ref)
    .fetch_optional(connection)
    .await
    .map_err(crate::PersistenceError::Query)?;
    existing.map_or(Ok(()), |account_id| {
        Err(CredentialError::AccountExists { account_id })
    })
}

async fn register_credential(
    database: &Database,
    account_id: Uuid,
    token: SecretString,
    key: &CredentialKey,
    verified: &VerifiedGithubAccount,
    provenance: CredentialProvenance<'_>,
) -> Result<(), CredentialError> {
    ensure_identity(verified)?;
    let sealed = seal(account_id, &token, key)?;
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(crate::PersistenceError::Query)?;
    let known: Option<Option<i64>> = sqlx::query_scalar(
        "select provider_user_id from github_catalog.github_accounts
         where account_id = $1 and status <> 'revoked'
         for update",
    )
    .bind(account_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(crate::PersistenceError::Query)?;
    let known = known.ok_or(CredentialError::AccountUnavailable)?;
    if known.is_some_and(|provider_user_id| provider_user_id != verified.provider_user_id) {
        return Err(CredentialError::DifferentGithubUser);
    }
    sqlx::query(
        "update github_catalog.github_accounts
         set status = 'connected', provider_user_id = $2, provider_login = $3,
             granted_scopes = $4, missing_permissions = $5, unverified_permissions = $6
         where account_id = $1",
    )
    .bind(account_id)
    .bind(verified.provider_user_id)
    .bind(&verified.login)
    .bind(granted_names(verified))
    .bind(names(&verified.permissions.missing))
    .bind(names(&verified.permissions.unverified))
    .execute(&mut *transaction)
    .await
    .map_err(crate::PersistenceError::Query)?;
    store_credential(&mut transaction, account_id, key, &provenance, sealed).await?;
    transaction
        .commit()
        .await
        .map_err(crate::PersistenceError::Query)?;
    Ok(())
}

fn ensure_identity(verified: &VerifiedGithubAccount) -> Result<(), CredentialError> {
    if verified.provider_user_id <= 0 || verified.login.is_empty() {
        return Err(CredentialError::InvalidIdentity);
    }
    Ok(())
}

fn names(permissions: &[TokenPermission]) -> Vec<String> {
    permissions
        .iter()
        .map(|permission| permission.as_str().to_owned())
        .collect()
}

/// Everything the credential is known to allow: the classic scopes, then the proven permissions.
fn granted_names(verified: &VerifiedGithubAccount) -> Vec<String> {
    let mut granted = verified.granted_scopes.clone();
    granted.extend(names(&verified.permissions.granted));
    granted
}

/// A token encrypted for one account.
struct SealedToken {
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
}

fn seal(
    account_id: Uuid,
    token: &SecretString,
    key: &CredentialKey,
) -> Result<SealedToken, CredentialError> {
    let nonce = nonce();
    let cipher = Aes256Gcm::new_from_slice(&key.bytes).map_err(|_| CredentialError::Encryption)?;
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: token.expose_secret().as_bytes(),
                aad: account_id.as_bytes(),
            },
        )
        .map_err(|_| CredentialError::Encryption)?;
    Ok(SealedToken {
        ciphertext,
        nonce: nonce.to_vec(),
    })
}

async fn store_credential(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    key: &CredentialKey,
    provenance: &CredentialProvenance<'_>,
    sealed: SealedToken,
) -> Result<(), CredentialError> {
    sqlx::query(
        "insert into github_catalog.github_account_credentials
             (account_id, key_version, credential_kind, oauth_client_id, encrypted_token, nonce)
         values ($1, $2, $3, $4, $5, $6)
         on conflict (account_id) do update set
             key_version = excluded.key_version,
             credential_kind = excluded.credential_kind,
             oauth_client_id = excluded.oauth_client_id,
             encrypted_token = excluded.encrypted_token,
             nonce = excluded.nonce,
             updated_at = now()",
    )
    .bind(account_id)
    .bind(&key.version)
    .bind(provenance.kind())
    .bind(provenance.oauth_client_id())
    .bind(sealed.ciphertext)
    .bind(sealed.nonce)
    .execute(&mut **transaction)
    .await
    .map_err(crate::PersistenceError::Query)?;
    Ok(())
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn nonce() -> Nonce<U12> {
    Nonce::<U12>::generate()
}
