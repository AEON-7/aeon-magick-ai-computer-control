//! Git Share — the same network as Model Share, for git repositories.
//!
//! Two independent parts:
//!
//! * **The forge.** An optional self-hosted git forge (Forgejo) in a container
//!   with a hard memory limit, driven through the `aeon-forge` script.
//! * **The index.** Selected *public* repositories are snapshotted as plain
//!   bare repositories, added to IPFS, signed (`aeon-repo/1`) and announced on
//!   their own gossip topic. Anyone can clone a snapshot from an IPFS gateway
//!   with stock git; another Orb can mirror one and keep following it.
//!
//! How a private repository stays private: this module never reads the forge's
//! storage and never holds a forge credential. Everything it knows about a
//! repository it learns the way an anonymous visitor would — the public API,
//! `git ls-remote` and `git fetch` without credentials — so the forge's own
//! access control decides what can be shared. A repository that stops being
//! public stops answering, and is withdrawn.
//!
//! The export folder is written by the container, a service that takes pushes
//! from the network; the supervisor is root. Snapshots are therefore copied
//! out through descriptors that never follow a link, from an allow-list of
//! paths a bare repository needs for cloning, and nothing else.

use axum::extract::Query;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use super::*;
use crate::publisher::Delegation;

const FORGE_SCRIPT: &str = "/usr/local/bin/aeon-forge";
/// Root-owned parent of the folder the container writes snapshots into.
const FORGE_BASE: &str = "/var/lib/aeon/forge";
const SHARE_DIR: &str = "/var/lib/aeon/git-share";
const ANNOUNCE_FLAG: &str = "/run/aeon/gitshare-announce";

const MAX_SNAPSHOT_FILES: usize = 200_000;
const MAX_REFS: usize = 20_000;
/// Earlier snapshots named in an entry, and kept pinned, so a mirror that is
/// mid-update can still finish.
const KEEP_PREVIOUS: usize = 2;
const SYNC_EVERY_S: u64 = 120;

fn share_file(name: &str) -> PathBuf {
    Path::new(SHARE_DIR).join(name)
}

// ── What is gossiped ─────────────────────────────────────────────────────────

/// One repository snapshot. A mirror re-announces the origin's entry exactly
/// as signed, so the index can count hosts without trusting any of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RepoEntry {
    pub cid: String,
    /// "owner/repo" as the publisher's forge names it.
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default_branch: String,
    /// Commit the default branch pointed at.
    #[serde(default)]
    pub head: String,
    /// SHA-256 over "<object id> <ref>\n" for every branch and tag, sorted by ref.
    #[serde(default)]
    pub refs_sha256: String,
    #[serde(default)]
    pub refs_count: u32,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub added_at_ms: i64,
    #[serde(default)]
    pub updated_ms: i64,
    #[serde(default)]
    pub origin_label: String,
    #[serde(default)]
    pub pub_key: String,
    #[serde(default)]
    pub pub_name: String,
    #[serde(default)]
    pub pub_sig: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<Delegation>,
    /// Earlier snapshot CIDs of the same repository, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous: Vec<String>,
}

impl RepoEntry {
    fn signed_ok(&self) -> bool {
        !self.pub_key.is_empty()
            && !self.pub_sig.is_empty()
            && crate::publisher::verify(
                &self.pub_key,
                &crate::publisher::repo_digest(&self.cid, &self.name, &self.refs_sha256, self.updated_ms),
                &self.pub_sig,
            )
    }

    /// The identity the snapshot is credited to: the user who authorised the
    /// signing Orb, or the Orb's own key.
    fn identity(&self) -> String {
        crate::publisher::identity_of(&self.pub_key, self.delegation.as_ref())
    }
}

/// "owner/repo" with the characters a forge allows in each half.
fn valid_repo_name(name: &str) -> bool {
    let mut parts = name.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !s.starts_with('.')
            && !s.starts_with('-')
            && !s.ends_with('.')
            && !s.ends_with(".git")
            && !s.contains("..")
    };
    ok(owner) && ok(repo)
}

// ── Refs ─────────────────────────────────────────────────────────────────────

/// Branches and tags from `git ls-remote` output or a repository's
/// `info/refs`: "<object id><TAB><ref>" per line. Peeled tag lines (`^{}`),
/// HEAD and every other namespace (pull requests, notes) are left out.
fn parse_refs(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines().take(MAX_REFS * 2) {
        let Some((oid, name)) = line.split_once('\t') else { continue };
        let oid = oid.trim();
        let name = name.trim();
        let hex = (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit());
        let wanted = (name.starts_with("refs/heads/") || name.starts_with("refs/tags/")) && !name.ends_with("^{}");
        if hex && wanted && !name.chars().any(|c| c.is_control() || c == ' ') && out.len() < MAX_REFS {
            out.insert(name.to_string(), oid.to_ascii_lowercase());
        }
    }
    out
}

fn refs_text(refs: &BTreeMap<String, String>) -> String {
    refs.iter().map(|(name, oid)| format!("{oid} {name}\n")).collect()
}

fn refs_digest(refs: &BTreeMap<String, String>) -> String {
    hex::encode(Sha256::digest(refs_text(refs).as_bytes()))
}

/// The branch a bare repository's HEAD names ("ref: refs/heads/main").
fn head_branch(head_file: &str) -> String {
    head_file.trim().strip_prefix("ref: refs/heads/").unwrap_or("").to_string()
}

// ── Snapshots ────────────────────────────────────────────────────────────────

/// Only what stock git needs to clone over plain HTTP. Config, hooks, logs,
/// descriptions and anything unfinished stay behind.
fn snapshot_path_ok(rel: &str) -> bool {
    if rel.split('/').any(|s| s.is_empty() || s.starts_with('.') || s.ends_with(".lock") || s.starts_with("tmp_")) {
        return false;
    }
    match rel {
        "HEAD" | "packed-refs" | "info/refs" | "objects/info/packs" => true,
        _ => {
            (rel.starts_with("refs/heads/") || rel.starts_with("refs/tags/"))
                || (rel.starts_with("objects/pack/")
                    && [".pack", ".idx"].iter().any(|e| rel.ends_with(e)))
                || {
                    // loose object: objects/ab/<38 or 62 hex>
                    let p: Vec<&str> = rel.split('/').collect();
                    p.len() == 3
                        && p[0] == "objects"
                        && p[1].len() == 2
                        && (p[2].len() == 38 || p[2].len() == 62)
                        && p[1].bytes().chain(p[2].bytes()).all(|b| b.is_ascii_hexdigit())
                }
        }
    }
}

