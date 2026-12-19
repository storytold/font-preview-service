//! `font-preview-service sync --follow`: moves the mirror to the newest signed index record.
//!
//! The index repository publishes each change as a signed record (`index-pin.json` and its
//! `.sig`, see its `docs/signing.md`). A follow run
//!
//! 1. reads the key list and the record from the repository's latest release and verifies them
//!    with the compiled-in keys (craft-font-store's [`Trust`]);
//! 2. refuses a record older than the one the volume serves or than `INDEX_ISSUED` (the
//!    deployment pin's own record: the floor of a fresh volume); a record at that `issued` is
//!    taken as the one already served;
//! 3. syncs the record's commit exactly as `sync` does for the pin and switches `current`;
//! 4. only then saves the record and its signature, which `/v1/index-pin.json` and `.sig` serve.
//!
//! Any failure keeps `current` and the record already served. The whole run holds the sync lock,
//! so a run that fetched an older record cannot switch `current` back after another one moved it
//! on. The service holds no private key: it republishes signed bytes it has verified.

use crate::store::Store;
use crate::sync::{Config, Fetch, lock, run_locked};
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
    /// seconds. A record below it is refused as older than the pin; one at it is the pin's own
    /// record, taken as already served. Without it, a fresh volume accepts any record the keys
    /// sign.
    pub issued_floor: u64,
    /// `--offline-ok`, for an init container: when following fails for any reason (an
    /// unreachable release, a refused or rolled-back record, a key list that drops the saved
    /// record, a refused sync or switch) and `current` holds a generation built from a verified
    /// record at or above `issued_floor`, log a warning and succeed. Without such a generation the
    /// run still fails.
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
    /// `--offline-ok`: following failed (the reason is logged as a warning) and `current` still
    /// holds the generation built from the verified record issued at `issued`.
    Kept { issued: u64 },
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

