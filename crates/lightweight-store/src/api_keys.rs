//! API keys, hashed, on disk.
//!
//! The gateway used to have exactly one key, and only ever in memory or the
//! environment. Handing a gateway to another machine wants more than that: a
//! key per consumer, each nameable and revocable on its own, so that a harness
//! that leaks its key can be cut off without disturbing the others.
//!
//! **Only the hash is stored.** A key is shown once, at the moment it is
//! created, and never again — the file keeps a SHA-256 of it and a short prefix
//! for display, nothing that can be presented as a credential. The cost is
//! honest and is stated at creation: a key that is lost is replaced, not
//! recovered, because there is nothing here to recover it from. The gain is
//! that this file, unlike a plaintext key store, is worthless to anyone who
//! reads it.
//!
//! The file is written owner-only like every other file in this crate, but that
//! is not why the hash is here: a `0600` file full of live keys is still a live
//! key store one `cat` away from disaster. Hashing is what makes the file safe
//! to *have*, not merely safe to hide.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::atomic;
use crate::error::StoreError;

const FORMAT_VERSION: u32 = 1;

/// The prefix every key carries.
///
/// Not decoration: several OpenAI-compatible clients reject a key that does not
/// begin `sk-`, which is exactly the harness that cannot be wired up if the
/// shape is wrong. `-lw-` marks it as this gateway's rather than a real
/// OpenAI key, without any client having to be told.
const KEY_PREFIX: &str = "sk-lw-";

/// The secret half of a key: 24 bytes of OS entropy, hex encoded.
///
/// Kept as its own function because it is also what a bare `--api-key` wants
/// suggested when a bind is exposed without one — the same entropy, without the
/// `sk-lw-` dressing the key store adds.
pub fn generate_secret() -> Result<String, std::io::Error> {
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).map_err(|err| std::io::Error::other(err.to_string()))?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(input: &str) -> String {
    hex(&Sha256::digest(input.as_bytes()))
}

/// Compare two equal-length byte strings without an early return.
///
/// The hashes here are not secret in the way a raw key is, but a compare that
/// stops at the first differing byte still tells a caller how far its guess got,
/// and a constant-time compare costs nothing to write. Unequal lengths are a
/// definite mismatch and may return at once — the length of a hash is not a
/// secret.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// How much a single key may be used. `None` on either axis is unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimit {
    pub per_minute: Option<u32>,
    pub per_day: Option<u32>,
}

impl RateLimit {
    pub const fn is_unlimited(self) -> bool {
        self.per_minute.is_none() && self.per_day.is_none()
    }
}

/// What a key is allowed to do.
///
/// Two levels, and deliberately only two. A key handed to a chat harness or an
/// agent needs to *use* the engine: send completions, list the models it may
/// name. It has no business downloading gigabytes onto the machine, swapping
/// the resident model out from under every other caller, or deleting a model
/// file from disk — and before scopes existed, any valid key could do all of
/// that. [`KeyScope::Inference`] is that first, small set;
/// [`KeyScope::Admin`] is everything the key-protected surface offers.
///
/// The order is the order of privilege (`Inference < Admin`), so a check reads
/// as "at least this much" (`scope >= KeyScope::Admin`) and a third level,
/// should one ever be needed, slots in without every comparison being
/// rewritten.
///
/// What a scope does **not** change: machine-only operations (minting and
/// revoking keys, rewriting the bind list, moving model storage) still demand
/// a request from this machine, whatever the key. An administrative key is not
/// physical access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyScope {
    /// Chat and completions, and listing what can be served. Nothing that
    /// changes what the machine holds or runs.
    Inference,
    /// Everything a key can reach: model management (download, import, load,
    /// unload, rename, delete — including deleting files from disk),
    /// benchmarks, jobs, logs, conversations, settings and metrics.
    Admin,
}

impl KeyScope {
    /// The spelling used on the wire, on disk and on the command line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Admin => "admin",
        }
    }

    /// Parse the wire spelling. `None` for anything else, so a caller can
    /// refuse an unknown scope rather than guess at one.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inference" => Some(Self::Inference),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