/// Every regular file under `root` that belongs in a snapshot, with its size.
/// A symbolic link or special file anywhere is a refusal, not a skip.
fn list_snapshot(root: &Path) -> Result<Vec<(String, u64)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("read snapshot: {e}"))?;
        for ent in rd {
            let ent = ent.map_err(|e| format!("read snapshot: {e}"))?;
            let path = ent.path();
            let rel = path.strip_prefix(root).map_err(|_| "path escapes the snapshot".to_string())?.to_string_lossy().to_string();
            let ft = ent.file_type().map_err(|e| format!("stat “{rel}”: {e}"))?;
            if ft.is_symlink() {
                return Err(format!("rejected: “{rel}” is a symbolic link"));
            }
            if ft.is_dir() {
                // Folders a snapshot never needs are not even entered.
                let top = rel.split('/').next().unwrap_or("");
                if matches!(top, "objects" | "refs" | "info") {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                return Err(format!("rejected: “{rel}” is not a regular file"));
            }
            if snapshot_path_ok(&rel) {
                let size = ent.metadata().map(|m| m.len()).map_err(|e| format!("stat “{rel}”: {e}"))?;
                out.push((rel, size));
                if out.len() > MAX_SNAPSHOT_FILES {
                    return Err("this repository has too many files to snapshot".into());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Copy a prepared bare repository from `base/rel_root` into `staging`,
/// opening every file without following links. Returns the bytes copied.
fn stage_snapshot(base: &Path, rel_root: &str, staging: &Path) -> Result<u64, String> {
    let files = list_snapshot(&base.join(rel_root))?;
    if !files.iter().any(|(p, _)| p == "info/refs") || !files.iter().any(|(p, _)| p == "HEAD") {
        return Err("the snapshot is incomplete (no HEAD or info/refs)".into());
    }
    let mut total = 0u64;
    for (rel, _) in &files {
        let mut src = directory::open_nofollow(base, &format!("{rel_root}/{rel}"))?;
        let dst = staging.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .map_err(|e| format!("create “{rel}”: {e}"))?;
        total += std::io::copy(&mut src, &mut out).map_err(|e| format!("copy “{rel}”: {e}"))?;
    }
    Ok(total)
}

// ── The forge ────────────────────────────────────────────────────────────────

fn forge(args: &[&str]) -> Result<String, String> {
    if !Path::new(FORGE_SCRIPT).exists() {
        return Err("the git forge is not part of this build".into());
    }
    let out = Command::new(FORGE_SCRIPT)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("spawn {FORGE_SCRIPT}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("the git forge command failed").trim().trim_start_matches("aeon-forge: ").to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn forge_status() -> Value {
    forge(&["status"])
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| json!({"installed": false, "state": "inactive"}))
}

fn forge_active(status: &Value) -> bool {
    status.get("state").and_then(|s| s.as_str()) == Some("active")
}

fn forge_port(status: &Value) -> u16 {
    status.get("http_port").and_then(|p| p.as_u64()).filter(|p| (1..=65535).contains(p)).unwrap_or(3300) as u16
}

/// A request to the forge's API with no credentials: the answer is what any
/// visitor may see, so only public repositories are ever returned.
fn forge_public(port: u16, path: &str) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(4))
        .timeout(std::time::Duration::from_secs(15))
        .redirects(0)
        .build();
    let resp = agent
        .get(&format!("http://127.0.0.1:{port}/api/v1{path}"))
        .set("Accept", "application/json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(404, _) | ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => "not public".to_string(),
            ureq::Error::Status(code, _) => format!("the forge answered {code}"),
            other => format!("the forge is not answering yet: {other}"),
        })?;
    use std::io::Read;
    let mut body = Vec::new();
    resp.into_reader().take(4 * 1024 * 1024).read_to_end(&mut body).map_err(|e| format!("reading the forge's answer: {e}"))?;
    serde_json::from_slice(&body).map_err(|_| "the forge did not answer with JSON".to_string())
}

// ── Local state ──────────────────────────────────────────────────────────────

/// A repository on this Orb's forge that the operator chose to share.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Shared {
    #[serde(default)]
    added_at_ms: i64,
    #[serde(default)]
    cid: String,
    #[serde(default)]
    refs_sha256: String,
    #[serde(default)]
    updated_ms: i64,
    #[serde(default)]
    checked_ms: i64,
    #[serde(default)]
    error: String,
}

/// A repository this Orb mirrors from another publisher.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Mirror {
    identity: String,
    name: String,
    #[serde(default)]
    cid: String,
    #[serde(default)]
    updated_ms: i64,
    #[serde(default)]
    error: String,
}