/// A file of the latest release with its signature: `None` when the release has no such file.
fn fetch_signed(
    fetch: &dyn Fetch,
    repo: &str,
    name: &str,
    max: u64,
) -> Result<Option<Signed>, String> {
    let get = |file: &str, max: u64| {
        let url = release_url(repo, file);
        fetch.get(&url, max).map_err(|e| format!("{url}: {e}"))
    };
    let bytes = match get(name, max) {
        Ok(bytes) => bytes,
        Err(e) if e.ends_with("HTTP 404") => return Ok(None),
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

/// Refuses an `INDEX_REPO` other than the repository whose keys `trust` holds: a configuration
/// error that no retry clears.
pub fn check_repo(cfg: &Config, trust: &Trust) -> Result<(), String> {
    if cfg.repo == trust.repo() {
        return Ok(());
    }
    Err(format!(
        "INDEX_REPO `{}` is not the repository whose keys are compiled in (`{}`)",
        cfg.repo,
        trust.repo()
    ))
}

/// Why a follow run failed, and whether `current` had already moved to the record's generation.
struct Failed {
    message: String,
    switched: bool,
}

impl From<String> for Failed {
    fn from(message: String) -> Self {
        Self {
            message,
            switched: false,
        }
    }
}

impl Failed {
    /// The message with what stays in force: `current` and the record served, unless the run had
    /// switched `current` already (its message says what holds then).
    fn report(self) -> String {
        if self.switched {
            self.message
        } else {
            format!("{}; the generation and record in use stay", self.message)
        }
    }
}

/// Follows the latest signed record. `trust` holds the keys (`Trust::compiled()` in production),
/// `now` is the clock in Unix seconds. `Err` is a failure to follow; with `--offline-ok` it is
/// one only when `current` holds no generation built from a verified record. Its message says
/// what stays in force: `current` and the record served, except when the new record's
/// generation was switched to and only saving the record failed (the record is then not served
/// until the next run).
pub fn follow(
    cfg: &Config,
    options: &Options,
    trust: &Trust,
    fetch: &dyn Fetch,
    now: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Followed, String> {
    check_repo(cfg, trust)?;
    let store = Store::new(&cfg.fonts_dir);
    let trust = trust
        .clone()
        .with_floor(options.issued_floor.max(trust.floor()));
    // One run at a time, from reading the saved record through the switch and saving the new
    // one: a run that fetched an older record cannot switch `current` back after another run
    // moved it on, and a plain `sync` waits too.
    let _lock = lock(&store, log)?;
    let (mut state, problems) = saved_state(&store, &trust);
    for problem in problems {
        log(&format!("WARNING follow: saved file dropped: {problem}"));
    }
    // What `current` holds before this run changes anything: a key list that drops the saved
    // record does not make the generation already built from it unverified for this run.
    let mut verified = verified_current(&store, &state, options.issued_floor, log);
    match follow_locked(cfg, &trust, &mut state, &mut verified, fetch, now, log) {
        Ok(followed) => Ok(followed),
        Err(e) if options.offline_ok => {
            let current = store.current_generation();
            match verified.filter(|v| current.as_deref() == Some(v.generation.as_str())) {
                Some(Verified { issued, .. }) => {
                    log(&format!(
                        "WARNING follow: {}; keeping the generation built from the record issued {issued}",
                        e.message
                    ));
                    Ok(Followed::Kept { issued })
                }
                None => Err(Failed {
                    message: format!(
                        "{}; no generation built from a verified record to keep",
                        e.message
                    ),
                    ..e
                }
                .report()),
            }
        }
        Err(e) => Err(e.report()),
    }
}

/// The generation `current` points to, built from a verified record.
#[derive(Clone, Debug)]
struct Verified {
    generation: String,
    /// The record's `issued`.
    issued: u64,
}

/// The generation `current` points to, when it was built from the saved record in `state` and
/// that record is not below the pin's floor.
fn verified_current(
    store: &Store,
    state: &SignedIndex,
    issued_floor: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Option<Verified> {
    let record = &state.record()?.value;
    let generation = store.current_generation()?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.current_manifest_path()).ok()?).ok()?;
    let built_from = manifest["index_commit"] == record.commit.as_str()
        && manifest["sources_sha256"] == record.sources_sha256.as_str();
    if !built_from {
        log("follow: current was not built from the saved record");
    }
    (built_from && record.issued >= issued_floor).then_some(Verified {
        generation,
        issued: record.issued,
    })
}

/// The follow run proper; the caller holds the sync lock. `verified` moves on to the new
/// generation once `current` is switched to a verified record.
fn follow_locked(
    cfg: &Config,
    trust: &Trust,
    state: &mut SignedIndex,
    verified: &mut Option<Verified>,
    fetch: &dyn Fetch,
    now: u64,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Followed, Failed> {
    let store = Store::new(&cfg.fonts_dir);
    update_key_list(&store, trust, state, fetch, &cfg.repo, log)?;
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
                next.accept_record(trust, &bytes, &signature, now)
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
        run_locked(&target, fetch, log).map_err(|e| format!("syncing {}: {e}", record.commit))?;
    if !manifest.serving() {
        return Err(format!(
            "syncing {}: {}; `current` is unchanged",
            record.commit,
            manifest
                .refused_switch
                .as_deref()
                .unwrap_or("no generation")
        )
        .into());
    }
    if !manifest.failures.is_empty() {
        log(&format!(
            "WARNING {} failures: those indexes and files are left out of the generation",
            manifest.failures.len()
        ));
    }
    *verified = store.current_generation().map(|generation| Verified {
        generation,
        issued: record.issued,
    });
    // The record was accepted against the saved state read under the lock this run still holds,
    // so nothing newer was saved since. `current` has moved by now: a failure to save is not a
    // run that left everything as it was.
    write_pair(&saved_path(&store, SAVED_RECORD), &bytes, &signature).map_err(|e| Failed {
        message: format!(
            "current now serves {}, but its record could not be saved ({e}); /v1/index-pin.json answers 404 until the next follow run",
            record.commit
        ),
        switched: true,
    })?;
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
/// the saved one. A list that is refused is logged and the saved one stays in force. The caller
/// holds the sync lock.
fn update_key_list(
    store: &Store,
    trust: &Trust,
    state: &mut SignedIndex,
    fetch: &dyn Fetch,
    repo: &str,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), String> {
    let Some((bytes, signature)) = fetch_signed(fetch, repo, KEY_LIST, MAX_KEY_LIST_BYTES as u64)?
    else {
        return Ok(());
    };
    match state.accept_key_list(trust, &bytes, &signature) {
        Ok((Accepted::Unchanged, _)) => {}
        Ok((Accepted::Newer, dropped)) => {
            log("follow: a newer key list is in force");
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
/// newest record (already, or after moving to it), or with `--offline-ok` when it could not
/// follow but `current` holds a generation built from a verified record; 1 when it could not
/// follow (the generation and record in use stay, unless only saving the record failed after
/// `current` moved); 2 for bad configuration, including an `INDEX_REPO` that is not the
/// repository whose keys are compiled in.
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
    let trust = Trust::compiled();
    if let Err(e) = check_repo(&cfg, &trust) {
        eprintln!("sync --follow: {e}");
        return 2;
    }
    let log = |line: &str| println!("{line}");
    let options = Options {
        offline_ok: std::env::args().any(|a| a == "--offline-ok"),
        ..options
    };
    match follow(
        &cfg,
        &options,
        &trust,
        &crate::sync::HttpFetch::new(),
        unix_now(),
        &log,
    ) {
        Ok(Followed::Kept { issued }) => {
            println!("follow: not followed; serving the generation of the record issued {issued}");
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
            println!("ERROR follow: {e}");
            eprintln!("sync --follow: {e}");
            1
        }
    }
}