impl std::fmt::Display for KeyScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One key, as stored — everything but the key itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    /// A stable handle for revoke and limit edits, never the secret.
    pub id: String,
    /// What the user called it. May be empty.
    pub name: String,
    /// The displayable head of the key, e.g. `sk-lw-5e43033a`.
    pub prefix: String,
    /// SHA-256 of the full key, hex. The only trace of the secret kept.
    pub hash: String,
    /// When it was created, unix seconds.
    pub created_at: u64,
    /// Its usage ceiling.
    #[serde(default)]
    pub limit: RateLimit,
    /// What it may do, or `None` for a key minted before scopes existed.
    ///
    /// Optional on disk rather than defaulted, and that is the whole migration
    /// plan. A key written by 0.9.0 or earlier has no `scope` field, and before
    /// this change it could manage models; reading it as `Inference` would cut
    /// a working Router or script off mid-upgrade, and reading it as an
    /// explicit `Admin` would make that grant look deliberate. `None` keeps the
    /// old behaviour ([`ApiKeyRecord::effective_scope`] is `Admin`) while
    /// recording that nobody chose it, so the panel and `hermes key list` can
    /// say "created before permissions; choose a scope".
    ///
    /// Skipped when absent so that rewriting the file — a revoke, a limit
    /// change — leaves a legacy key legacy instead of silently promoting it to
    /// a chosen `Admin`. Older builds ignore the field when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<KeyScope>,
}

impl ApiKeyRecord {
    /// The scope this key is enforced at.
    ///
    /// A legacy key (no stored scope) is administrative, because that is what
    /// it was before scopes existed: upgrading must never silently take access
    /// away, and the operator narrows it by choosing a scope.
    pub fn effective_scope(&self) -> KeyScope {
        self.scope.unwrap_or(KeyScope::Admin)
    }

    /// Whether this key predates scopes and nobody has chosen one for it yet.
    pub const fn is_legacy(&self) -> bool {
        self.scope.is_none()
    }
}

/// The file on disk.
#[derive(Default, Serialize, Deserialize)]
struct ApiKeysFile {
    version: u32,
    #[serde(default)]
    keys: Vec<ApiKeyRecord>,
    /// Every chosen scope again, by key id, at the top level of the file.
    ///
    /// A copy kept for one reason: surviving a downgrade. 0.9.0 and earlier
    /// read each record into a struct with no `scope` field and write it back
    /// without one, so a single revoke, limit change or key creation made by
    /// an older build strips every record's scope. Read naively afterwards,
    /// every inference-only key would come back legacy, and legacy is
    /// administrative: a downgrade and an upgrade would quietly hand model
    /// management to keys that were given chat. Those same builds do carry
    /// unknown *top-level* fields through a rewrite untouched, so the scopes
    /// are mirrored here, and [`restore_scopes`] puts them back on read.
    ///
    /// Regenerated from the records on every write; never consulted for a
    /// record that still carries its own scope. Values are kept as raw JSON so
    /// a value this build does not understand cannot make the whole file
    /// unreadable — see [`restore_scopes`] for what it means instead.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    scopes: serde_json::Map<String, serde_json::Value>,
    #[serde(flatten)]
    unknown: serde_json::Map<String, serde_json::Value>,
}

/// Put back the scope an older build's rewrite took off a record.
///
/// For each record with no scope of its own, the mirror in
/// [`ApiKeysFile::scopes`] decides:
///
/// * the id is not in the mirror — a key from before scopes existed, or one an
///   older build created (which was full access when it was made): it stays
///   legacy, administrative until someone chooses;
/// * the id is there with a scope this build knows — that scope, restored as
///   if it had never been stripped;
/// * the id is there with anything else — the key was *explicitly* scoped, by
///   a build that knew something this one does not. It is read as the least
///   privilege, [`KeyScope::Inference`], never guessed upwards.
///
/// A record that carries its own scope is left exactly as it is: the record is
/// the source of truth and the mirror only ever its copy. Ids in the mirror
/// that name no record (keys an older build revoked) are ignored here and
/// dropped by the next write.
fn restore_scopes(file: &mut ApiKeysFile) {
    for record in file.keys.iter_mut().filter(|record| record.scope.is_none()) {
        if let Some(mirrored) = file.scopes.get(&record.id) {
            record.scope = Some(
                mirrored
                    .as_str()
                    .and_then(KeyScope::parse)
                    .unwrap_or(KeyScope::Inference),
            );
        }
    }
}