fn read_json_file<T: serde::de::DeserializeOwned + Default>(name: &str) -> T {
    std::fs::read_to_string(share_file(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_json_file<T: Serialize>(name: &str, value: &T) -> Result<(), String> {
    std::fs::create_dir_all(SHARE_DIR).map_err(|e| format!("mkdir: {e}"))?;
    let path = share_file(name);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value).unwrap_or_default()).map_err(|e| format!("write {name}: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("write {name}: {e}"))
}

fn read_shared() -> BTreeMap<String, Shared> {
    read_json_file("shared.json")
}

fn read_mirrors() -> Vec<Mirror> {
    read_json_file("mirrors.json")
}

/// This Orb's own announcement: what it publishes and what it mirrors.
fn read_git_catalog() -> Vec<RepoEntry> {
    let raw: Vec<Value> = read_json_file("catalog.json");
    raw.iter().filter_map(|v| RepoEntry::deserialize(v).ok()).collect()
}

fn write_git_catalog(entries: &[RepoEntry]) -> Result<(), String> {
    write_json_file("catalog.json", &entries)?;
    ensure_binding();
    let _ = std::fs::create_dir_all("/run/aeon");
    let _ = std::fs::write(ANNOUNCE_FLAG, "");
    Ok(())
}

/// What other Orbs announce, one entry at a time: a malformed entry or peer
/// is skipped and the rest are kept.
fn read_network() -> Vec<(String, String, RepoEntry)> {
    let doc: Value = std::fs::read_to_string(share_file("registry.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let mut out = Vec::new();
    for (peer_id, rec) in doc.get("peers").and_then(Value::as_object).into_iter().flatten() {
        let label = rec.get("label").and_then(|l| l.as_str()).unwrap_or("").to_string();
        for m in rec.get("models").and_then(|m| m.as_array()).into_iter().flatten() {
            if let Ok(e) = RepoEntry::deserialize(m) {
                if valid_cid(&e.cid) && valid_repo_name(&e.name) {
                    out.push((peer_id.clone(), label.clone(), e));
                }
            }
        }
    }
    out
}

static PHASES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn phase_set(key: &str, text: &str) {
    if let Ok(mut m) = PHASES.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        if text.is_empty() {
            m.remove(key);
        } else {
            m.insert(key.to_string(), text.to_string());
        }
    }
}

fn phases() -> HashMap<String, String> {
    PHASES.get().and_then(|m| m.lock().ok().map(|m| m.clone())).unwrap_or_default()
}

/// One snapshot or mirror operation at a time: they share the forge, the
/// staging area and the IPFS node, and a Pi has four cores.
static BUSY: Mutex<()> = Mutex::new(());

// ── Publishing one repository ────────────────────────────────────────────────

/// What the forge shows an anonymous visitor for `name`, or why not.
fn public_refs(name: &str) -> Result<BTreeMap<String, String>, String> {
    let text = forge(&["ls-remote", name]).map_err(|e| {
        if e.contains("not public") { "this repository is no longer public".to_string() } else { e }
    })?;
    Ok(parse_refs(&text))
}

/// Snapshot `name` and publish it if its branches or tags moved. Returns the
/// CID now published, and whether it is new.
fn sync_repo(name: &str, port: u16) -> Result<(String, bool), String> {
    let mut shared = read_shared();
    let Some(mut st) = shared.get(name).cloned() else {
        return Err("this repository is not shared".into());
    };
    let now = epoch_ms();
    let refs = public_refs(name)?;
    if refs.is_empty() {
        return Err("nothing to share yet: the repository has no commits".into());
    }
    let digest = refs_digest(&refs);
    if digest == st.refs_sha256 && !st.cid.is_empty() {
        st.checked_ms = now;
        st.error.clear();
        shared.insert(name.to_string(), st.clone());
        let _ = write_json_file("shared.json", &shared);
        return Ok((st.cid, false));
    }

    // The public API confirms visibility and supplies the description. It is
    // asked without credentials, like everything else here.
    let info = forge_public(port, &format!("/repos/{name}")).map_err(|e| {
        if e == "not public" { "this repository is no longer public".to_string() } else { e }
    })?;
    if info.get("private").and_then(|p| p.as_bool()) != Some(false) || info.get("internal").and_then(|p| p.as_bool()) == Some(true) {
        return Err("this repository is no longer public".into());
    }
    let default_branch = info.get("default_branch").and_then(|b| b.as_str()).unwrap_or("main").to_string();
    if !default_branch.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/')) || default_branch.contains("..") {
        return Err("the default branch has a name that cannot be shared".into());
    }

    phase_set(name, "preparing a snapshot…");
    forge(&["export", name, &default_branch])?;

    phase_set(name, "copying the snapshot…");
    let staging = StagingDir::new("git")?;
    let rel_root = format!("export/{name}.git");
    let size = stage_snapshot(Path::new(FORGE_BASE), &rel_root, staging.path())?;

    // Sign what is actually in the snapshot, not what was listed a moment ago.
    let staged_refs = parse_refs(&std::fs::read_to_string(staging.path().join("info/refs")).unwrap_or_default());
    if staged_refs.is_empty() {
        return Err("the snapshot has no branches or tags".into());
    }
    let staged_digest = refs_digest(&staged_refs);
    let branch = head_branch(&std::fs::read_to_string(staging.path().join("HEAD")).unwrap_or_default());
    let head = staged_refs.get(&format!("refs/heads/{branch}")).cloned().unwrap_or_default();

    phase_set(name, "adding to IPFS…");
    let cid = run_script(&["add-fixed", &staging.path().to_string_lossy()])?;
    if !valid_cid(&cid) {
        return Err("ipfs add produced no CID".into());
    }

    let (_, origin_label) = crate::fleet::identity();
    let mut entry = RepoEntry {
        cid: cid.clone(),
        name: name.to_string(),
        kind: "git".into(),
        description: directory::clean_text(info.get("description").and_then(|d| d.as_str()).unwrap_or(""), 300),
        default_branch: branch,
        head,
        refs_sha256: staged_digest.clone(),
        refs_count: staged_refs.len() as u32,
        size_bytes: size,
        added_at_ms: if st.added_at_ms > 0 { st.added_at_ms } else { now },
        updated_ms: now,
        origin_label,
        ..Default::default()
    };
    let signed = crate::publisher::sign_as_orb_with(
        &crate::publisher::repo_digest(&entry.cid, &entry.name, &entry.refs_sha256, entry.updated_ms),
        true,
    )?;
    entry.pub_key = signed.pubkey;
    entry.pub_name = signed.name;
    entry.pub_sig = signed.sig;
    entry.delegation = signed.delegation;

    // Replace this Orb's earlier snapshot of the same repository.
    let mine = entry.identity();
    let mut catalog = read_git_catalog();
    let mut drop_pins = Vec::new();
    if let Some(old) = catalog.iter().find(|e| e.name == name && e.identity() == mine).cloned() {
        if old.cid != cid {
            entry.previous = std::iter::once(old.cid.clone()).chain(old.previous.iter().cloned()).take(KEEP_PREVIOUS).collect();
            drop_pins = old.previous.iter().skip(KEEP_PREVIOUS - 1).cloned().collect();
        } else {
            entry.previous = old.previous.clone();
        }
    }
    catalog.retain(|e| !(e.name == name && e.identity() == mine));
    catalog.push(entry);
    write_git_catalog(&catalog)?;
    for old in drop_pins {
        if old != cid && !catalog.iter().any(|e| e.cid == old || e.previous.contains(&old)) {
            let _ = run_script(&["unpin", &old]);
        }
    }

    st.cid = cid.clone();
    st.refs_sha256 = staged_digest;
    st.updated_ms = now;
    st.checked_ms = now;
    st.error.clear();
    if st.added_at_ms == 0 {
        st.added_at_ms = now;
    }
    shared.insert(name.to_string(), st);
    write_json_file("shared.json", &shared)?;
    Ok((cid, true))
}

/// Withdraw a repository: unpin its snapshots, drop it from the announcement,
/// remove the prepared copy.
fn unshare_repo(name: &str) {
    let mine: HashSet<String> = crate::publisher::local_keys().into_iter().collect();
    let mut catalog = read_git_catalog();
    let mirrored: HashSet<(String, String)> = read_mirrors().into_iter().map(|m| (m.identity, m.name)).collect();
    let gone: Vec<RepoEntry> = catalog
        .iter()
        .filter(|e| e.name == name && mine.contains(&e.identity()) && !mirrored.contains(&(e.identity(), e.name.clone())))
        .cloned()
        .collect();
    catalog.retain(|e| !gone.contains(e));
    let _ = write_git_catalog(&catalog);
    for e in &gone {
        for cid in std::iter::once(&e.cid).chain(e.previous.iter()) {
            if !catalog.iter().any(|k| &k.cid == cid || k.previous.contains(cid)) {
                let _ = run_script(&["unpin", cid]);
            }
        }
    }
    let mut shared = read_shared();
    shared.remove(name);
    let _ = write_json_file("shared.json", &shared);
    let _ = forge(&["drop", name]);
    phase_set(name, "");
}

fn sync_and_record(name: &str, port: u16) {
    let _guard = BUSY.lock();
    match sync_repo(name, port) {
        Ok(_) => phase_set(name, ""),
        Err(e) if e.contains("no longer public") => {
            // The forge no longer shows it to visitors: neither do we.
            unshare_repo(name);
            tracing::info!("git share: {name} is no longer public — withdrawn");
        }
        Err(e) => {
            let mut shared = read_shared();
            if let Some(st) = shared.get_mut(name) {
                st.error = e.clone();
                st.checked_ms = epoch_ms();
                let _ = write_json_file("shared.json", &shared);
            }
            phase_set(name, "");
        }
    }
}

// ── Mirroring someone else's repository ──────────────────────────────────────

/// The newest correctly signed entry for (identity, name) that anyone announces.
fn newest_announced(identity: &str, name: &str) -> Option<RepoEntry> {
    read_network()
        .into_iter()
        .map(|(_, _, e)| e)
        .filter(|e| e.name == name && e.identity() == identity && e.signed_ok())
        .max_by_key(|e| e.updated_ms)
}

/// Pin `entry`'s snapshot and check that its branches and tags are the ones
/// the publisher signed. IPFS guarantees the bytes are the CID's; this ties
/// the CID to the signed statement.
fn fetch_snapshot(entry: &RepoEntry) -> Result<(), String> {
    run_script(&["pin", &entry.cid]).map_err(|_| "could not fetch the snapshot — no host answered".to_string())?;
    let refs = run_script(&["cat", &format!("{}/info/refs", entry.cid), "8388608"]).unwrap_or_default();
    let parsed = parse_refs(&refs);
    if parsed.is_empty() || refs_digest(&parsed) != entry.refs_sha256 {
        let _ = run_script(&["unpin", &entry.cid]);
        return Err("rejected: the snapshot's branches and tags are not the ones its publisher signed".into());
    }
    Ok(())
}

fn mirror_update(identity: &str, name: &str) -> Result<bool, String> {
    let key = format!("{name} (mirror)");
    let entry = newest_announced(identity, name).ok_or("nobody is announcing this repository right now")?;
    let mut mirrors = read_mirrors();
    let idx = mirrors.iter().position(|m| m.identity == identity && m.name == name);
    if let Some(i) = idx {
        if mirrors[i].cid == entry.cid {
            return Ok(false);
        }
        // Never step back to an older snapshot than the one already held.
        if entry.updated_ms < mirrors[i].updated_ms {
            return Ok(false);
        }
    }
    phase_set(&key, "fetching the snapshot…");
    let fetched = fetch_snapshot(&entry);
    phase_set(&key, "");
    fetched?;

    let mut catalog = read_git_catalog();
    let old: Vec<String> = catalog.iter().filter(|e| e.name == name && e.identity() == identity).map(|e| e.cid.clone()).collect();
    catalog.retain(|e| !(e.name == name && e.identity() == identity));
    catalog.push(entry.clone());
    write_git_catalog(&catalog)?;
    for cid in old {
        if cid != entry.cid && !catalog.iter().any(|e| e.cid == cid) {
            let _ = run_script(&["unpin", &cid]);
        }
    }
    let rec = Mirror { identity: identity.to_string(), name: name.to_string(), cid: entry.cid.clone(), updated_ms: entry.updated_ms, error: String::new() };
    match idx {
        Some(i) => mirrors[i] = rec,
        None => mirrors.push(rec),
    }
    write_json_file("mirrors.json", &mirrors)?;
    Ok(true)
}

// ── Background loop ──────────────────────────────────────────────────────────

fn share_enabled() -> bool {
    forge(&["share-status"]).map(|s| s.contains("\"active\"")).unwrap_or(false)
}

fn tick() {
    if !Path::new(FORGE_SCRIPT).exists() || !read_config().enabled {
        return;
    }
    let mirrors = read_mirrors();
    let shared = read_shared();
    if mirrors.is_empty() && shared.is_empty() {
        return;
    }
    if !shared.is_empty() {
        let status = forge_status();
        if forge_active(&status) {
            let port = forge_port(&status);
            for name in shared.keys() {
                sync_and_record(name, port);
            }
        }
    }
    for m in mirrors {
        let _guard = BUSY.lock();
        if let Err(e) = mirror_update(&m.identity, &m.name) {
            let mut all = read_mirrors();
            if let Some(rec) = all.iter_mut().find(|x| x.identity == m.identity && x.name == m.name) {
                if rec.error != e {
                    rec.error = e;
                    let _ = write_json_file("mirrors.json", &all);
                }
            }
        }
    }
}

/// Spawned once at startup: keeps shared repositories and mirrors current.
pub async fn sync_loop() {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(SYNC_EVERY_S)).await;
        let _ = tokio::task::spawn_blocking(tick).await;
    }
}

// ── HTTP handlers (all under /api/git/, admin only) ──────────────────────────

async fn blocking<F: FnOnce() -> Value + Send + 'static>(f: F) -> Json<Value> {
    Json(tokio::task::spawn_blocking(f).await.unwrap_or_else(|_| json!({"ok": false, "err": "task failed"})))
}

