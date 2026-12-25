pub mod audit;
pub mod credentials;
pub mod kdf;
pub mod ssh_keys;
mod lockout;
mod rotation;
mod settings;

use crate::crypto;
use crate::db;
use rusqlite::{OptionalExtension, TransactionBehavior};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

pub use audit::{AuditLogEntry, AuditLogFilter, AuditLogManager};
pub use credentials::{CredentialFrontendView, CredentialManager, CredentialSummary};
pub use ssh_keys::{SshHostKey, SshKeyManager, TrustStatus};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultSettings {
    pub auto_lock_timeout_minutes: u64,
    pub vault_initialized: bool,
}

/// Accepted auto-lock timeout range, in minutes (1 minute to 24 hours). Enforced here, not
/// just in the Settings UI, so an IPC caller can't disable auto-lock (IPC-006).
pub const AUTO_LOCK_MINUTES_RANGE: std::ops::RangeInclusive<u64> = 1..=1440;
const DEFAULT_AUTO_LOCK_MINUTES: u64 = 15;

impl Default for VaultSettings {
    fn default() -> Self {
        Self {
            auto_lock_timeout_minutes: DEFAULT_AUTO_LOCK_MINUTES,
            vault_initialized: false,
        }
    }
}

#[derive(Clone)]
pub struct VaultState {
    inner: Arc<RwLock<VaultStateInner>>,
    /// Serializes credential operations with master-password rekeying. Every
    /// operation that encrypts, decrypts or deletes a stored credential holds a
    /// shared guard for as long as it uses the master key (see `credential_access`);
    /// `change_master_password` takes it exclusively first thing, before it marks
    /// itself in progress or reads the old key, and holds it until the new key is
    /// installed. Without this, a credential write
    /// landing mid-rotation is encrypted with the old key after (or while) the
    /// re-encryption pass runs, and is undecryptable under the new key.
    ///
    /// Lock order: `credential_gate` before `inner`, never the reverse.
    credential_gate: Arc<RwLock<()>>,
    /// True while `change_master_password` runs; suspends auto-lock. An atomic outside
    /// `inner` so a drop guard can reset it even if the rotation future is cancelled.
    changing_password: Arc<AtomicBool>,
}

/// Resets `changing_password` when dropped: on success, error, or a cancelled future.
struct RotationInProgress(Arc<AtomicBool>);

impl Drop for RotationInProgress {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The master key plus a shared hold on the credential gate. While this is alive, a
/// master-password change stays queued on the gate (it hasn't read the old key or
/// set `changing_password` yet), so the key stays valid for every credential read or
/// write made with it. Drop it as soon as the credential work is
/// done (not after a slow network operation that merely uses the decrypted result).
pub struct CredentialAccess {
    key: Zeroizing<[u8; 32]>,
    _gate: OwnedRwLockReadGuard<()>,
}

impl CredentialAccess {
    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }
}

struct VaultStateInner {
    master_key: Option<MasterKey>,
    settings: VaultSettings,
    last_activity: Option<Instant>,
    failed_attempts: u32,
    lockout_until: Option<Instant>,
    db_path: String,
}

struct MasterKey {
    key: [u8; 32],
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

/// How the master password is verified, as stored in `vault_settings` (see vault/kdf.rs).
enum StoredKdf {
    /// `kdf_version = 2`: HKDF-separated verifier; the encryption key is never stored.
    V2 { salt_b64: String, verifier_hex: String },
    /// No `kdf_version` row: legacy PHC hash, which equals the encryption key (RSEC-001).
    /// Migrated to v2 on the next successful unlock.
    Legacy { salt_b64: String, phc: String },
}

impl VaultState {
    pub fn new(db_path: String) -> Self {
        Self {
            inner: Arc::new(RwLock::new(VaultStateInner {
                master_key: None,
                settings: VaultSettings::default(),
                last_activity: None,
                failed_attempts: 0,
                lockout_until: None,
                db_path,
            })),
            credential_gate: Arc::new(RwLock::new(())),
            changing_password: Arc::new(AtomicBool::new(false)),
        }
    }

    pub async fn is_locked(&self) -> bool {
        let inner = self.inner.read().await;
        inner.master_key.is_none()
    }

    pub async fn is_initialized(&self) -> Result<bool, String> {
        let inner = self.inner.read().await;
        let conn = db::open_connection(&inner.db_path)?;

        let result: Result<String, rusqlite::Error> = conn.query_row(
            "SELECT value FROM vault_settings WHERE key = 'vault_initialized'",
            [],
            |row| row.get(0),
        );

        Ok(matches!(result, Ok(val) if val == "true"))
    }

    pub async fn initialize_vault(&self, master_password: SecretString) -> Result<(), String> {
        // Validate password strength
        if master_password.expose_secret().len() < 12 {
            return Err("Master password must be at least 12 characters".to_string());
        }

        let mut inner = self.inner.write().await;
        let conn = db::open_connection(&inner.db_path)?;

        // Check-then-act under the same write-lock acquisition used for the write
        // below, so two concurrent initialize_vault calls (e.g. a double-submit)
        // can't both pass this check before either has written the salt/hash.
        let already_initialized: Result<String, rusqlite::Error> = conn.query_row(
            "SELECT value FROM vault_settings WHERE key = 'vault_initialized'",
            [],
            |row| row.get(0),
        );
        if matches!(already_initialized, Ok(val) if val == "true") {
            return Err("Vault is already initialized".to_string());
        }

        // v2 key derivation (see vault/kdf.rs): one Argon2id pass, then HKDF into an
        // encryption key (memory only) and a verifier (stored). Never store anything the
        // encryption key can be read out of (audit RSEC-001).
        let salt = crate::crypto::generate_salt()?;
        let keys = kdf::derive_v2(master_password.expose_secret().as_bytes(), salt.as_str())?;
        let mut conn = conn;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Failed to begin vault initialization transaction: {}", e))?;
        Self::write_v2_kdf_state(&tx, salt.as_str(), &keys.verifier)?;

        let now = chrono::Utc::now().timestamp();
        tx.execute(
            "INSERT OR REPLACE INTO vault_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            rusqlite::params!["vault_initialized", "true", now],
        )
        .map_err(|e| format!("Failed to mark vault as initialized: {}", e))?;

        tx.execute(
            "INSERT OR REPLACE INTO vault_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            rusqlite::params!["auto_lock_timeout", "15", now],
        )
        .map_err(|e| format!("Failed to store auto-lock timeout: {}", e))?;

        // Log audit event inside the same transaction
        Self::log_audit_event(
            &tx,
            "vault_initialize",
            None,
            None,
            "vault",
            "initialize",
            "success",
            None,
        )?;

        tx.commit()
            .map_err(|e| format!("Failed to commit vault initialization: {}", e))?;

        inner.settings.vault_initialized = true;
        inner.master_key = Some(MasterKey { key: *keys.enc_key });
        inner.last_activity = Some(Instant::now());

        Ok(())
    }