/// The mirror [`ApiKeysFile::scopes`] holds for a set of records: every chosen
/// scope, and nothing for a legacy key, so legacy stays legacy.
fn mirror_scopes(keys: &[ApiKeyRecord]) -> serde_json::Map<String, serde_json::Value> {
    keys.iter()
        .filter_map(|record| {
            record
                .scope
                .map(|scope| (record.id.clone(), serde_json::Value::from(scope.as_str())))
        })
        .collect()
}

/// The api keys file, read and written whole.
#[derive(Clone, Debug)]
pub struct ApiKeyStore {
    path: PathBuf,
}

impl ApiKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every key's record, secrets excluded (there are none to exclude).
    pub fn list(&self) -> Result<Vec<ApiKeyRecord>, StoreError> {
        Ok(self.read()?.keys)
    }

    /// Whether any key at all is configured.
    ///
    /// The auth layer asks this to decide whether an exposed bind has a
    /// credential without loading every record.
    pub fn any(&self) -> Result<bool, StoreError> {
        Ok(!self.read()?.keys.is_empty())
    }

    /// Mint a new key. Returns the record and the plaintext key, which is the
    /// only time the plaintext exists outside the caller's request.
    ///
    /// The scope is required, not defaulted here: which default is right
    /// (least privilege for a fresh key) is a decision for the surface the
    /// operator is using, and a new key is never written without one — only
    /// keys from before scopes existed are legacy.
    pub fn create(
        &self,
        name: &str,
        limit: RateLimit,
        scope: KeyScope,
    ) -> Result<(ApiKeyRecord, String), StoreError> {
        let secret = generate_secret().map_err(|err| StoreError::io("generating a key", err))?;
        let full = format!("{KEY_PREFIX}{secret}");
        let record = ApiKeyRecord {
            id: new_id().map_err(|err| StoreError::io("generating a key id", err))?,
            name: name.trim().to_owned(),
            prefix: format!("{KEY_PREFIX}{}", &secret[..8]),
            hash: sha256_hex(&full),
            created_at: now_unix(),
            limit,
            scope: Some(scope),
        };

        let mut file = self.read()?;
        file.keys.push(record.clone());
        self.write(&file)?;
        Ok((record, full))
    }

    /// Remove a key by id. Returns whether one was there to remove.
    pub fn revoke(&self, id: &str) -> Result<bool, StoreError> {
        let mut file = self.read()?;
        let before = file.keys.len();
        file.keys.retain(|record| record.id != id);
        let removed = file.keys.len() != before;
        if removed {
            self.write(&file)?;
        }
        Ok(removed)
    }

    /// Change a key's usage ceiling. Returns whether the key was found.
    pub fn set_limit(&self, id: &str, limit: RateLimit) -> Result<bool, StoreError> {
        let mut file = self.read()?;
        let Some(record) = file.keys.iter_mut().find(|record| record.id == id) else {
            return Ok(false);
        };
        record.limit = limit;
        self.write(&file)?;
        Ok(true)
    }

    /// Choose a key's scope. Returns whether the key was found.
    ///
    /// This is also how a legacy key stops being legacy: once an operator has
    /// chosen, even `Admin`, the choice is recorded and the key is no longer
    /// flagged. Only the named key is touched; every other record is written
    /// back exactly as read, so a legacy neighbour stays legacy.
    pub fn set_scope(&self, id: &str, scope: KeyScope) -> Result<bool, StoreError> {
        let mut file = self.read()?;
        let Some(record) = file.keys.iter_mut().find(|record| record.id == id) else {
            return Ok(false);
        };
        record.scope = Some(scope);
        self.write(&file)?;
        Ok(true)
    }

    /// Find the key a presented token matches, if any, reading from disk.
    pub fn verify(&self, presented: &str) -> Result<Option<ApiKeyRecord>, StoreError> {
        Ok(verify_against(&self.read()?.keys, presented))
    }

    fn read(&self) -> Result<ApiKeysFile, StoreError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ApiKeysFile {
                    version: FORMAT_VERSION,
                    ..ApiKeysFile::default()
                });
            }
            Err(err) => return Err(StoreError::io("reading api keys", err)),
        };
        let mut file: ApiKeysFile =
            serde_json::from_slice(&bytes).map_err(|err| StoreError::Unreadable {
                what: "api keys",
                path: self.path.clone(),
                reason: err.to_string(),
            })?;
        restore_scopes(&mut file);
        Ok(file)
    }

    fn write(&self, file: &ApiKeysFile) -> Result<(), StoreError> {
        let mut file = ApiKeysFile {
            version: FORMAT_VERSION,
            keys: file.keys.clone(),
            // Rebuilt, never carried over: stale ids go, and a record's own
            // scope is what is mirrored.
            scopes: mirror_scopes(&file.keys),
            unknown: file.unknown.clone(),
        };
        // Newest last, so the file reads in creation order.
        file.keys.sort_by_key(|record| record.created_at);
        let mut bytes = serde_json::to_vec_pretty(&file)
            .map_err(|err| StoreError::io("encoding api keys", std::io::Error::other(err)))?;
        bytes.push(b'\n');
        atomic::write_private(&self.path, &bytes)
    }
}