/// GET /api/git/status — the forge, the index, and what this Orb shares.
pub async fn status(State(_s): State<AppState>) -> Json<Value> {
    blocking(|| {
        let forge = forge_status();
        let shared = read_shared();
        let mirrors = read_mirrors();
        json!({
            "ok": true,
            "available": Path::new(FORGE_SCRIPT).exists(),
            "ipfs": read_config().enabled,
            "forge": forge,
            "share": {"active": share_enabled(), "shared": shared.len(), "mirrors": mirrors.len()},
            "phases": phases(),
        })
    })
    .await
}

#[derive(Deserialize)]
pub struct ForgeReq {
    #[serde(default)]
    pub memory_mb: Option<u32>,
    #[serde(default)]
    pub root_url: Option<String>,
}

/// POST /api/git/forge/enable — install (first time) and start the forge.
/// Returns at once; `status.phases.forge` reports progress.
pub async fn forge_enable(State(_s): State<AppState>, Json(req): Json<ForgeReq>) -> Json<Value> {
    if let Some(mb) = req.memory_mb {
        if !(256..=4096).contains(&mb) {
            return Json(json!({"ok": false, "err": "choose a memory limit between 256 and 4096 MB"}));
        }
    }
    phase_set("forge", "starting the git forge (the first start downloads it)…");
    tokio::task::spawn_blocking(move || {
        if let Some(mb) = req.memory_mb {
            let _ = forge(&["set", "memory", &mb.to_string()]);
        }
        match forge(&["up"]) {
            Ok(_) => phase_set("forge", ""),
            Err(e) => phase_set("forge", &format!("error: {e}")),
        }
    });
    Json(json!({"ok": true}))
}