    pub async fn unlock_vault(&self, master_password: SecretString) -> Result<(), String> {
        // Exclusive credential gate (before `inner`, the usual lock order): unlocking a
        // legacy v1 vault migrates it, rewriting every credential, so no other credential
        // operation or password change may interleave with it.
        let _credential_gate = self.credential_gate.clone().write_owned().await;
        let mut inner = self.inner.write().await;
        let conn = db::open_connection(&inner.db_path)?;
        Self::load_persisted_lockout(&conn, &mut inner);

        // Check if locked out
        if let Some(lockout_until) = inner.lockout_until {
            if Instant::now() < lockout_until {
                let remaining = (lockout_until - Instant::now()).as_secs();
                return Err(format!(
                    "Vault is locked out. Try again in {} seconds",
                    remaining
                ));
            } else {
                // Clear the expired lockout but keep failed_attempts so the policy
                // escalates (5 → 5 min, 10 → 15 min, 15 → 60 min). Resetting the
                // counter here would pin every lockout at the 5-minute tier forever.
                // The counter is cleared on a successful unlock.
                inner.lockout_until = None;
                Self::persist_lockout(&conn, inner.failed_attempts, None)?;
            }
        }

        let stored = Self::load_stored_kdf(&conn)?;
        let password_bytes = master_password.expose_secret().as_bytes();
        let verified_key = Self::check_password(&stored, password_bytes)?;

        if verified_key.is_none() {
            inner.failed_attempts += 1;

            // Implement lockout policy
            let lockout_message = if inner.failed_attempts >= 15 {
                inner.lockout_until = Some(Instant::now() + Duration::from_secs(3600));
                Some("Too many failed attempts. Vault locked for 60 minutes".to_string())
            } else if inner.failed_attempts >= 10 {
                inner.lockout_until = Some(Instant::now() + Duration::from_secs(900));
                Some("Too many failed attempts. Vault locked for 15 minutes".to_string())
            } else if inner.failed_attempts >= 5 {
                inner.lockout_until = Some(Instant::now() + Duration::from_secs(300));
                Some("Too many failed attempts. Vault locked for 5 minutes".to_string())
            } else {
                None
            };

            Self::persist_lockout(&conn, inner.failed_attempts, inner.lockout_until)?;
            let details = format!(
                "failed attempt {}{}",
                inner.failed_attempts,
                if lockout_message.is_some() { "; lockout started" } else { "" }
            );
            if let Err(e) = Self::log_audit_event(
                &conn, "vault_unlock", None, None, "vault", "unlock", "failure", Some(&details),
            ) {
                log::warn!("Failed to audit failed unlock: {}", e);
            }

            return Err(lockout_message.unwrap_or_else(|| {
                format!(
                    "Invalid master password. {} attempts remaining before lockout",
                    5u32.saturating_sub(inner.failed_attempts)
                )
            }));
        }

        let key = verified_key.ok_or("Invalid master password")?;
        let key = match stored {
            StoredKdf::V2 { .. } => {
                if conn
                    .query_row("SELECT 1 FROM vault_settings WHERE key = 'kdf_scrub_pending'", [], |_| Ok(()))
                    .optional()
                    .ok()
                    .flatten()
                    .is_some()
                {
                    Self::scrub_or_mark_pending(&conn);
                }
                key
            }
            StoredKdf::Legacy { ref salt_b64, .. } => {
                // RSEC-001: this vault's stored hash *is* its encryption key. Migrate it to v2
                // now, while we hold the password. On failure, stay on the legacy key (which
                // still decrypts everything) and retry at the next unlock rather than locking
                // the user out of their credentials.
                match Self::migrate_legacy_vault(&inner.db_path, password_bytes, &key, salt_b64) {
                    Ok(new_key) => new_key,
                    Err(e) => {
                        log::error!("Vault KDF migration failed; still on the legacy format: {}", e);
                        let _ = Self::log_audit_event(
                            &conn, "vault_kdf_migration", None, None, "vault", "migrate", "failure", None,
                        );
                        key
                    }
                }
            }
        };

        inner.master_key = Some(MasterKey { key: *key });
        // The in-memory settings start at defaults on every launch; without this the
        // saved timeout was ignored after a restart (RUST-003).
        inner.settings.auto_lock_timeout_minutes = Self::load_auto_lock_minutes(&conn);
        inner.last_activity = Some(Instant::now());
        inner.failed_attempts = 0;
        inner.lockout_until = None;
        Self::persist_lockout(&conn, 0, None)?;

        // Log audit event
        Self::log_audit_event(
            &conn,
            "vault_unlock",
            None,
            None,
            "vault",
            "unlock",
            "success",
            None,
        )?;

        Ok(())
    }

    pub async fn lock_vault(&self) -> Result<(), String> {
        let mut inner = self.inner.write().await;
        inner.master_key = None;
        inner.last_activity = None;

        let conn = db::open_connection(&inner.db_path)?;

        Self::log_audit_event(
            &conn,
            "vault_lock",
            None,
            None,
            "vault",
            "lock",
            "success",
            None,
        )?;

        Ok(())
    }

    /// For replacing the whole database file (`import_database`): waits for in-flight
    /// credential operations, blocks new ones and any password change for as long as the
    /// returned guard lives, and locks the vault, whose in-memory key belongs to the
    /// database being replaced (RSEC-004). The next unlock derives the imported vault's key.
    pub async fn lock_for_database_replacement(&self) -> Result<OwnedRwLockWriteGuard<()>, String> {
        let gate = self.credential_gate.clone().write_owned().await;
        let mut inner = self.inner.write().await;
        inner.master_key = None;
        inner.last_activity = None;
        if let Ok(conn) = db::open_connection(&inner.db_path) {
            let _ = Self::log_audit_event(
                &conn, "vault_lock", None, None, "vault", "lock", "success", Some("database import"),
            );
        }
        Ok(gate)
    }

    /// Forgets the in-memory state that came from the database: the unlock lockout (failed
    /// attempts and deadline) and the settings. Called once an import has finished, replaced
    /// or rolled back, so the next unlock reads them from whichever database is live. The
    /// lockout is persisted on every failure, so nothing is lost. Without this, an old vault's
    /// lockout blocked the imported vault's correct password until it expired (PR #68 review).
    pub async fn forget_database_state(&self) {
        let mut inner = self.inner.write().await;
        inner.failed_attempts = 0;
        inner.lockout_until = None;
        inner.settings = VaultSettings::default();
    }

