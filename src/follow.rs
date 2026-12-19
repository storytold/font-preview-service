//! `font-preview-service sync --follow`: moves the mirror to the newest signed index record.
//!
//! The index repository publishes each change as a signed record (`index-pin.json` and its
//! `.sig`, see its `docs/signing.md`). A follow run
//!
//! 1. reads the key list and the record from the repository's latest release and verifies them
//!    with the compiled-in keys (craft-font-store's [`Trust`]);
//! 2. refuses a record that is not newer than the one the volume serves, or older than
//!    `INDEX_ISSUED` (the deployment pin's own record: the floor of a fresh volume);
//! 3. syncs the record's commit exactly as `sync` does for the pin and switches `current`;
//! 4. only then saves the record and its signature, which `/v1/index-pin.json` and `.sig` serve.
//!
//! Any failure keeps `current` and the record already served. The service holds no private key:
//! it republishes signed bytes it has verified.

use crate::store::Store;
use crate::sync::{Config, Fetch, lock, run};
use craft_font_store::{
    Accepted, KEY_LIST, MAX_ENVELOPE_BYTES, MAX_KEY_LIST_BYTES, MAX_RECORD_BYTES, PIN_RECORD,
    SIGNATURE_SUFFIX, SignedError, SignedIndex, SignedRecord, Trust,
};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::PathBuf;

/// A signed file's exact bytes and its signature envelope's.
pub type Signed = (Vec<u8>, Vec<u8>);

/// The record and signature `/v1/index-pin.json` and `.sig` serve, in one file at the volume's
/// root so a crash leaves the old pair or the new one: `{"file": "<record>", "signature": "<envelope>"}`.
pub const SAVED_RECORD: &str = "index-pin.json.saved";
/// The accepted key list, saved the same way.
pub const SAVED_KEYS: &str = "index-keys.json.saved";

/// What the follow run reads besides [`Config`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// `INDEX_ISSUED`, optional: the `issued` of the deployment pin's signed record, in Unix
    /// seconds. A record at or below it is refused as older than the pin. Without it, a fresh
    /// volume accepts any record the keys sign.
    pub issued_floor: u64,
    /// `--offline-ok`: when the release can't be reached (network error, timeout, 5xx, rate
    /// limit) and `current` already holds a generation built from a verified record at or above
    /// `issued_floor`, log a warning and succeed. A record that is reached but refused still fails.
    pub offline_ok: bool,
}

impl Options {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let issued_floor = match get("INDEX_ISSUED").filter(|v| !v.is_empty()) {
            None => 0,
            Some(v) => v
                .parse()
                .map_err(|_| format!("INDEX_ISSUED `{v}` is not a number of Unix seconds"))?,
        };
        Ok(Self {
            issued_floor,
            offline_ok: false,
        })
    }
}

/// How a follow run ended without an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Followed {
    /// The release could not be reached; the generation built from a verified record stays.
    Offline { issued: u64 },
    /// The mirror already served the newest record.
    UpToDate { issued: u64 },
    /// A newer record was synced and `current` switched to it.
    Moved { issued: u64, commit: String },
}

#[derive(Serialize, Deserialize)]
struct SavedPair {
    file: String,
    signature: String,
}

fn saved_path(store: &Store, name: &str) -> PathBuf {
    store.root().join(name)
}

/// The record and signature saved for serving, as exact bytes.
pub fn saved_record(store: &Store) -> Option<Signed> {
    read_pair(&saved_path(store, SAVED_RECORD)).ok().flatten()
}

fn read_pair(path: &std::path::Path) -> Result<Option<Signed>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    let pair: SavedPair =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((pair.file.into_bytes(), pair.signature.into_bytes())))
}

fn write_pair(path: &std::path::Path, file: &[u8], signature: &[u8]) -> Result<(), String> {
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| "not UTF-8".to_string());
    let json = serde_json::to_vec(&SavedPair {
        file: text(file)?,
        signature: text(signature)?,
    })
    .map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, &json)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        match path.parent() {
            Some(dir) => std::fs::File::open(dir)?.sync_all(),
            None => Ok(()),
        }
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("writing {}: {e}", path.display())
    })
}

/// The key list and record saved on the volume, verified again, with what was dropped.
fn saved_state(store: &Store, trust: &Trust) -> (SignedIndex, Vec<String>) {
    let mut problems = Vec::new();
    let mut take = |name: &str| match read_pair(&saved_path(store, name)) {
        Ok(pair) => pair,
        Err(e) => {
            problems.push(e);
            None
        }
    };
    let (keys, record) = (take(SAVED_KEYS), take(SAVED_RECORD));
    let (index, dropped) = SignedIndex::load(trust, keys, record);
    problems.extend(dropped.iter().map(ToString::to_string));
    (index, problems)
}

fn release_url(repo: &str, file: &str) -> String {
    format!("https://github.com/{repo}/releases/latest/download/{file}")
}

/// Why a follow run failed.
enum Failure {
    /// The release could not be reached: a network error, timeout, 5xx or rate limit.
    Unreachable(String),
    /// Anything else: nothing to follow, a refused record, a failed sync.
    Refused(String),
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Self::Refused(e)
    }
}