/// POST /api/git/forge/disable — stop the forge. Repositories stay on disk and
/// published snapshots stay on IPFS.
pub async fn forge_disable(State(_s): State<AppState>) -> Json<Value> {
    blocking(|| match forge(&["down"]) {
        Ok(_) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "err": e}),
    })
    .await
}

/// POST /api/git/forge/settings {memory_mb?, root_url?} — applied with a restart.
pub async fn forge_settings(State(_s): State<AppState>, Json(req): Json<ForgeReq>) -> Json<Value> {
    blocking(move || {
        if let Some(mb) = req.memory_mb {
            if !(256..=4096).contains(&mb) {
                return json!({"ok": false, "err": "choose a memory limit between 256 and 4096 MB"});
            }
            if let Err(e) = forge(&["set", "memory", &mb.to_string()]) {
                return json!({"ok": false, "err": e});
            }
        }
        if let Some(url) = req.root_url {
            if let Err(e) = forge(&["set", "root-url", url.trim()]) {
                return json!({"ok": false, "err": e});
            }
        }
        match forge(&["restart"]) {
            Ok(_) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "err": e}),
        }
    })
    .await
}

#[derive(Deserialize)]
pub struct AdminReq {
    pub username: String,
    pub email: String,
}

/// POST /api/git/forge/admin — create a forge administrator. The forge invents
/// a one-time password, returned here once and stored nowhere; the forge makes
/// the operator replace it at first sign-in.
pub async fn forge_admin(State(_s): State<AppState>, Json(req): Json<AdminReq>) -> Json<Value> {
    let user_ok = !req.username.is_empty()
        && req.username.len() <= 40
        && req.username.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let mail_ok = req.email.len() <= 254 && req.email.contains('@') && !req.email.chars().any(|c| c.is_control() || c.is_whitespace());
    if !user_ok || !mail_ok {
        return Json(json!({"ok": false, "err": "enter a user name (letters, digits, . _ -) and an e-mail address"}));
    }
    blocking(move || match forge(&["admin-create", &req.username, &req.email]) {
        Ok(pw) if !pw.is_empty() => json!({"ok": true, "username": req.username, "one_time_password": pw}),
        Ok(_) => json!({"ok": false, "err": "the forge did not report a password"}),
        Err(e) => json!({"ok": false, "err": e}),
    })
    .await
}

/// POST /api/git/share/enable | disable — join or leave the Git Share index.
pub async fn share_enable(State(_s): State<AppState>) -> Json<Value> {
    if !read_config().enabled {
        return Json(json!({"ok": false, "err": "IPFS is off — enable it first"}));
    }
    blocking(|| match forge(&["share-up"]) {
        Ok(_) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "err": e}),
    })
    .await
}

pub async fn share_disable(State(_s): State<AppState>) -> Json<Value> {
    blocking(|| match forge(&["share-down"]) {
        Ok(_) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "err": e}),
    })
    .await
}