    pub async fn check_auto_lock(&self) -> Result<bool, String> {
        let mut inner = self.inner.write().await;

        if inner.master_key.is_none() || self.changing_password.load(Ordering::SeqCst) {
            return Ok(false);
        }

        if let Some(last_activity) = inner.last_activity {
            let timeout =
                Duration::from_secs(inner.settings.auto_lock_timeout_minutes.saturating_mul(60));
            if Instant::now().duration_since(last_activity) > timeout {
                inner.master_key = None;
                inner.last_activity = None;
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub async fn update_activity(&self) {
        let mut inner = self.inner.write().await;
        if inner.master_key.is_some() {
            inner.last_activity = Some(Instant::now());
        }
    }

    /// Test/rotation-internals only; credential code uses `credential_access()`.
    pub(crate) async fn get_master_key(&self) -> Result<[u8; 32], String> {
        self.update_activity().await;
        self.current_key().await
    }

    async fn current_key(&self) -> Result<[u8; 32], String> {
        let inner = self.inner.read().await;
        inner
            .master_key
            .as_ref()
            .map(|mk| mk.key)
            .ok_or_else(|| "Vault is locked".to_string())
    }

    /// Returns the master key together with a shared credential-gate guard. Use this
    /// (not `get_master_key`) for any credential operation: it waits for an in-flight
    /// master-password change to finish, then pins the key until the guard is dropped.
    /// Counts as user activity (resets the auto-lock timer).
    pub async fn credential_access(&self) -> Result<CredentialAccess, String> {
        let gate = self.credential_gate.clone().read_owned().await;
        let key = Zeroizing::new(self.get_master_key().await?);
        Ok(CredentialAccess { key, _gate: gate })
    }

    /// Like `credential_access`, but for background work (monitoring polls, scheduled
    /// tasks) that must **not** reset the auto-lock timer: otherwise a 30 s dashboard poll
    /// keeps an unattended vault unlocked forever (RSEC-002).
    pub async fn credential_access_background(&self) -> Result<CredentialAccess, String> {
        let gate = self.credential_gate.clone().read_owned().await;
        let key = Zeroizing::new(self.current_key().await?);
        Ok(CredentialAccess { key, _gate: gate })
    }

    /// Shared credential-gate guard for credential operations that don't need the key
    /// (deletes), so they can't interleave with the rekey transaction either.
    #[cfg(test)]
    pub async fn credential_gate(&self) -> OwnedRwLockReadGuard<()> {
        self.credential_gate.clone().read_owned().await
    }

    /// Reads which key-derivation format this vault is stored in.
    fn load_stored_kdf(conn: &rusqlite::Connection) -> Result<StoredKdf, String> {
        let get = |key: &str| -> Result<Option<String>, String> {
            conn.query_row(
                "SELECT value FROM vault_settings WHERE key = ?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("Failed to read vault settings: {}", e))
        };
        let salt_b64 = get("salt")?;
        if get("kdf_version")?.as_deref() == Some(kdf::KDF_VERSION_V2) {
            let verifier_hex = get("master_password_verifier")?.ok_or("Vault not initialized")?;
            Ok(StoredKdf::V2 { salt_b64: salt_b64.ok_or("Salt not found")?, verifier_hex })
        } else {
            let phc = get("master_password_hash")?.ok_or("Vault not initialized")?;
            Ok(StoredKdf::Legacy { salt_b64: salt_b64.ok_or("Salt not found")?, phc })
        }
    }

    /// Checks `password` against the stored state. Returns the key the vault's credentials
    /// are currently encrypted under (v2 encryption key, or the v1 legacy key), or `None`
    /// for a wrong password.
    fn check_password(
        stored: &StoredKdf,
        password: &[u8],
    ) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
        match stored {
            StoredKdf::V2 { salt_b64, verifier_hex } => {
                let keys = kdf::derive_v2(password, salt_b64)?;
                Ok(kdf::verifier_matches(&keys.verifier, verifier_hex).then_some(keys.enc_key))
            }
            StoredKdf::Legacy { salt_b64, phc } => {
                if kdf::verify_legacy(password, phc)? {
                    Ok(Some(kdf::derive_ikm(password, salt_b64)?))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn log_audit_event(
        conn: &rusqlite::Connection,
        event_type: &str,
        resource_id: Option<&str>,
        resource_type: Option<&str>,
        resource_type_default: &str,
        action: &str,
        result: &str,
        details: Option<&str>,
    ) -> Result<(), String> {
        audit::insert_event(
            conn,
            event_type,
            resource_id,
            Some(resource_type.unwrap_or(resource_type_default)),
            action,
            result,
            details,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argon2::password_hash::phc::PasswordHash;

    fn setup_test_db() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        // Create a unique temporary file for each test. A nanosecond timestamp
        // alone isn't a reliable uniqueness guarantee (clock resolution can be
        // coarser than 1ns, and concurrent test threads can race), so a
        // per-process counter is appended to make collisions impossible.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db_path = std::env::temp_dir()
            .join(format!("test_vault_{}_{}.db", timestamp, seq))
            .to_string_lossy()
            .into_owned();

        let conn = rusqlite::Connection::open(&db_path).expect("Failed to open test database");

        // Create vault_settings table
        conn.execute(
            "CREATE TABLE vault_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )",
            [],
        )
        .expect("Failed to create vault_settings table");

        // Create audit log table
        conn.execute(
            "CREATE TABLE security_audit_log (
                id TEXT PRIMARY KEY,
                timestamp INTEGER NOT NULL,
                event_type TEXT NOT NULL,
                resource_id TEXT,
                resource_type TEXT,
                action TEXT NOT NULL,
                result TEXT NOT NULL,
                details TEXT
            )",
            [],
        )
        .expect("Failed to create audit log table");

        // Create credentials table so change_master_password's re-encryption pass
        // (which lists/reads/rewrites every credential) has somewhere to operate,
        // even when a test doesn't add any credentials itself. The password columns are
        // nullable, as since migration 009: a NOT NULL fixture hid that key-only credentials
        // broke password changes and the v1→v2 migration.
        conn.execute(
            "CREATE TABLE credentials (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                username TEXT NOT NULL,
                encrypted_password BLOB,
                nonce BLOB,
                tag BLOB,
                credential_type TEXT NOT NULL DEFAULT 'password',
                host TEXT,
                port INTEGER,
                metadata TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                last_used_at INTEGER
            )",
            [],
        )
        .expect("Failed to create credentials table");
        conn.execute_batch(
            "ALTER TABLE credentials ADD COLUMN key_path TEXT;
             ALTER TABLE credentials ADD COLUMN encrypted_private_key BLOB;
             ALTER TABLE credentials ADD COLUMN private_key_nonce BLOB;
             ALTER TABLE credentials ADD COLUMN private_key_tag BLOB;
             ALTER TABLE credentials ADD COLUMN encrypted_key_passphrase BLOB;
             ALTER TABLE credentials ADD COLUMN key_passphrase_nonce BLOB;
             ALTER TABLE credentials ADD COLUMN key_passphrase_tag BLOB;",
        )
        .expect("Failed to add key columns");

        db_path
    }

    fn cleanup_test_db(db_path: &str) {
        if let Err(e) = std::fs::remove_file(db_path) {
            eprintln!("Warning: Failed to cleanup test DB {}: {}", db_path, e);
        }
    }

    /// RSEC-001 regression: nothing stored in `vault_settings` may equal (or encode) the
    /// AES master key. Before the fix, the stored Argon2 PHC string's hash field *was* the key.
    #[tokio::test]
    async fn test_stored_vault_settings_never_contain_master_key() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        assert_settings_do_not_contain_key(&db_path, &vault.get_master_key().await.unwrap());

        vault
            .change_master_password(
                SecretString::from("TestPassword123!"),
                SecretString::from("AnotherPassword456!"),
            )
            .await
            .unwrap();
        assert_settings_do_not_contain_key(&db_path, &vault.get_master_key().await.unwrap());
        cleanup_test_db(&db_path);
    }

    fn assert_settings_do_not_contain_key(db_path: &str, key: &[u8; 32]) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let mut stmt = conn.prepare("SELECT key, value FROM vault_settings").unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let key_hex: String = key.iter().map(|b| format!("{:02x}", b)).collect();
        for (k, v) in &rows {
            assert!(!v.contains(&key_hex), "vault_settings.{} contains the master key (hex)", k);
            if let Ok(ph) = PasswordHash::new(v) {
                if let Some(h) = ph.hash {
                    assert_ne!(h.as_bytes(), &key[..], "vault_settings.{} PHC hash field is the master key", k);
                }
            }
        }
    }

    /// Builds a v1 (pre-RSEC-001-fix) vault exactly as the old `initialize_vault` did:
    /// PHC hash + salt, no `kdf_version`. Returns (legacy key, stored PHC string).
    fn write_legacy_vault(db_path: &str, password: &str) -> ([u8; 32], String) {
        use argon2::password_hash::{phc::Salt, PasswordHasher};
        let salt = crate::crypto::generate_salt().unwrap();
        let phc = kdf::argon2()
            .unwrap()
            .hash_password_with_salt(password.as_bytes(), &Salt::from_b64(&salt).unwrap())
            .unwrap()
            .to_string();
        let legacy_key = *kdf::derive_ikm(password.as_bytes(), salt.as_str()).unwrap();
        let conn = rusqlite::Connection::open(db_path).unwrap();
        for (k, v) in [
            ("master_password_hash", phc.as_str()),
            ("salt", salt.as_str()),
            ("vault_initialized", "true"),
        ] {
            conn.execute(
                "INSERT INTO vault_settings (key, value, updated_at) VALUES (?1, ?2, 0)",
                rusqlite::params![k, v],
            )
            .unwrap();
        }
        (legacy_key, phc)
    }

    fn file_contains(path: &str, needle: &[u8]) -> bool {
        std::fs::read(path)
            .map(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
            .unwrap_or(false)
    }

    fn vault_setting(db_path: &str, key: &str) -> Option<String> {
        rusqlite::Connection::open(db_path)
            .unwrap()
            .query_row("SELECT value FROM vault_settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .unwrap()
    }

    /// RSEC-001 migration: unlocking a legacy vault re-encrypts everything under a v2 key
    /// derived from a fresh salt, deletes the key-equivalent hash, scrubs it from the file,
    /// and leaves rows that never decrypted (e.g. pre-EDW-15 orphans) untouched.
    #[tokio::test]
    async fn test_legacy_vault_is_migrated_to_v2_on_unlock() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (legacy_key, phc) = write_legacy_vault(&db_path, password);
        let legacy_salt = vault_setting(&db_path, "salt").unwrap();
        let hash_field = PasswordHash::new(&phc).unwrap().hash.unwrap().to_string();

        let creds = credentials::CredentialManager::new(db_path.clone());
        let good_id = creds
            .add_credential(&legacy_key, "srv".into(), "root".into(), "remote-secret".into(),
                "password".into(), None, None, None, None, Some("PEM-DATA".into()), None)
            .unwrap();
        let orphan_id = creds
            .add_credential(&[7u8; 32], "orphan".into(), "x".into(), "unrecoverable".into(),
                "password".into(), None, None, None, None, None, None)
            .unwrap();
        let orphan_ct_before: Vec<u8> = rusqlite::Connection::open(&db_path).unwrap()
            .query_row("SELECT encrypted_password FROM credentials WHERE id = ?1", [&orphan_id], |r| r.get(0))
            .unwrap();
        assert!(
            file_contains(&db_path, hash_field.as_bytes())
                || file_contains(&format!("{}-wal", db_path), hash_field.as_bytes()),
            "fixture sanity: the legacy key-equivalent hash should be on disk before migration"
        );
        // Free pages are where superseded hashes (e.g. from earlier password changes) linger;
        // VACUUM is what removes them. Create some so the test can tell whether it ran.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE junk (b BLOB); INSERT INTO junk VALUES (zeroblob(262144)); DROP TABLE junk;",
            )
            .unwrap();
            let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap();
            assert!(free > 0, "fixture sanity: expected free pages before migration");
        }

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();
        let new_key = vault.get_master_key().await.unwrap();

        assert_ne!(new_key, legacy_key);
        assert_eq!(vault_setting(&db_path, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        assert_eq!(vault_setting(&db_path, "master_password_hash"), None);
        assert_ne!(vault_setting(&db_path, "salt").unwrap(), legacy_salt, "migration must use a fresh salt");
        assert_settings_do_not_contain_key(&db_path, &new_key);

        let migrated = creds.get_credential(&new_key, &good_id).unwrap();
        assert_eq!(migrated.password, "remote-secret");
        assert_eq!(migrated.private_key.as_deref(), Some("PEM-DATA"));
        assert!(creds.get_credential(&legacy_key, &good_id).is_err());

        let orphan_ct_after: Vec<u8> = rusqlite::Connection::open(&db_path).unwrap()
            .query_row("SELECT encrypted_password FROM credentials WHERE id = ?1", [&orphan_id], |r| r.get(0))
            .unwrap();
        assert_eq!(orphan_ct_before, orphan_ct_after, "undecryptable rows are left as they were");

        let audit_details: Option<String> = rusqlite::Connection::open(&db_path).unwrap()
            .query_row(
                "SELECT details FROM security_audit_log WHERE event_type = 'vault_kdf_migration' AND result = 'success'",
                [], |r| r.get(0))
            .unwrap();
        assert!(audit_details.unwrap_or_default().contains(&orphan_id));

        let free_after: i64 = rusqlite::Connection::open(&db_path).unwrap()
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(free_after, 0, "migration must VACUUM so no free page keeps an old hash");
        assert!(!file_contains(&db_path, hash_field.as_bytes()), "legacy hash must be scrubbed from the DB file");
        assert!(!file_contains(&format!("{}-wal", db_path), hash_field.as_bytes()), "legacy hash must be scrubbed from the WAL");

        // The migrated vault unlocks through the v2 path with the same password, and only that password.
        vault.lock_vault().await.unwrap();
        assert!(vault.unlock_vault(SecretString::from("WrongPassword123!")).await.is_err());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();
        assert_eq!(vault.get_master_key().await.unwrap(), new_key);

        cleanup_test_db(&db_path);
    }

    fn raw_password_decrypts(db_path: &str, id: &str, key: &[u8; 32]) -> bool {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        VaultState::password_blob_decrypts(&conn, id, key).unwrap()
    }

    /// Review blocker: once the migration has committed, a later failure (here the audit
    /// insert) must not make unlock fall back to the legacy key, which the database no
    /// longer uses and whose salt is gone.
    #[tokio::test]
    async fn test_migration_post_commit_failure_still_installs_new_key() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (legacy_key, _) = write_legacy_vault(&db_path, password);
        // No credentials: reading one inside the migration also writes an audit row, which
        // would fail the migration *before* commit. This isolates the post-commit failure.
        rusqlite::Connection::open(&db_path).unwrap()
            .execute_batch("DROP TABLE security_audit_log;")
            .unwrap();

        let vault = VaultState::new(db_path.clone());
        // The final "vault_unlock" audit insert fails too; what matters is the installed key.
        let _ = vault.unlock_vault(SecretString::from(password)).await;
        let key = vault.get_master_key().await.unwrap();

        assert_eq!(vault_setting(&db_path, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        let expected = kdf::derive_v2(password.as_bytes(), &vault_setting(&db_path, "salt").unwrap()).unwrap();
        assert_ne!(key, legacy_key, "must not fall back to the legacy key after the migration committed");
        assert_eq!(key, *expected.enc_key);
        cleanup_test_db(&db_path);
    }

    /// Same rule for a password change: after commit, an audit failure mustn't leave the old key installed.
    #[tokio::test]
    async fn test_password_change_post_commit_failure_still_installs_new_key() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let old_key = vault.get_master_key().await.unwrap();
        rusqlite::Connection::open(&db_path).unwrap()
            .execute_batch("DROP TABLE security_audit_log;")
            .unwrap();

        vault
            .change_master_password(SecretString::from("TestPassword123!"), SecretString::from("AnotherPassword456!"))
            .await
            .unwrap();

        let key = vault.get_master_key().await.unwrap();
        let expected = kdf::derive_v2(b"AnotherPassword456!", &vault_setting(&db_path, "salt").unwrap()).unwrap();
        assert_ne!(key, old_key);
        assert_eq!(key, *expected.enc_key);
        cleanup_test_db(&db_path);
    }

    /// Review finding 2: only AEAD failures are skipped. A row that decrypts but can't be
    /// read for another reason (here a port outside u16) aborts the migration instead of
    /// being stranded under a key whose salt is about to be replaced.
    #[tokio::test]
    async fn test_migration_aborts_on_non_decryption_errors() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (legacy_key, phc) = write_legacy_vault(&db_path, password);
        let id = credentials::CredentialManager::new(db_path.clone())
            .add_credential(&legacy_key, "srv".into(), "root".into(), "s".into(),
                "password".into(), None, None, None, None, None, None)
            .unwrap();
        rusqlite::Connection::open(&db_path).unwrap()
            .execute("UPDATE credentials SET port = 70000 WHERE id = ?1", [&id])
            .unwrap();

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();

        assert_eq!(vault.get_master_key().await.unwrap(), legacy_key);
        assert_eq!(vault_setting(&db_path, "master_password_hash"), Some(phc));
        assert!(raw_password_decrypts(&db_path, &id, &legacy_key));
        cleanup_test_db(&db_path);
    }

    /// Orphans left behind by the migration keep the salt they need; `.bak` loses its
    /// key-equivalent hash.
    #[tokio::test]
    async fn test_migration_keeps_legacy_salt_for_orphans_and_strips_backup_hash() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (_, phc) = write_legacy_vault(&db_path, password);
        let legacy_salt = vault_setting(&db_path, "salt").unwrap();
        credentials::CredentialManager::new(db_path.clone())
            .add_credential(&[9u8; 32], "orphan".into(), "x".into(), "y".into(),
                "password".into(), None, None, None, None, None, None)
            .unwrap();
        let backup = format!("{}.bak", db_path);
        std::fs::copy(&db_path, &backup).unwrap();
        let hash_field = PasswordHash::new(&phc).unwrap().hash.unwrap().to_string();
        assert!(file_contains(&backup, hash_field.as_bytes()), "fixture sanity");

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();

        assert_eq!(vault_setting(&db_path, "legacy_salt"), Some(legacy_salt));
        assert_eq!(vault_setting(&backup, "master_password_hash"), None);
        assert!(!file_contains(&backup, hash_field.as_bytes()));
        // PR #68 review: the same-vault copy is migrated, not just stripped, so it still
        // unlocks with the password.
        assert_eq!(vault_setting(&backup, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        let restored = VaultState::new(backup.clone());
        restored.unlock_vault(SecretString::from(password)).await.unwrap();
        remove_backup(&backup);
        cleanup_test_db(&db_path);
    }

    fn remove_backup(backup: &str) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", backup, suffix));
        }
    }

    /// PR #68 review: `.bak` is the vault an import replaced, possibly with another password.
    /// Migrating this vault must leave that copy unlockable with its own password instead of
    /// deleting the only thing its unlock can verify against.
    #[tokio::test]
    async fn test_migration_leaves_a_different_vaults_backup_unlockable() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        write_legacy_vault(&db_path, password);

        let other_path = setup_test_db();
        let other_password = "OtherVaultPassword456!";
        write_legacy_vault(&other_path, other_password);
        let backup = format!("{}.bak", db_path);
        std::fs::copy(&other_path, &backup).unwrap();
        let other_phc = vault_setting(&backup, "master_password_hash").unwrap();

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();
        assert_eq!(vault_setting(&db_path, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        assert_eq!(vault_setting(&backup, "master_password_hash"), Some(other_phc), "left untouched");

        let restored = VaultState::new(backup.clone());
        restored.unlock_vault(SecretString::from(other_password)).await.unwrap();
        remove_backup(&backup);
        cleanup_test_db(&other_path);
        cleanup_test_db(&db_path);
    }

    /// Stores a credential and then clears its password triple, as `update_credential` does
    /// when a credential is switched to `ssh_key` (migration 009 made the columns nullable).
    fn add_key_only_credential(db_path: &str, key: &[u8; 32], name: &str) -> String {
        let id = credentials::CredentialManager::new(db_path.to_string())
            .add_credential(key, name.into(), "u".into(), String::new(), "ssh_key".into(),
                None, None, None, None, Some("PRIVATE KEY".into()), None)
            .unwrap();
        rusqlite::Connection::open(db_path).unwrap()
            .execute(
                "UPDATE credentials SET encrypted_password = NULL, nonce = NULL, tag = NULL WHERE id = ?1",
                [&id],
            )
            .unwrap();
        id
    }

    /// PR #68 review (P1): a key-only credential (NULL password triple) must not block a
    /// master-password change; its private key is carried over to the new key.
    #[tokio::test]
    async fn test_password_change_carries_key_only_credentials() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let old_key = vault.get_master_key().await.unwrap();
        let id = add_key_only_credential(&db_path, &old_key, "deploy-key");

        vault
            .change_master_password(SecretString::from("TestPassword123!"), SecretString::from("AnotherPassword456!"))
            .await
            .unwrap();
        let new_key = vault.get_master_key().await.unwrap();
        let cred = credentials::CredentialManager::new(db_path.clone()).get_credential(&new_key, &id).unwrap();
        assert_eq!(cred.private_key.as_deref(), Some("PRIVATE KEY"));
        cleanup_test_db(&db_path);
    }

    /// PR #68 review (P1): a legacy vault holding a key-only credential still migrates to v2,
    /// and a key-only credential under some other key is still treated as an orphan (it is
    /// judged by its private key, not waved through for lacking a password).
    #[tokio::test]
    async fn test_legacy_migration_handles_key_only_credentials() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (legacy_key, _) = write_legacy_vault(&db_path, password);
        let good = add_key_only_credential(&db_path, &legacy_key, "good-key");
        let orphan = add_key_only_credential(&db_path, &[7u8; 32], "orphan-key");

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();
        assert_eq!(vault_setting(&db_path, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        let new_key = vault.get_master_key().await.unwrap();
        let cm = credentials::CredentialManager::new(db_path.clone());
        assert_eq!(cm.get_credential(&new_key, &good).unwrap().private_key.as_deref(), Some("PRIVATE KEY"));
        assert!(cm.get_credential(&new_key, &orphan).is_err(), "orphan left as is");
        assert!(vault_setting(&db_path, "legacy_salt").is_some(), "orphan keeps the old salt");
        cleanup_test_db(&db_path);
    }

    /// A legacy unlock rewrites every credential, so it must wait for in-flight credential
    /// operations (which hold the gate shared) instead of interleaving with them.
    #[tokio::test]
    async fn test_legacy_unlock_waits_for_credential_gate() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        write_legacy_vault(&db_path, password);
        let vault = VaultState::new(db_path.clone());

        let in_flight = vault.credential_gate().await;
        let unlocking = {
            let vault = vault.clone();
            tokio::spawn(async move { vault.unlock_vault(SecretString::from(password)).await })
        };
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!unlocking.is_finished(), "unlock must queue behind a held credential gate");
        assert!(vault.is_locked().await);

        drop(in_flight);
        unlocking.await.unwrap().unwrap();
        assert_eq!(vault_setting(&db_path, "kdf_version").as_deref(), Some(kdf::KDF_VERSION_V2));
        cleanup_test_db(&db_path);
    }

    /// RSEC-002: background credential use (monitoring polls, scheduled runs) must not reset
    /// the auto-lock timer; user-initiated use must.
    #[tokio::test]
    async fn test_background_access_does_not_count_as_activity() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let past = Instant::now() - Duration::from_secs(600);
        vault.inner.write().await.last_activity = Some(past);

        drop(vault.credential_access_background().await.unwrap());
        assert_eq!(vault.inner.read().await.last_activity, Some(past));

        drop(vault.credential_access().await.unwrap());
        assert!(vault.inner.read().await.last_activity.unwrap() > past);
        cleanup_test_db(&db_path);
    }

    /// The auto-lock decision that background.rs's loop delegates to: a locked vault is a
    /// no-op, recent activity keeps the vault open, and activity older than the timeout
    /// drops the key and the activity stamp.
    #[tokio::test]
    async fn auto_lock_fires_only_after_the_timeout() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        assert!(!vault.check_auto_lock().await.unwrap(), "a locked vault cannot lock again");

        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        assert!(!vault.check_auto_lock().await.unwrap(), "just used: too soon");

        // No activity stamp (never touched since unlock): leave it alone.
        vault.inner.write().await.last_activity = None;
        assert!(!vault.check_auto_lock().await.unwrap());

        let timeout_secs = vault.inner.read().await.settings.auto_lock_timeout_minutes * 60;
        vault.inner.write().await.last_activity =
            Some(Instant::now() - Duration::from_secs(timeout_secs + 60));
        assert!(vault.check_auto_lock().await.unwrap(), "past the timeout: lock");
        assert!(vault.is_locked().await);
        assert!(vault.inner.read().await.last_activity.is_none());
        assert!(!vault.check_auto_lock().await.unwrap(), "already locked: no-op");
        cleanup_test_db(&db_path);
    }

