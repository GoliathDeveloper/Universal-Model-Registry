//! Remote-access API keys (bearer tokens) for exposing UMR beyond loopback.
//!
//! Keys are stored **hashed** (SHA-256 hex) in `~/.config/umr/remote-keys.json`
//! (owner-only permissions), never as plaintext: the token is returned once
//! when created. Each key has:
//!
//! * `scope`: `gateway` (inference endpoints `/v1/models`, `/v1/chat/completions`)
//!   or `admin` (management API `/api/v1/*` and everything else);
//! * `allow`: optional list of registry deployment ids the key may route to
//!   (gateway scope only; `None` = all deployments).
//!
//! Loopback access is unaffected: a token is only required when UMR is bound to
//! a non-loopback address (`--allow-remote`), and binding remotely fails closed
//! when no keys exist.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use umr_core::error::{Error, Result};

/// Scope of a remote-access key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyScope {
    /// Inference gateway only (`/v1/models`, `/v1/chat/completions`).
    Gateway,
    /// Management API (`/api/v1/*`) and inference.
    Admin,
}

impl KeyScope {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyScope::Gateway => "gateway",
            KeyScope::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gateway" => Some(KeyScope::Gateway),
            "admin" => Some(KeyScope::Admin),
            _ => None,
        }
    }
}

/// One stored remote-access key (hash only — never the plaintext token).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteKeyRecord {
    /// Stable key id (e.g. `key_ab12cd34ef56`).
    pub id: String,
    /// Human label (e.g. "laptop").
    pub label: String,
    /// SHA-256 hex of the bearer token.
    pub token_hash: String,
    /// Key scope.
    pub scope: KeyScope,
    /// Optional deployment allow-list (gateway scope; `None` = all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Creation time (unix seconds).
    pub created_at: u64,
}

/// On-disk remote-key store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteKeyStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub keys: Vec<RemoteKeyRecord>,
}

fn default_version() -> u32 {
    1
}

impl Default for RemoteKeyStore {
    fn default() -> Self {
        Self {
            version: 1,
            keys: Vec::new(),
        }
    }
}

/// Result of creating a key: the record and the plaintext token (shown once).
#[derive(Clone, Debug)]
pub struct CreatedKey {
    pub record: RemoteKeyRecord,
    pub token: String,
}

/// Default key-store path: `<home>/.config/umr/remote-keys.json`.
pub fn default_remote_keys_path(home: &Path) -> PathBuf {
    home.join(".config").join("umr").join("remote-keys.json")
}

impl RemoteKeyStore {
    /// Load the store from `path` (missing file → empty store).
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| Error::Validation(format!("invalid remote-keys file: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::io(path.display().to_string(), e)),
        }
    }

    /// Persist atomically (temp file + rename; owner-only permissions).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent.display().to_string(), e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Validation(format!("could not serialise remote keys: {e}")))?;
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&tmp, json).map_err(|e| Error::io(tmp.display().to_string(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            Error::io(path.display().to_string(), e)
        })
    }

    /// Create a new key, returning the record and the plaintext token once.
    pub fn create(
        &mut self,
        label: &str,
        scope: KeyScope,
        allow: Option<Vec<String>>,
    ) -> CreatedKey {
        let token = generate_token();
        let hash = sha256_hex(token.as_bytes());
        let mut id = format!("key_{}", &hash[..12]);
        if self.keys.iter().any(|k| k.id == id) {
            let mut counter = 1u32;
            loop {
                id = format!("key_{}_{}", &hash[..10], counter);
                if !self.keys.iter().any(|k| k.id == id) {
                    break;
                }
                counter += 1;
            }
        }
        let allow = allow.map(|list| {
            let mut out: Vec<String> = Vec::new();
            for item in list {
                let item = item.trim().to_string();
                if !item.is_empty() && !out.contains(&item) {
                    out.push(item);
                }
            }
            out
        });
        let record = RemoteKeyRecord {
            id,
            label: label.trim().to_string(),
            token_hash: hash,
            scope,
            allow,
            created_at: unix_now(),
        };
        self.keys.push(record.clone());
        CreatedKey { record, token }
    }

    /// Remove a key by id. Returns `true` if a key was removed.
    pub fn revoke(&mut self, id: &str) -> bool {
        let before = self.keys.len();
        self.keys.retain(|k| k.id != id);
        self.keys.len() != before
    }

    /// Find the key matching a plaintext bearer token (constant-time hash compare).
    pub fn authenticate(&self, token: &str) -> Option<&RemoteKeyRecord> {
        if token.is_empty() {
            return None;
        }
        let hash = sha256_hex(token.as_bytes());
        self.keys
            .iter()
            .find(|k| constant_time_eq(k.token_hash.as_bytes(), hash.as_bytes()))
    }

    /// Whether any keys are configured.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Load the store at `path` and authenticate `token` against it.