/// GET /api/git/repos — the forge's public repositories and which are shared.
/// Private repositories are not listed: the forge is asked as a visitor.
pub async fn repos(State(_s): State<AppState>) -> Json<Value> {
    blocking(|| {
        let status = forge_status();
        let shared = read_shared();
        let mut rows = Vec::new();
        let mut err = String::new();
        if forge_active(&status) {
            let port = forge_port(&status);
            for page in 1..=10 {
                match forge_public(port, &format!("/repos/search?limit=50&page={page}&sort=updated&order=desc")) {
                    Ok(v) => {
                        let list = v.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default();
                        let n = list.len();
                        for r in list {
                            let name = r.get("full_name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                            if !valid_repo_name(&name) || r.get("private").and_then(|p| p.as_bool()) != Some(false) {
                                continue;
                            }
                            let st = shared.get(&name);
                            rows.push(json!({
                                "name": name,
                                "description": directory::clean_text(r.get("description").and_then(|d| d.as_str()).unwrap_or(""), 300),
                                "default_branch": r.get("default_branch"),
                                "empty": r.get("empty").and_then(|e| e.as_bool()).unwrap_or(false),
                                "updated_at": r.get("updated_at"),
                                "size_kb": r.get("size"),
                                "shared": st.is_some(),
                                "cid": st.map(|s| s.cid.clone()).unwrap_or_default(),
                                "published_ms": st.map(|s| s.updated_ms).unwrap_or(0),
                                "checked_ms": st.map(|s| s.checked_ms).unwrap_or(0),
                                "error": st.map(|s| s.error.clone()).unwrap_or_default(),
                            }));
                        }
                        if n < 50 {
                            break;
                        }
                    }
                    Err(e) => {
                        err = e;
                        break;
                    }
                }
            }
        }
        // A shared repository the forge no longer lists is still shown, so it can be withdrawn.
        for (name, st) in &shared {
            if !rows.iter().any(|r| r["name"] == *name) {
                rows.push(json!({"name": name, "shared": true, "cid": st.cid, "published_ms": st.updated_ms, "checked_ms": st.checked_ms,
                                 "error": if st.error.is_empty() { "not listed by the forge right now".to_string() } else { st.error.clone() }}));
            }
        }
        json!({"ok": true, "repos": rows, "err": err, "phases": phases(), "forge_active": forge_active(&status)})
    })
    .await
}

#[derive(Deserialize)]
pub struct RepoReq {
    pub name: String,
}

/// POST /api/git/repos/share {name} — start sharing one public repository.
pub async fn repo_share(State(_s): State<AppState>, Json(req): Json<RepoReq>) -> Json<Value> {
    if !valid_repo_name(&req.name) {
        return Json(json!({"ok": false, "err": "that is not an owner/repository name"}));
    }
    if !read_config().enabled {
        return Json(json!({"ok": false, "err": "IPFS is off — enable it first"}));
    }
    blocking(move || {
        let status = forge_status();
        if !forge_active(&status) {
            return json!({"ok": false, "err": "the git forge is not running"});
        }
        let port = forge_port(&status);
        // Asked as a visitor: a private repository answers "not found".
        match forge_public(port, &format!("/repos/{}", req.name)) {
            Ok(info) if info.get("private").and_then(|p| p.as_bool()) == Some(false) => {}
            _ => return json!({"ok": false, "err": "only a public repository can be shared — this one is private or does not exist"}),
        }
        let mut shared = read_shared();
        shared.entry(req.name.clone()).or_insert_with(|| Shared { added_at_ms: epoch_ms(), ..Default::default() });
        if let Err(e) = write_json_file("shared.json", &shared) {
            return json!({"ok": false, "err": e});
        }
        let _ = forge(&["share-up"]);
        phase_set(&req.name, "queued…");
        let name = req.name.clone();
        std::thread::spawn(move || sync_and_record(&name, port));
        json!({"ok": true})
    })
    .await
}

/// POST /api/git/repos/unshare {name} — withdraw it from IPFS and the index.
pub async fn repo_unshare(State(_s): State<AppState>, Json(req): Json<RepoReq>) -> Json<Value> {
    if !valid_repo_name(&req.name) {
        return Json(json!({"ok": false, "err": "that is not an owner/repository name"}));
    }
    blocking(move || {
        let _guard = BUSY.lock();
        unshare_repo(&req.name);
        json!({"ok": true})
    })
    .await
}

/// POST /api/git/repos/sync {name} — check for new commits now.
pub async fn repo_sync(State(_s): State<AppState>, Json(req): Json<RepoReq>) -> Json<Value> {
    if !valid_repo_name(&req.name) || !read_shared().contains_key(&req.name) {
        return Json(json!({"ok": false, "err": "this repository is not shared"}));
    }
    blocking(move || {
        let status = forge_status();
        if !forge_active(&status) {
            return json!({"ok": false, "err": "the git forge is not running"});
        }
        phase_set(&req.name, "queued…");
        let port = forge_port(&status);
        std::thread::spawn(move || sync_and_record(&req.name, port));
        json!({"ok": true})
    })
    .await
}

/// GET /api/git/network — repositories announced on Git Share, signed ones only.
pub async fn network(State(_s): State<AppState>) -> Json<Value> {
    blocking(|| {
        let mine: HashSet<String> = crate::publisher::local_keys().into_iter().collect();
        let mirrors = read_mirrors();
        let own = read_git_catalog();
        let self_id = self_peer_id();
        // (identity, name) → newest valid entry + who hosts it
        let mut groups: BTreeMap<(String, String), (RepoEntry, HashSet<String>)> = BTreeMap::new();
        let all = own.iter().cloned().map(|e| (self_id.clone(), String::new(), e)).chain(read_network());
        for (peer, _label, e) in all {
            if !e.signed_ok() {
                continue;
            }
            let key = (e.identity(), e.name.clone());
            let slot = groups.entry(key).or_insert_with(|| (e.clone(), HashSet::new()));
            if e.updated_ms > slot.0.updated_ms {
                slot.0 = e;
            }
            slot.1.insert(peer);
        }
        let rows: Vec<Value> = groups
            .into_iter()
            .map(|((identity, name), (e, hosts))| {
                let mirror = mirrors.iter().find(|m| m.identity == identity && m.name == name);
                json!({
                    "entry": e, "identity": identity, "fp": identity.get(..12).unwrap_or(&identity),
                    "delegated": e.delegation.is_some(), "hosts": hosts.len(),
                    "mine": mine.contains(&identity) && mirror.is_none(),
                    "mirrored": mirror.is_some(),
                    "mirror_cid": mirror.map(|m| m.cid.clone()).unwrap_or_default(),
                    "mirror_error": mirror.map(|m| m.error.clone()).unwrap_or_default(),
                    "held_here": hosts.contains(&self_id),
                })
            })
            .collect();
        json!({"ok": true, "repos": rows, "phases": phases(), "active": share_enabled()})
    })
    .await
}