/// Find the key in `keys` a presented token matches, if any.
///
/// The token is hashed once and compared against every stored hash with an
/// accumulating, constant-time compare — never returning early on a match, so
/// the time taken reveals neither which key matched nor how many are held. Kept
/// as a free function over a slice so the auth layer can verify against keys it
/// already holds in memory rather than reading the file on every request.
pub fn verify_against(keys: &[ApiKeyRecord], presented: &str) -> Option<ApiKeyRecord> {
    let hash = sha256_hex(presented);
    let mut matched: Option<ApiKeyRecord> = None;
    for record in keys {
        if constant_time_eq(&record.hash, &hash) {
            matched = Some(record.clone());
        }
    }
    matched
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn new_id() -> Result<String, std::io::Error> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|err| std::io::Error::other(err.to_string()))?;
    Ok(hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (PathBuf, ApiKeyStore) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("hermes-apikeys-{tag}-{unique}"));
        (dir.clone(), ApiKeyStore::new(dir.join("api-keys.json")))
    }

    #[test]
    fn a_created_key_verifies_and_its_secret_is_never_stored() {
        let (dir, store) = store("create");
        let (record, full) = store
            .create("harness", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        assert!(full.starts_with("sk-lw-"));
        assert!(record.prefix.starts_with("sk-lw-"));

        // The file holds no copy of the plaintext, only its hash and prefix.
        let raw = std::fs::read_to_string(store.path()).expect("read");
        assert!(!raw.contains(&full), "the plaintext key is on disk");
        assert!(raw.contains(&record.hash));

        // The right token verifies; a wrong one does not.
        assert_eq!(
            store.verify(&full).expect("verify").map(|r| r.id),
            Some(record.id)
        );
        assert!(store.verify("sk-lw-nope").expect("verify").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_revoked_key_stops_verifying() {
        let (dir, store) = store("revoke");
        let (record, full) = store
            .create("temp", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        assert!(store.verify(&full).expect("verify").is_some());

        assert!(store.revoke(&record.id).expect("revoke"));
        assert!(store.verify(&full).expect("verify").is_none());
        assert!(
            !store.revoke(&record.id).expect("revoke"),
            "second revoke is a no-op"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_limit_can_be_set_after_creation() {
        let (dir, store) = store("limit");
        let (record, _) = store
            .create("k", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let limit = RateLimit {
            per_minute: Some(60),
            per_day: Some(2000),
        };
        assert!(store.set_limit(&record.id, limit).expect("set"));
        let read = store.list().expect("list");
        assert_eq!(read[0].limit, limit);
        assert!(!store.set_limit("missing", limit).expect("set"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_top_level_key_survives_a_write() {
        let (dir, store) = store("forward");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            store.path(),
            br#"{"version":1,"keys":[],"rotation":{"days":90}}"#,
        )
        .expect("write");
        store
            .create("k", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("json");
        assert_eq!(raw["rotation"]["days"], 90, "unknown key dropped: {raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupt_file_is_an_error() {
        let (dir, store) = store("corrupt");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), b"{ not json").expect("write");
        assert!(matches!(
            store.list().expect_err("err"),
            StoreError::Unreadable { .. }
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A record exactly as 0.9.0 wrote it: no `scope` field.
    const V090_FILE: &str = r#"{
  "version": 1,
  "keys": [
    {
      "id": "0011223344556677",
      "name": "router",
      "prefix": "sk-lw-aaaaaaaa",
      "hash": "0000000000000000000000000000000000000000000000000000000000000000",
      "created_at": 1700000000,
      "limit": { "per_minute": null, "per_day": null }
    }
  ]
}
"#;

    #[test]
    fn a_key_written_before_scopes_reads_as_legacy_with_full_access() {
        let (dir, store) = store("legacy-read");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), V090_FILE).expect("write");
        let keys = store.list().expect("list");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].scope, None);
        assert!(keys[0].is_legacy());
        assert_eq!(
            keys[0].effective_scope(),
            KeyScope::Admin,
            "upgrading must not silently remove access from an existing key"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_key_always_records_the_scope_it_was_created_with() {
        let (dir, store) = store("new-scope");
        let (inference, _) = store
            .create("chat", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let (admin, _) = store
            .create("router", RateLimit::default(), KeyScope::Admin)
            .expect("create");
        assert_eq!(inference.scope, Some(KeyScope::Inference));
        assert!(!admin.is_legacy());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("json");
        assert_eq!(raw["keys"][0]["scope"], "inference");
        assert_eq!(raw["keys"][1]["scope"], "admin");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rewriting_the_file_leaves_a_legacy_key_legacy() {
        // A revoke, a limit change or a scope change on one key rewrites the
        // whole file. None of them may promote a neighbouring legacy key to an
        // explicit scope nobody chose.
        let (dir, store) = store("legacy-preserved");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), V090_FILE).expect("write");

        let (other, _) = store
            .create("temp", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let limit = RateLimit {
            per_minute: Some(5),
            per_day: None,
        };
        assert!(store.set_limit(&other.id, limit).expect("limit"));
        assert!(store.set_scope(&other.id, KeyScope::Admin).expect("scope"));
        assert!(store.revoke(&other.id).expect("revoke"));

        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("json");
        assert!(
            raw["keys"][0].get("scope").is_none(),
            "the legacy key gained a scope: {raw}"
        );
        assert!(store.list().expect("list")[0].is_legacy());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn choosing_a_scope_for_a_legacy_key_records_the_choice() {
        let (dir, store) = store("legacy-choose");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), V090_FILE).expect("write");
        assert!(
            store
                .set_scope("0011223344556677", KeyScope::Inference)
                .expect("scope")
        );
        let read = store.list().expect("list");
        assert_eq!(read[0].scope, Some(KeyScope::Inference));
        assert_eq!(read[0].effective_scope(), KeyScope::Inference);
        assert!(
            !store.set_scope("missing", KeyScope::Admin).expect("scope"),
            "an unknown id is reported, not created"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // --- Surviving a downgrade --------------------------------------------------

    /// A record exactly as 0.9.0 declares it: the same fields, no `scope`, and
    /// no catch-all, so anything else on a record is dropped on a rewrite.
    #[derive(Serialize, Deserialize)]
    struct V090Record {
        id: String,
        name: String,
        prefix: String,
        hash: String,
        created_at: u64,
        #[serde(default)]
        limit: RateLimit,
    }

    /// The file exactly as 0.9.0 declares it: unknown *top-level* fields are
    /// carried through a rewrite, which is what the scope mirror relies on.
    #[derive(Serialize, Deserialize)]
    struct V090File {
        version: u32,
        #[serde(default)]
        keys: Vec<V090Record>,
        #[serde(flatten)]
        unknown: serde_json::Map<String, serde_json::Value>,
    }

    /// Read the file and write it back the way 0.9.0 does, after `edit` —
    /// which is what an older build's revoke, limit change or create amounts
    /// to as far as every *other* record is concerned.
    fn rewrite_as_v090(store: &ApiKeyStore, edit: impl FnOnce(&mut V090File)) {
        let mut file: V090File =
            serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("parse");
        edit(&mut file);
        file.keys.sort_by_key(|record| record.created_at);
        let mut bytes = serde_json::to_vec_pretty(&file).expect("encode");
        bytes.push(b'\n');
        std::fs::write(store.path(), bytes).expect("write");
    }

    fn raw(store: &ApiKeyStore) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("json")
    }

    fn scope_of(store: &ApiKeyStore, id: &str) -> Option<KeyScope> {
        store
            .list()
            .expect("list")
            .into_iter()
            .find(|record| record.id == id)
            .expect("the key is listed")
            .scope
    }

    #[test]
    fn every_chosen_scope_is_mirrored_at_the_top_level_and_a_legacy_key_is_not() {
        let (dir, store) = store("mirror");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), V090_FILE).expect("write");
        let (inference, _) = store
            .create("chat", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let (admin, _) = store
            .create("router", RateLimit::default(), KeyScope::Admin)
            .expect("create");
        let raw = raw(&store);
        assert_eq!(raw["scopes"][&inference.id], "inference", "{raw}");
        assert_eq!(raw["scopes"][&admin.id], "admin", "{raw}");
        assert!(
            raw["scopes"].get("0011223344556677").is_none(),
            "a legacy key must not be mirrored as a choice: {raw}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_older_builds_rewrite_does_not_turn_scoped_keys_into_legacy_admin_keys() {
        let (dir, store) = store("downgrade");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), V090_FILE).expect("write");
        let (inference, _) = store
            .create("chat", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let (admin, _) = store
            .create("router", RateLimit::default(), KeyScope::Admin)
            .expect("create");

        // Downgraded: 0.9.0 changes one key's limit, rewriting the whole file.
        rewrite_as_v090(&store, |file| {
            file.keys[0].limit = RateLimit {
                per_minute: Some(7),
                per_day: None,
            };
        });
        let stripped = raw(&store);
        assert!(
            stripped["keys"]
                .as_array()
                .expect("keys")
                .iter()
                .all(|record| record.get("scope").is_none()),
            "the simulated old build must strip every record's scope: {stripped}"
        );

        // Upgraded again: the scopes are back, and the legacy key is still legacy.
        assert_eq!(scope_of(&store, &inference.id), Some(KeyScope::Inference));
        assert_eq!(scope_of(&store, &admin.id), Some(KeyScope::Admin));
        assert_eq!(scope_of(&store, "0011223344556677"), None);
        let keys = store.list().expect("list");
        let restored = keys
            .iter()
            .find(|record| record.id == inference.id)
            .expect("listed");
        assert_eq!(restored.effective_scope(), KeyScope::Inference);
        assert!(!restored.is_legacy());

        // The next write by this build puts each scope back on its record.
        assert!(
            store
                .set_limit(&admin.id, RateLimit::default())
                .expect("limit")
        );
        let rewritten = raw(&store);
        let on_record = |id: &str| {
            rewritten["keys"]
                .as_array()
                .expect("keys")
                .iter()
                .find(|record| record["id"] == id)
                .expect("record")["scope"]
                .clone()
        };
        assert_eq!(on_record(&inference.id), "inference");
        assert_eq!(on_record(&admin.id), "admin");
        assert!(on_record("0011223344556677").is_null());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_key_an_older_build_created_comes_back_legacy() {
        // 0.9.0 mints full-access keys; reading one as administrative-until-
        // chosen is exactly what it was.
        let (dir, store) = store("downgrade-create");
        let (inference, _) = store
            .create("chat", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        rewrite_as_v090(&store, |file| {
            file.keys.push(V090Record {
                id: "feedfacefeedface".into(),
                name: "made-while-downgraded".into(),
                prefix: "sk-lw-feedface".into(),
                hash: "1".repeat(64),
                created_at: 1_900_000_000,
                limit: RateLimit::default(),
            });
        });
        assert_eq!(scope_of(&store, &inference.id), Some(KeyScope::Inference));
        let created = store
            .list()
            .expect("list")
            .into_iter()
            .find(|record| record.id == "feedfacefeedface")
            .expect("listed");
        assert!(created.is_legacy());
        assert_eq!(created.effective_scope(), KeyScope::Admin);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_key_an_older_build_revoked_is_dropped_from_the_mirror() {
        let (dir, store) = store("downgrade-revoke");
        let (kept, _) = store
            .create("kept", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let (gone, _) = store
            .create("gone", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        rewrite_as_v090(&store, |file| {
            file.keys.retain(|record| record.id != gone.id)
        });
        assert_eq!(
            raw(&store)["scopes"][&gone.id],
            "inference",
            "the old build carries the mirror through untouched"
        );

        let keys = store.list().expect("list");
        assert_eq!(keys.len(), 1, "a stale mirror entry is not a key");
        assert_eq!(keys[0].id, kept.id);
        assert!(store.verify("sk-lw-anything").expect("verify").is_none());

        assert!(store.set_scope(&kept.id, KeyScope::Admin).expect("scope"));
        let raw = raw(&store);
        assert!(raw["scopes"].get(&gone.id).is_none(), "{raw}");
        assert_eq!(raw["scopes"][&kept.id], "admin", "{raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_mirrored_scope_this_build_does_not_understand_is_read_as_the_least_privilege() {
        let (dir, store) = store("mirror-unknown");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut file: serde_json::Value = serde_json::from_str(V090_FILE).expect("json");
        file["scopes"] = serde_json::json!({ "0011223344556677": "superuser" });
        std::fs::write(store.path(), serde_json::to_vec(&file).expect("encode")).expect("write");
        assert_eq!(
            scope_of(&store, "0011223344556677"),
            Some(KeyScope::Inference)
        );
        for garbage in [
            serde_json::json!(7),
            serde_json::json!(null),
            serde_json::json!(["admin"]),
        ] {
            file["scopes"] = serde_json::json!({ "0011223344556677": garbage.clone() });
            std::fs::write(store.path(), serde_json::to_vec(&file).expect("encode"))
                .expect("write");
            assert_eq!(
                scope_of(&store, "0011223344556677"),
                Some(KeyScope::Inference),
                "{garbage}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_records_own_scope_wins_over_the_mirror() {
        let (dir, store) = store("mirror-record-wins");
        let (record, _) = store
            .create("chat", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let mut file = raw(&store);
        file["scopes"][&record.id] = serde_json::json!("admin");
        std::fs::write(store.path(), serde_json::to_vec(&file).expect("encode")).expect("write");
        assert_eq!(scope_of(&store, &record.id), Some(KeyScope::Inference));

        // And the next write corrects the mirror from the record.
        assert!(
            store
                .set_limit(&record.id, RateLimit::default())
                .expect("limit")
        );
        assert_eq!(raw(&store)["scopes"][&record.id], "inference");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn revoking_and_rescoping_keep_the_mirror_in_step_with_the_records() {
        let (dir, store) = store("mirror-consistent");
        let (a, _) = store
            .create("a", RateLimit::default(), KeyScope::Inference)
            .expect("create");
        let (b, _) = store
            .create("b", RateLimit::default(), KeyScope::Admin)
            .expect("create");
        assert!(store.set_scope(&a.id, KeyScope::Admin).expect("scope"));
        assert_eq!(raw(&store)["scopes"][&a.id], "admin");
        assert!(store.revoke(&b.id).expect("revoke"));
        let after = raw(&store);
        assert!(after["scopes"].get(&b.id).is_none(), "{after}");
        assert!(store.revoke(&a.id).expect("revoke"));
        let empty = raw(&store);
        assert!(
            empty.get("scopes").is_none(),
            "an empty mirror is not written: {empty}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scopes_are_ordered_by_privilege_and_spelled_in_snake_case() {
        assert!(KeyScope::Inference < KeyScope::Admin);
        assert_eq!(KeyScope::Admin.to_string(), "admin");
        assert_eq!(KeyScope::parse("inference"), Some(KeyScope::Inference));
        assert_eq!(KeyScope::parse("Admin"), None, "the spelling is exact");
        assert_eq!(
            serde_json::to_string(&KeyScope::Inference).expect("json"),
            "\"inference\""
        );
    }
}