pub fn authenticate_at(path: &Path, token: &str) -> Option<RemoteKeyRecord> {
    let store = RemoteKeyStore::load(path).ok()?;
    store.authenticate(token).cloned()
}

/// Whether a `Host` header value is acceptable (loopback or IP literal only;
/// arbitrary DNS names are rejected to block DNS rebinding).
pub fn host_header_allowed(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return true;
    }
    let name = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if h.matches(':').count() == 1 {
        h.split(':').next().unwrap_or("")
    } else {
        h
    };
    if name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1" {
        return true;
    }
    name.parse::<std::net::IpAddr>().is_ok()
}

/// Whether an `Origin` header value is acceptable for a state-changing request
/// (loopback or IP-literal origins only; `null` and DNS names are rejected).
pub fn origin_header_allowed(origin: &str) -> bool {
    let o = origin.trim();
    if o.is_empty() {
        return true;
    }
    if o.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((_, rest)) = o.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    host_header_allowed(authority)
}

// ---------------------------------------------------------------------------
// SHA-256 (small, dependency-free) + token generation
// ---------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Lowercase hex SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    sha256_bytes(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_bytes(n: usize) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = vec![0u8; n];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{t}:{}:{c}", std::process::id());
    let mut out: Vec<u8> = sha256_bytes(seed.as_bytes()).to_vec();
    while out.len() < n {
        let next = sha256_bytes(&out);
        out.extend_from_slice(&next);
    }
    out.truncate(n);
    out
}

fn generate_token() -> String {
    let bytes = random_bytes(20);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("umr_{hex}")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn create_authenticate_revoke_roundtrip() {
        let mut store = RemoteKeyStore::default();
        let created = store.create(
            "laptop",
            KeyScope::Gateway,
            Some(vec!["dep-a".into(), "dep-a".into(), " dep-b ".into()]),
        );
        assert!(created.token.starts_with("umr_"));
        assert_eq!(created.token.len(), 44);
        assert_eq!(
            created.record.allow,
            Some(vec!["dep-a".into(), "dep-b".into()])
        );
        // plaintext token is never stored
        let serialized = serde_json::to_string(&store).unwrap();
        assert!(!serialized.contains(&created.token));
        assert!(serialized.contains(&created.record.token_hash));

        let found = store.authenticate(&created.token).expect("token matches");
        assert_eq!(found.id, created.record.id);
        assert!(store.authenticate("umr_wrong").is_none());
        assert!(store.authenticate("").is_none());

        assert!(store.revoke(&created.record.id));
        assert!(store.authenticate(&created.token).is_none());
        assert!(!store.revoke(&created.record.id));
    }

    #[test]
    fn load_save_roundtrip_and_permissions() {
        let dir = std::env::temp_dir().join(format!("umr-remote-keys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("remote-keys.json");
        let mut store = RemoteKeyStore::load(&path).expect("missing file → default");
        assert!(store.is_empty());
        let created = store.create("admin", KeyScope::Admin, None);
        store.save(&path).expect("save");
        let loaded = RemoteKeyStore::load(&path).expect("load");
        assert_eq!(loaded.keys.len(), 1);
        assert_eq!(loaded.keys[0].scope, KeyScope::Admin);
        assert!(loaded.authenticate(&created.token).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_and_origin_checks() {
        assert!(host_header_allowed("127.0.0.1:8787"));
        assert!(host_header_allowed("localhost:8787"));
        assert!(host_header_allowed("[::1]:8787"));
        assert!(host_header_allowed("192.168.1.20:8765"));
        assert!(!host_header_allowed("evil.example.com:8787"));
        assert!(origin_header_allowed("http://127.0.0.1:8787"));
        assert!(origin_header_allowed("http://localhost:8787"));
        assert!(origin_header_allowed("http://192.168.1.20:8787"));
        assert!(!origin_header_allowed("https://evil.example.com"));
        assert!(!origin_header_allowed("null"));
        assert!(!origin_header_allowed("not-an-origin"));
    }
}