#[derive(Deserialize)]
pub struct MirrorReq {
    pub identity: String,
    pub name: String,
}

/// POST /api/git/mirror {identity, name} — hold a copy of someone's repository
/// and follow their updates.
pub async fn mirror(State(_s): State<AppState>, Json(req): Json<MirrorReq>) -> Json<Value> {
    if !valid_repo_name(&req.name) || !directory::is_hex(&req.identity, 64) {
        return Json(json!({"ok": false, "err": "unknown repository"}));
    }
    if !read_config().enabled {
        return Json(json!({"ok": false, "err": "IPFS is off — enable it first"}));
    }
    if crate::publisher::is_local_key(&req.identity) {
        return Json(json!({"ok": false, "err": "that is your own repository — it is already held here"}));
    }
    let key = format!("{} (mirror)", req.name);
    phase_set(&key, "queued…");
    std::thread::spawn(move || {
        let _guard = BUSY.lock();
        match mirror_update(&req.identity, &req.name) {
            Ok(_) => phase_set(&key, ""),
            Err(e) => phase_set(&key, &format!("error: {e}")),
        }
    });
    Json(json!({"ok": true}))
}

/// POST /api/git/unmirror {identity, name} — stop holding and following it.
pub async fn unmirror(State(_s): State<AppState>, Json(req): Json<MirrorReq>) -> Json<Value> {
    blocking(move || {
        let _guard = BUSY.lock();
        let mut mirrors = read_mirrors();
        mirrors.retain(|m| !(m.identity == req.identity && m.name == req.name));
        if let Err(e) = write_json_file("mirrors.json", &mirrors) {
            return json!({"ok": false, "err": e});
        }
        let mut catalog = read_git_catalog();
        let gone: Vec<String> = catalog.iter().filter(|e| e.name == req.name && e.identity() == req.identity).map(|e| e.cid.clone()).collect();
        catalog.retain(|e| !(e.name == req.name && e.identity() == req.identity));
        let _ = write_git_catalog(&catalog);
        for cid in gone {
            if !catalog.iter().any(|e| e.cid == cid) {
                let _ = run_script(&["unpin", &cid]);
            }
        }
        phase_set(&format!("{} (mirror)", req.name), "");
        json!({"ok": true})
    })
    .await
}

#[derive(Deserialize)]
pub struct PublishQuery {
    #[serde(default)]
    pub set_root_url: Option<bool>,
}