impl Failure {
    fn message(&self) -> &str {
        match self {
            Self::Unreachable(e) | Self::Refused(e) => e,
        }
    }

    /// A fetch error as `Fetch::get` words it: `HTTP <code>`, `timed out` or a transport error.
    fn fetch(e: String) -> Self {
        let code = e.rsplit("HTTP ").next().filter(|_| e.contains("HTTP "));
        let code: Option<u16> = code.and_then(|c| c.trim().parse().ok());
        match code {
            Some(code) if code != 403 && code != 408 && code != 429 && code < 500 => {
                Self::Refused(e)
            }
            _ => Self::Unreachable(e),
        }
    }
}

/// A file of the latest release with its signature: `None` when the release has no such file.
fn fetch_signed(
    fetch: &dyn Fetch,
    repo: &str,
    name: &str,
    max: u64,
) -> Result<Option<Signed>, Failure> {
    let get = |file: &str, max: u64| {
        let url = release_url(repo, file);
        fetch
            .get(&url, max)
            .map_err(|e| Failure::fetch(format!("{url}: {e}")))
    };
    let bytes = match get(name, max) {
        Ok(bytes) => bytes,
        Err(Failure::Refused(e)) if e.ends_with("HTTP 404") => return Ok(None),
        Err(e) => return Err(e),
    };
    let signature = get(
        &format!("{name}{SIGNATURE_SUFFIX}"),
        MAX_ENVELOPE_BYTES as u64,
    )?;
    Ok(Some((bytes, signature)))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Follows the latest signed record. `trust` holds the keys (`Trust::compiled()` in production),
/// `now` is the clock in Unix seconds. `Err` is a failure to follow: `current` and the served
/// record are as before.
pub fn follow(
    cfg: &Config,
    options: &Options,
    trust: &Trust,
    fetch: &dyn Fetch,
    now: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Followed, String> {
    match follow_online(cfg, options, trust, fetch, now, log) {
        Ok(followed) => Ok(followed),
        Err(Failure::Unreachable(e)) if options.offline_ok => {
            match verified_current(cfg, options, trust, log) {
                Some(issued) => {
                    log(&format!(
                        "WARNING follow: {e}; keeping the generation built from the record issued {issued}"
                    ));
                    Ok(Followed::Offline { issued })
                }
                None => Err(format!(
                    "{e}; no generation built from a verified record to keep"
                )),
            }
        }
        Err(e) => Err(e.message().to_owned()),
    }
}

/// The `issued` of the saved record when `current` was built from it and it is not below the
/// pin's floor.
fn verified_current(
    cfg: &Config,
    options: &Options,
    trust: &Trust,
    log: &(dyn Fn(&str) + Sync),
) -> Option<u64> {
    let store = Store::new(&cfg.fonts_dir);
    let trust = trust
        .clone()
        .with_floor(options.issued_floor.max(trust.floor()));
    let (state, _) = saved_state(&store, &trust);
    let record = &state.record()?.value;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.current_manifest_path()).ok()?).ok()?;
    let built_from = manifest["index_commit"] == record.commit.as_str()
        && manifest["sources_sha256"] == record.sources_sha256.as_str();
    if !built_from {
        log("follow: current was not built from the saved record");
    }
    (built_from && record.issued >= options.issued_floor).then_some(record.issued)
}