    /// RSEC-016: while a master-password change runs, check_auto_lock must not lock — even
    /// when the timeout has passed — or it would strand the re-encryption pass.
    #[tokio::test]
    async fn auto_lock_stays_out_of_a_password_change() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let timeout_secs = vault.inner.read().await.settings.auto_lock_timeout_minutes * 60;
        vault.inner.write().await.last_activity =
            Some(Instant::now() - Duration::from_secs(timeout_secs + 60));

        vault.changing_password.store(true, Ordering::SeqCst);
        assert!(!vault.check_auto_lock().await.unwrap());
        assert!(!vault.is_locked().await);
        vault.changing_password.store(false, Ordering::SeqCst);
        assert!(vault.check_auto_lock().await.unwrap(), "once rotation is over, the stale activity locks");
        assert!(vault.is_locked().await);
        cleanup_test_db(&db_path);
    }

    /// IPC-006, DB side: a hand-edited or corrupt `auto_lock_timeout` row falls back to the
    /// default instead of disabling auto-lock (0), overflowing `* 60` (huge values), or
    /// exceeding the accepted range.
    #[test]
    fn auto_lock_minutes_fall_back_to_the_default_for_a_bad_stored_row() {
        let db_path = setup_test_db();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(VaultState::load_auto_lock_minutes(&conn), DEFAULT_AUTO_LOCK_MINUTES, "no row");
        for (stored, expected) in [
            ("1".to_string(), 1),
            ("1440".to_string(), 1440),
            ("0".to_string(), DEFAULT_AUTO_LOCK_MINUTES),
            ("1441".to_string(), DEFAULT_AUTO_LOCK_MINUTES),
            (u64::MAX.to_string(), DEFAULT_AUTO_LOCK_MINUTES),
            ("-5".to_string(), DEFAULT_AUTO_LOCK_MINUTES),
            ("garbage".to_string(), DEFAULT_AUTO_LOCK_MINUTES),
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO vault_settings (key, value, updated_at) VALUES ('auto_lock_timeout', ?1, 0)",
                [&stored],
            )
            .unwrap();
            assert_eq!(VaultState::load_auto_lock_minutes(&conn), expected, "stored {stored:?}");
        }
        drop(conn);
        cleanup_test_db(&db_path);
    }

    /// Invariant 5, edges: an expired persisted deadline never locks anyone out, persisted
    /// state only ever raises the in-memory tracking, unparseable rows are ignored, and a
    /// deadline already past is persisted as roughly "now".
    #[tokio::test]
    async fn persisted_lockout_only_raises_and_expires() {
        let db_path = setup_test_db();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let now = chrono::Utc::now().timestamp();
        let set = |key: &str, value: String| {
            conn.execute(
                "INSERT OR REPLACE INTO vault_settings (key, value, updated_at) VALUES (?1, ?2, 0)",
                rusqlite::params![key, value],
            )
            .unwrap();
        };
        let vault = VaultState::new(db_path.clone());

        // Deadline in the past: the failed-attempt count is still loaded, but no lockout.
        set("lockout_failed_attempts", "3".to_string());
        set("lockout_until_unix", (now - 60).to_string());
        {
            let mut inner = vault.inner.write().await;
            VaultState::load_persisted_lockout(&conn, &mut inner);
            assert_eq!(inner.failed_attempts, 3);
            assert!(inner.lockout_until.is_none(), "an expired deadline must not lock");
        }

        // A weaker persisted state never lowers a stronger in-memory one.
        set("lockout_failed_attempts", "1".to_string());
        set("lockout_until_unix", (now + 60).to_string());
        {
            let mut inner = vault.inner.write().await;
            inner.failed_attempts = 4;
            inner.lockout_until = Some(Instant::now() + Duration::from_secs(600));
            VaultState::load_persisted_lockout(&conn, &mut inner);
            assert_eq!(inner.failed_attempts, 4, "attempts only ever raise");
            let remaining = inner.lockout_until.unwrap() - Instant::now();
            assert!(remaining > Duration::from_secs(500), "an earlier persisted deadline must not shorten the lockout");
        }

        // A stronger persisted state raises both.
        set("lockout_failed_attempts", "7".to_string());
        set("lockout_until_unix", (now + 3600).to_string());
        {
            let mut inner = vault.inner.write().await;
            VaultState::load_persisted_lockout(&conn, &mut inner);
            assert_eq!(inner.failed_attempts, 7);
            let remaining = inner.lockout_until.unwrap() - Instant::now();
            assert!(remaining > Duration::from_secs(3500) && remaining <= Duration::from_secs(3600));
        }

        // Unparseable rows are ignored: the previous (stronger) state stays as it was.
        set("lockout_failed_attempts", "many".to_string());
        set("lockout_until_unix", "soon".to_string());
        {
            let mut inner = vault.inner.write().await;
            VaultState::load_persisted_lockout(&conn, &mut inner);
            assert_eq!(inner.failed_attempts, 7, "garbage never resets the count");
            assert!(inner.lockout_until.is_some());
        }

        // A deadline already in the past is persisted as roughly now: it can't produce a
        // future lockout on reload.
        let past = Instant::now() - Duration::from_secs(30);
        VaultState::persist_lockout(&conn, 2, Some(past)).unwrap();
        let until_unix: i64 = conn
            .query_row("SELECT value FROM vault_settings WHERE key = 'lockout_until_unix'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (until_unix - chrono::Utc::now().timestamp()).abs() <= 5,
            "a past deadline persists as ~now, got {until_unix}"
        );
        drop(conn);
        cleanup_test_db(&db_path);
    }

    /// RUST-003: the saved timeout is what auto-lock uses after a restart.
    #[tokio::test]
    async fn test_saved_auto_lock_timeout_is_loaded_on_unlock() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        vault
            .update_settings(VaultSettings { auto_lock_timeout_minutes: 5, vault_initialized: true })
            .await
            .unwrap();

        let restarted = VaultState::new(db_path.clone());
        assert_eq!(restarted.inner.read().await.settings.auto_lock_timeout_minutes, 15);
        restarted.unlock_vault(SecretString::from("TestPassword123!")).await.unwrap();
        assert_eq!(restarted.inner.read().await.settings.auto_lock_timeout_minutes, 5);
        cleanup_test_db(&db_path);
    }

    /// IPC-006: out-of-range timeouts are rejected server-side (0 locked within 30 s; a huge
    /// value overflowed `* 60`), and `vault_initialized` can't be set by the caller.
    #[tokio::test]
    async fn test_update_settings_validates_timeout_and_ignores_derived_fields() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        for bad in [0, 1441, u64::MAX] {
            assert!(vault
                .update_settings(VaultSettings { auto_lock_timeout_minutes: bad, vault_initialized: true })
                .await
                .is_err());
        }
        vault
            .update_settings(VaultSettings { auto_lock_timeout_minutes: 30, vault_initialized: false })
            .await
            .unwrap();
        assert!(vault.inner.read().await.settings.vault_initialized);
        assert_eq!(vault.get_settings().await.auto_lock_timeout_minutes, 30);
        cleanup_test_db(&db_path);
    }

    /// RSEC-016: a rotation future dropped mid-flight must not leave auto-lock disabled.
    #[tokio::test]
    async fn test_cancelled_password_change_clears_rotation_flag() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let caller = {
            let vault = vault.clone();
            tokio::spawn(async move {
                vault
                    .change_master_password(
                        SecretString::from("TestPassword123!"),
                        SecretString::from("AnotherPassword456!"),
                    )
                    .await
            })
        };
        for _ in 0..1000 {
            if vault.changing_password.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await; // rotation runs on another runtime
        }
        assert!(vault.changing_password.load(Ordering::SeqCst), "rotation should be in flight");
        // Holding `inner` keeps the rotation from installing its key, so the caller is
        // dropped mid-rotation (after the DB commit, the dangerous window).
        let hold = vault.inner.write().await;
        caller.abort();
        assert!(caller.await.is_err_and(|e| e.is_cancelled()));
        drop(hold);

        // The rotation itself runs on and finishes: flag cleared, new key installed.
        for _ in 0..500 {
            if !vault.changing_password.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!vault.changing_password.load(Ordering::SeqCst));
        // A credential written now must survive a relock under the new password; with a
        // stale in-memory key it was encrypted under the old one and orphaned.
        let cm = credentials::CredentialManager::new(db_path.clone());
        let id = {
            let access = vault.credential_access().await.unwrap();
            cm.add_credential(access.key(), "after".into(), "u".into(), "p".into(),
                "password".into(), None, None, None, None, None, None)
                .unwrap()
        };
        vault.lock_vault().await.unwrap();
        vault.unlock_vault(SecretString::from("AnotherPassword456!")).await.unwrap();
        let access = vault.credential_access().await.unwrap();
        assert_eq!(cm.get_credential(access.key(), &id).unwrap().password, "p");
        drop(access);
        cleanup_test_db(&db_path);
    }

    /// RSEC-012: a password change names the credentials it can't carry over.
    #[tokio::test]
    async fn test_password_change_lists_undecryptable_credentials() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let orphan_id = credentials::CredentialManager::new(db_path.clone())
            .add_credential(&[5u8; 32], "lost-cred".into(), "u".into(), "p".into(),
                "password".into(), None, None, None, None, None, None)
            .unwrap();
        let err = vault
            .change_master_password(SecretString::from("TestPassword123!"), SecretString::from("AnotherPassword456!"))
            .await
            .unwrap_err();
        assert!(err.contains("can't be decrypted with the current key"), "{}", err);
        assert!(err.contains("lost-cred") && err.contains(&orphan_id), "{}", err);
        cleanup_test_db(&db_path);
    }

    /// RSEC-011: failed unlocks are audited.
    #[tokio::test]
    async fn test_failed_unlock_is_audited() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        vault.lock_vault().await.unwrap();
        assert!(vault.unlock_vault(SecretString::from("WrongPassword123!")).await.is_err());
        let failures: i64 = rusqlite::Connection::open(&db_path).unwrap()
            .query_row(
                "SELECT COUNT(*) FROM security_audit_log WHERE event_type = 'vault_unlock' AND result = 'failure'",
                [], |r| r.get(0))
            .unwrap();
        assert_eq!(failures, 1);
        cleanup_test_db(&db_path);
    }

    /// TEST-008: the gate must stay exclusively held until the new key is installed. The
    /// EDW-15 test can't catch a rotation that releases the gate right after commit.
    #[tokio::test]
    async fn test_gate_held_until_new_key_installed() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();
        let initial_verifier = vault_setting(&db_path, "master_password_verifier");

        let rotation = {
            let vault = vault.clone();
            tokio::spawn(async move {
                vault
                    .change_master_password(
                        SecretString::from("TestPassword123!"),
                        SecretString::from("AnotherPassword456!"),
                    )
                    .await
            })
        };
        for _ in 0..1000 {
            if vault.changing_password.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await; // rotation runs on another runtime
        }
        // Hold `inner` so the rotation can't install the new key, then wait for its commit.
        let held = vault.inner.read().await;
        let mut committed = false;
        for _ in 0..3000 {
            if vault_setting(&db_path, "master_password_verifier") != initial_verifier {
                committed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(committed, "rotation should have committed");
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(
            vault.credential_gate.try_read().is_err(),
            "gate must stay exclusive until the new key is in memory"
        );
        drop(held);
        rotation.await.unwrap().unwrap();
        let access = vault.credential_access().await.unwrap();
        let expected = kdf::derive_v2(b"AnotherPassword456!", &vault_setting(&db_path, "salt").unwrap()).unwrap();
        assert_eq!(access.key(), &*expected.enc_key);
        drop(access);
        cleanup_test_db(&db_path);
    }

    /// If the migration can't complete, the unlock still succeeds on the legacy key (the
    /// user keeps access to their credentials) and nothing is half-migrated.
    #[tokio::test]
    async fn test_failed_legacy_migration_keeps_vault_usable_and_unchanged() {
        let db_path = setup_test_db();
        let password = "LegacyPassword123!";
        let (legacy_key, phc) = write_legacy_vault(&db_path, password);
        rusqlite::Connection::open(&db_path).unwrap()
            .execute_batch("DROP TABLE credentials;")
            .unwrap();

        let vault = VaultState::new(db_path.clone());
        vault.unlock_vault(SecretString::from(password)).await.unwrap();

        assert_eq!(vault.get_master_key().await.unwrap(), legacy_key);
        assert_eq!(vault_setting(&db_path, "master_password_hash"), Some(phc));
        assert_eq!(vault_setting(&db_path, "kdf_version"), None);
        let failures: i64 = rusqlite::Connection::open(&db_path).unwrap()
            .query_row(
                "SELECT COUNT(*) FROM security_audit_log WHERE event_type = 'vault_kdf_migration' AND result = 'failure'",
                [], |r| r.get(0))
            .unwrap();
        assert_eq!(failures, 1);

        cleanup_test_db(&db_path);
    }

    /// A password change must not re-encrypt when the in-memory key isn't the one the
    /// database was written with (e.g. the DB file was replaced while unlocked): doing so
    /// would orphan every credential.
    #[tokio::test]
    async fn test_change_master_password_refuses_when_key_does_not_match_database() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault.initialize_vault(SecretString::from("TestPassword123!")).await.unwrap();

        // Simulate a different vault's settings landing under the unlocked vault.
        let other_salt = crate::crypto::generate_salt().unwrap();
        let other = kdf::derive_v2(b"OtherVaultPass123!", other_salt.as_str()).unwrap();
        VaultState::write_v2_kdf_state(
            &rusqlite::Connection::open(&db_path).unwrap(),
            other_salt.as_str(),
            &other.verifier,
        )
        .unwrap();

        let err = vault
            .change_master_password(
                SecretString::from("OtherVaultPass123!"),
                SecretString::from("BrandNewPassword789!"),
            )
            .await
            .unwrap_err();
        assert!(err.contains("does not match"), "unexpected error: {}", err);
        assert_eq!(vault_setting(&db_path, "salt").as_deref(), Some(other_salt.as_str()));

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_vault_initialization() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        // Initially should not be initialized
        assert!(!vault.is_initialized().await.unwrap());

        // Initialize vault
        let result = vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await;
        assert!(result.is_ok(), "Failed to initialize vault: {:?}", result);

        // Should now be initialized
        assert!(vault.is_initialized().await.unwrap());

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_vault_unlock_lock() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();

        // Vault is unlocked after initialization
        assert!(!vault.is_locked().await);

        // Lock vault
        vault.lock_vault().await.unwrap();
        assert!(vault.is_locked().await);

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_change_master_password_rejected_while_locked() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        vault.lock_vault().await.unwrap();

        // Changing the password while locked cannot re-encrypt stored credentials.
        // It must fail rather than silently orphan them behind a new key.
        let result = vault
            .change_master_password(
                SecretString::from("TestPassword123!"),
                SecretString::from("NewPassword456!"),
            )
            .await;
        assert!(result.is_err(), "locked vault must reject password change");

        // The stored hash must be untouched, so the original password still unlocks.
        vault
            .unlock_vault(SecretString::from("TestPassword123!"))
            .await
            .expect("original password must still work after the rejected change");

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_lock_vault_during_password_change_stays_locked() {
        // Regression test: change_master_password() drops the vault's write lock
        // for the duration of its spawn_blocking re-encryption work, so an explicit
        // lock_vault() call can land in that window. It must not be silently undone
        // when the password change finishes installing the new key.
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        assert!(!vault.is_locked().await);

        let vault_clone = vault.clone();
        let change_handle = tokio::spawn(async move {
            vault_clone
                .change_master_password(
                    SecretString::from("TestPassword123!"),
                    SecretString::from("NewPassword456!"),
                )
                .await
        });

        // Give the password-change task a chance to run past its initial lock
        // acquisition (which drops the write lock before the blocking Argon2id /
        // re-encryption work) and reach its `.await` point on that blocking task.
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // An explicit lock during that window must win: finishing the password
        // change must not silently re-unlock the vault.
        vault.lock_vault().await.unwrap();

        let change_result = change_handle.await.unwrap();
        assert!(
            change_result.is_ok(),
            "password change should still succeed: {:?}",
            change_result
        );

        assert!(
            vault.is_locked().await,
            "explicit lock must not be reverted by a concurrently-finishing password change"
        );

        // The new password must already be persisted even though we stayed locked.
        vault
            .unlock_vault(SecretString::from("NewPassword456!"))
            .await
            .expect("new password must work after the interleaved lock");

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_change_master_password_preserves_credential_ids() {
        // Regression test: change_master_password() used to re-encrypt every credential
        // via delete + re-insert, which minted a brand-new UUID for each row. That
        // silently orphaned any foreign key pointing at the old id (scheduled_tasks.credential_id,
        // monitoring_host_credential.credential_id). A password change must rewrite each
        // credential's encrypted material in place, keeping its id (and created_at) stable.
        use crate::vault::credentials::CredentialManager;

        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();

        let master_key = vault.get_master_key().await.unwrap();
        let credential_manager = CredentialManager::new(db_path.clone());
        let id = credential_manager
            .add_credential(
                &master_key,
                "Test Host".to_string(),
                "root".to_string(),
                "hunter2".to_string(),
                "password".to_string(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("failed to add credential");

        let before = credential_manager
            .get_credential(&master_key, &id)
            .expect("credential should exist before password change");

        vault
            .change_master_password(
                SecretString::from("TestPassword123!"),
                SecretString::from("NewPassword456!"),
            )
            .await
            .expect("password change should succeed");

        let new_master_key = vault.get_master_key().await.unwrap();
        let after = credential_manager
            .get_credential(&new_master_key, &id)
            .expect("credential must still be reachable under its original id after password change");

        assert_eq!(after.id, before.id);
        assert_eq!(after.created_at, before.created_at);
        assert_eq!(after.password, "hunter2");

        let summaries = credential_manager
            .list_credentials()
            .expect("failed to list credentials");
        assert_eq!(summaries.len(), 1, "password change must not duplicate credentials");
        assert_eq!(summaries[0].id, id);

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_credential_write_waits_for_master_password_change() {
        // Regression test (EDW-15): credential writes used to ignore an in-flight
        // change_master_password(). One landing during the re-encryption pass or the
        // post-commit key-swap window was encrypted with the old key and became
        // undecryptable under the new one. Writes now queue behind the rotation via
        // credential_access(), and must come out encrypted under the new key.
        use crate::vault::credentials::CredentialManager;

        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());
        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        let old_key = vault.get_master_key().await.unwrap();

        // An in-flight credential operation holds the gate, so the rotation below
        // parks waiting for exclusive access before it touches any vault state.
        let in_flight = vault.credential_access().await.unwrap();

        let rekey = tokio::spawn({
            let vault = vault.clone();
            async move {
                vault
                    .change_master_password(
                        SecretString::from("TestPassword123!"),
                        SecretString::from("NewPassword456!"),
                    )
                    .await
            }
        });
        // The rotation is queued once the gate can't be read-acquired any more: tokio's
        // RwLock is fair, so a waiting writer blocks new readers.
        for _ in 0..1000 {
            if vault.credential_gate.try_read().is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await; // rotation runs on another runtime
        }
        assert!(
            vault.credential_gate.try_read().is_err(),
            "the rotation must queue on the credential gate"
        );
        assert!(
            !vault.changing_password.load(Ordering::SeqCst),
            "a rotation queued on the gate must not have marked itself in progress yet"
        );

        // A credential write issued mid-rotation.
        let writer = tokio::spawn({
            let vault = vault.clone();
            let db_path = db_path.clone();
            async move {
                let access = vault.credential_access().await?;
                let id = CredentialManager::new(db_path).add_credential(
                    access.key(),
                    "Mid-rotation".to_string(),
                    "root".to_string(),
                    "hunter2".to_string(),
                    "password".to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )?;
                Ok::<_, String>((id, *access.key()))
            }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(
            !writer.is_finished(),
            "a credential write must not proceed while a password change is pending"
        );

        drop(in_flight);
        rekey
            .await
            .unwrap()
            .expect("password change should succeed");
        let (id, write_key) = writer
            .await
            .unwrap()
            .expect("credential write should succeed");

        let new_key = vault.get_master_key().await.unwrap();
        assert_ne!(new_key, old_key);
        assert_eq!(
            write_key, new_key,
            "queued write must use the post-rotation key"
        );
        let cred = CredentialManager::new(db_path.clone())
            .get_credential(&new_key, &id)
            .expect("credential written mid-rotation must decrypt under the new key");
        assert_eq!(cred.password, "hunter2");

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_invalid_password() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();

        // Lock the vault first
        vault.lock_vault().await.unwrap();
        assert!(vault.is_locked().await);

        // Try to unlock with wrong password
        let result = vault
            .unlock_vault(SecretString::from("WrongPassword"))
            .await;
        assert!(result.is_err());
        assert!(vault.is_locked().await);

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_lockout_persists_across_vault_state_restart() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        vault.lock_vault().await.unwrap();

        // 5 failed attempts trips the first lockout tier.
        for _ in 0..5 {
            let _ = vault
                .unlock_vault(SecretString::from("WrongPassword"))
                .await;
        }

        // A brand-new VaultState (simulating an app restart, which resets all
        // in-memory tracking) pointed at the same database must still honor
        // the lockout — even with the *correct* password.
        let restarted = VaultState::new(db_path.clone());
        let result = restarted
            .unlock_vault(SecretString::from("TestPassword123!"))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("locked out"));

        cleanup_test_db(&db_path);
    }

    #[tokio::test]
    async fn test_successful_unlock_clears_persisted_lockout() {
        let db_path = setup_test_db();
        let vault = VaultState::new(db_path.clone());

        vault
            .initialize_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        vault.lock_vault().await.unwrap();

        // A few failed attempts (short of a lockout tier), then a success.
        for _ in 0..3 {
            let _ = vault
                .unlock_vault(SecretString::from("WrongPassword"))
                .await;
        }
        vault
            .unlock_vault(SecretString::from("TestPassword123!"))
            .await
            .unwrap();
        vault.lock_vault().await.unwrap();

        // A fresh VaultState should see no residual lockout from those
        // earlier failed attempts — the successful unlock must have cleared
        // the persisted state, not just the in-memory counter.
        let restarted = VaultState::new(db_path.clone());
        let result = restarted
            .unlock_vault(SecretString::from("TestPassword123!"))
            .await;
        assert!(result.is_ok());

        cleanup_test_db(&db_path);
    }
}