/// POST /api/git/forge/onion — publish the forge's web address as a Tor hidden
/// service (through the existing hidden-services feature).
pub async fn forge_onion(State(s): State<AppState>, Query(q): Query<PublishQuery>) -> Json<Value> {
    let status = tokio::task::spawn_blocking(forge_status).await.unwrap_or(Value::Null);
    if !forge_active(&status) {
        return Json(json!({"ok": false, "err": "start the git forge first"}));
    }
    let made = crate::onions::create(
        State(s),
        Json(crate::onions::CreateReq { nickname: "git-forge".into(), local_port: forge_port(&status), virt_port: Some(80) }),
    )
    .await
    .0;
    if made.get("ok").and_then(|o| o.as_bool()) != Some(true) {
        return Json(made);
    }
    let onion = made.pointer("/service/onion").and_then(|o| o.as_str()).unwrap_or("").to_string();
    if q.set_root_url == Some(true) && !onion.is_empty() {
        let url = format!("http://{onion}/");
        let _ = tokio::task::spawn_blocking(move || {
            let _ = forge(&["set", "root-url", &url]);
            let _ = forge(&["restart"]);
        })
        .await;
    }
    Json(json!({"ok": true, "onion": onion, "service": made.get("service")}))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("aeon-git-{tag}-{}-{}", std::process::id(), new_draft_id()));
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const A: &str = "2f1a6cbd0c9c2d8a1f3e4b5a69788796a5b4c3d2";
    const B: &str = "9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a291807";

    #[test]
    fn repository_names_are_owner_slash_repo_and_nothing_else() {
        for ok in ["alice/example", "Org-1/my.repo_2", "a/b"] {
            assert!(valid_repo_name(ok), "{ok}");
        }
        for bad in ["alice", "alice/", "/repo", "a/b/c", "../etc", "a/..", "a/.hidden", "a/repo.git", "a/-x", "a b/c", "a/b;rm", "a/b\n", ""] {
            assert!(!valid_repo_name(bad), "{bad:?} should be refused");
        }
    }

    #[test]
    fn only_branches_and_tags_are_counted_and_the_digest_ignores_order() {
        let ls = format!("{A}\tHEAD\n{A}\trefs/heads/main\n{B}\trefs/tags/v1.0\n{A}\trefs/tags/v1.0^{{}}\n{B}\trefs/pull/7/head\n{B}\trefs/notes/commits\nnot a line\nzz\trefs/heads/bad\n");
        let refs = parse_refs(&ls);
        assert_eq!(refs.keys().cloned().collect::<Vec<_>>(), ["refs/heads/main", "refs/tags/v1.0"]);
        assert_eq!(refs_text(&refs), format!("{A} refs/heads/main\n{B} refs/tags/v1.0\n"));
        // The same refs as a repository's info/refs lists them, in another order.
        let info = format!("{B}\trefs/tags/v1.0\n{A}\trefs/tags/v1.0^{{}}\n{A}\trefs/heads/main\n");
        assert_eq!(refs_digest(&parse_refs(&info)), refs_digest(&refs));
        // The published vector uses the same rule.
        let v: Value = serde_json::from_str(include_str!("../../../docs/model-share-vectors.json")).unwrap();
        assert_eq!(v["repo"]["refs_sha256"], refs_digest(&refs));
        assert_eq!(head_branch("ref: refs/heads/main\n"), "main");
        assert_eq!(head_branch(A), "");
    }

    #[test]
    fn a_snapshot_carries_what_cloning_needs_and_nothing_else() {
        for ok in [
            "HEAD", "packed-refs", "info/refs", "objects/info/packs", "refs/heads/main", "refs/heads/feat/x", "refs/tags/v1",
            "objects/pack/pack-1234.pack", "objects/pack/pack-1234.idx", "objects/2f/1a6cbd0c9c2d8a1f3e4b5a69788796a5b4c3d2",
        ] {
            assert!(snapshot_path_ok(ok), "{ok}");
        }
        for bad in [
            "config", "description", "hooks/post-receive", "logs/HEAD", "FETCH_HEAD", "info/exclude", "objects/info/alternates",
            "objects/pack/pack-1234.rev", "objects/pack/pack-1234.bitmap",
            "objects/pack/tmp_pack_x", "objects/pack/pack-1.pack.lock", "refs/pull/1/head", "refs/heads/.hidden", "objects/zz/nothex",
            "objects/2f/short", "refs/heads/main.lock", ".git/config",
        ] {
            assert!(!snapshot_path_ok(bad), "{bad} should be left behind");
        }
    }

    fn bare_repo(tag: &str) -> Tmp {
        let tmp = Tmp::new(tag);
        let r = tmp.0.join("export/alice/example.git");
        for d in ["info", "objects/info", "objects/pack", "objects/2f", "refs/heads", "hooks", "logs"] {
            std::fs::create_dir_all(r.join(d)).unwrap();
        }
        std::fs::write(r.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(r.join("info/refs"), format!("{A}\trefs/heads/main\n")).unwrap();
        std::fs::write(r.join("objects/info/packs"), "P pack-1.pack\n\n").unwrap();
        std::fs::write(r.join("objects/pack/pack-1.pack"), b"PACK....").unwrap();
        std::fs::write(r.join("objects/pack/pack-1.idx"), b"idx").unwrap();
        std::fs::write(r.join("objects/2f/1a6cbd0c9c2d8a1f3e4b5a69788796a5b4c3d2"), b"x").unwrap();
        std::fs::write(r.join("refs/heads/main"), format!("{A}\n")).unwrap();
        std::fs::write(r.join("config"), "[remote \"origin\"]\n\turl = http://forge/alice/example.git\n").unwrap();
        std::fs::write(r.join("hooks/post-receive"), "#!/bin/sh\n").unwrap();
        std::fs::write(r.join("logs/HEAD"), "log\n").unwrap();
        tmp
    }

    #[test]
    fn staging_copies_the_repository_without_its_config_hooks_or_logs() {
        let tmp = bare_repo("ok");
        let staging = tmp.0.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let bytes = stage_snapshot(&tmp.0, "export/alice/example.git", &staging).unwrap();
        assert!(bytes > 0);
        let listed: Vec<String> = list_snapshot(&staging).unwrap().into_iter().map(|(p, _)| p).collect();
        assert_eq!(listed, [
            "HEAD", "info/refs", "objects/2f/1a6cbd0c9c2d8a1f3e4b5a69788796a5b4c3d2", "objects/info/packs",
            "objects/pack/pack-1.idx", "objects/pack/pack-1.pack", "refs/heads/main",
        ]);
        assert!(!staging.join("config").exists() && !staging.join("hooks").exists() && !staging.join("logs").exists());
    }

    #[test]
    fn a_link_planted_in_the_export_folder_stops_the_snapshot() {
        // a pack replaced by a link to a file outside the repository
        let tmp = bare_repo("link");
        let secret = tmp.0.join("secret");
        std::fs::write(&secret, b"private").unwrap();
        let pack = tmp.0.join("export/alice/example.git/objects/pack/pack-1.pack");
        std::fs::remove_file(&pack).unwrap();
        std::os::unix::fs::symlink(&secret, &pack).unwrap();
        let staging = tmp.0.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        assert!(stage_snapshot(&tmp.0, "export/alice/example.git", &staging).unwrap_err().starts_with("rejected:"));

        // the repository folder itself replaced by a link
        let tmp = bare_repo("link-root");
        let real = tmp.0.join("export/alice/example.git");
        let moved = tmp.0.join("elsewhere.git");
        std::fs::rename(&real, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &real).unwrap();
        let staging = tmp.0.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        assert!(stage_snapshot(&tmp.0, "export/alice/example.git", &staging).is_err());

        // an unfinished export is refused
        let tmp = bare_repo("partial");
        std::fs::remove_file(tmp.0.join("export/alice/example.git/info/refs")).unwrap();
        let staging = tmp.0.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        assert!(stage_snapshot(&tmp.0, "export/alice/example.git", &staging).unwrap_err().contains("incomplete"));
    }

    #[test]
    fn an_entry_is_only_listed_when_its_signature_covers_cid_name_refs_and_time() {
        let refs = parse_refs(&format!("{A}\trefs/heads/main\n"));
        let mut e = RepoEntry {
            cid: "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi".into(),
            name: "alice/example".into(),
            refs_sha256: refs_digest(&refs),
            updated_ms: 1_760_000_000_005,
            ..Default::default()
        };
        assert!(!e.signed_ok(), "unsigned");
        let s = crate::publisher::sign_as_orb_with(&crate::publisher::repo_digest(&e.cid, &e.name, &e.refs_sha256, e.updated_ms), false).unwrap();
        e.pub_key = s.pubkey;
        e.pub_sig = s.sig;
        assert!(e.signed_ok());
        assert_eq!(e.identity(), e.pub_key);
        // Unsigned fields may change; anything the statement names may not.
        let mut cosmetic = e.clone();
        cosmetic.description = "changed".into();
        assert!(cosmetic.signed_ok());
        for change in [
            |x: &mut RepoEntry| x.cid = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdX".into(),
            |x: &mut RepoEntry| x.name = "mallory/example".into(),
            |x: &mut RepoEntry| x.refs_sha256 = "00".repeat(32),
            |x: &mut RepoEntry| x.updated_ms += 1,
        ] {
            let mut bad = e.clone();
            change(&mut bad);
            assert!(!bad.signed_ok());
        }
        // A model publication signature over the same fields is not a repository signature.
        let model = crate::publisher::sign_as_orb_with(&crate::publisher::publication_digest(&e.cid, &e.name, &e.refs_sha256, e.updated_ms), false).unwrap();
        let mut replay = e.clone();
        replay.pub_sig = model.sig;
        assert!(!replay.signed_ok());
    }
}