fn follow_online(
    cfg: &Config,
    options: &Options,
    trust: &Trust,
    fetch: &dyn Fetch,
    now: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Followed, Failure> {
    if cfg.repo != trust.repo() {
        return Err(Failure::Refused(format!(
            "INDEX_REPO `{}` is not the repository whose keys are compiled in (`{}`)",
            cfg.repo,
            trust.repo()
        )));
    }
    let store = Store::new(&cfg.fonts_dir);
    let trust = trust
        .clone()
        .with_floor(options.issued_floor.max(trust.floor()));
    let (mut state, problems) = saved_state(&store, &trust);
    for problem in problems {
        log(&format!("WARNING follow: saved file dropped: {problem}"));
    }

    update_key_list(&store, &trust, &mut state, fetch, &cfg.repo, log)?;
    let keys = state.key_list().map(|k| k.value.clone());

    // A release can land between the two requests, so the record and signature may not match: one
    // more try.
    let mut attempt = 0;
    let (bytes, signature, record, accepted) = loop {
        attempt += 1;
        let (bytes, signature) =
            fetch_signed(fetch, &cfg.repo, PIN_RECORD, MAX_RECORD_BYTES as u64)?
                .ok_or_else(|| format!("the latest release of {} has no {PIN_RECORD}", cfg.repo))?;
        let checked = trust
            .verify_record(&bytes, &signature, keys.as_ref(), now)
            .and_then(|record| {
                let mut next = state.clone();
                next.accept_record(&trust, &bytes, &signature, now)
                    .map(|accepted| (record, accepted))
            });
        match checked {
            Ok((record, accepted)) => break (bytes, signature, record, accepted),
            Err(SignedError::NotSigned) if attempt == 1 => {
                log("follow: the record's signature does not match it; fetching it again");
            }
            Err(e) => return Err(format!("the latest record is refused: {e}").into()),
        }
    };
    log(&format!(
        "follow: record issued {} for index commit {}",
        record.issued, record.commit
    ));

    // The same run as `sync` with the record's commit as the pin. When `current` already holds
    // it, this is the cheap "unchanged" run.
    let target = Config {
        commit: record.commit.clone(),
        sources_sha256: record.sources_sha256.clone(),
        ..cfg.clone()
    };
    let manifest =
        run(&target, fetch, log).map_err(|e| format!("syncing {}: {e}", record.commit))?;
    if !manifest.serving() {
        return Err(Failure::Refused(format!(
            "syncing {}: {}; `current` is unchanged",
            record.commit,
            manifest
                .refused_switch
                .as_deref()
                .unwrap_or("no generation")
        )));
    }
    save_record(&store, &trust, &bytes, &signature, now, log)?;
    Ok(if accepted == Accepted::Newer || !manifest.unchanged {
        Followed::Moved {
            issued: record.issued,
            commit: record.commit,
        }
    } else {
        Followed::UpToDate {
            issued: record.issued,
        }
    })
}

/// Fetches the root-signed key list when the release has one and keeps it when it is newer than
/// the saved one. A list that is refused is logged and the saved one stays in force.
fn update_key_list(
    store: &Store,
    trust: &Trust,
    state: &mut SignedIndex,
    fetch: &dyn Fetch,
    repo: &str,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), Failure> {
    let Some((bytes, signature)) = fetch_signed(fetch, repo, KEY_LIST, MAX_KEY_LIST_BYTES as u64)?
    else {
        return Ok(());
    };
    match state.accept_key_list(trust, &bytes, &signature) {
        Ok((Accepted::Unchanged, _)) => {}
        Ok((Accepted::Newer, dropped)) => {
            log("follow: a newer key list is in force");
            let _lock = lock(store, log)?;
            write_pair(&saved_path(store, SAVED_KEYS), &bytes, &signature)?;
            if let Some(reason) = dropped {
                log(&format!(
                    "WARNING follow: the served record is dropped: {reason}"
                ));
                let path = saved_path(store, SAVED_RECORD);
                std::fs::remove_file(&path)
                    .or_else(|e| {
                        if e.kind() == ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(|e| format!("removing {}: {e}", path.display()))?;
            }
        }
        Err(e) => log(&format!(
            "WARNING follow: the key list is refused ({e}); the saved one stays in force"
        )),
    }
    Ok(())
}

/// Saves the record for serving, unless a newer one was saved since this run read the state.
fn save_record(
    store: &Store,
    trust: &Trust,
    bytes: &[u8],
    signature: &[u8],
    now: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), String> {
    let _lock = lock(store, log)?;
    let (mut state, _) = saved_state(store, trust);
    match state.accept_record(trust, bytes, signature, now) {
        Ok(_) => write_pair(&saved_path(store, SAVED_RECORD), bytes, signature),
        Err(e) => Err(format!("not saving the record: {e}")),
    }
}

/// The `record` fields the server compares with its generation.
pub fn record_head(bytes: &[u8]) -> Option<SignedRecord> {
    #[derive(Deserialize)]
    struct Head {
        repo: String,
        commit: String,
        sources_sha256: String,
        issued: u64,
        reader: String,
    }
    let h: Head = serde_json::from_slice(bytes).ok()?;
    Some(SignedRecord {
        repo: h.repo,
        commit: h.commit,
        sources_sha256: h.sources_sha256,
        issued: h.issued,
        reader: h.reader,
    })
}

/// The `sync --follow` subcommand. Returns the process exit code: 0 when the mirror serves the
/// newest record (already, or after moving to it), 1 when it could not follow (the generation
/// and record in use stay), 2 for bad configuration.
pub fn main() -> i32 {
    let get = |k: &str| std::env::var(k).ok();
    let (cfg, options) =
        match Config::from_lookup(get).and_then(|c| Ok((c, Options::from_lookup(get)?))) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("sync --follow: {e}");
                return 2;
            }
        };
    let log = |line: &str| println!("{line}");
    let options = Options {
        offline_ok: std::env::args().any(|a| a == "--offline-ok"),
        ..options
    };
    match follow(
        &cfg,
        &options,
        &Trust::compiled(),
        &crate::sync::HttpFetch::new(),
        unix_now(),
        &log,
    ) {
        Ok(Followed::Offline { issued }) => {
            println!("follow: release not reachable; serving the record issued {issued}");
            0
        }
        Ok(Followed::UpToDate { issued }) => {
            println!("follow: up to date (record issued {issued})");
            0
        }
        Ok(Followed::Moved { issued, commit }) => {
            println!("follow: now serving index commit {commit} (record issued {issued})");
            0
        }
        Err(e) => {
            println!("ERROR follow: {e}; the generation and record in use stay");
            eprintln!("sync --follow: {e}");
            1
        }
    }
}
