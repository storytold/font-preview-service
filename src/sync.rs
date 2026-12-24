//! `font-preview-service sync`: mirrors every font and licence file the pinned index lists into the
//! content-addressed store, then builds a generation (manifest and static subsets) and switches
//! `current` to it.

use crate::archive::{self, MAX_ARCHIVE_BYTES};
use crate::faces::{self, FACES};
use crate::index12;
use crate::precompute::{self, Face};
use crate::removed;
use crate::store::{HashingWriter, Kind, MANIFEST, Store};
use craft_font_store::{Index, IndexPin, SourceEntry, SourcesFile, sha256_hex};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const DEFAULT_INDEX_REPO: &str = "storytold/craft-font-index";
/// The service's own public address. A URL template that starts here is the service asking itself
/// for a file it is about to store, so the sync skips it.
pub const DEFAULT_SERVICE_URL: &str = "https://fonts.artcraft.build";
const WORKERS: usize = 4;
const LOG_EVERY: usize = 100;
const MAX_SOURCES_BYTES: u64 = 1 << 20;
const MAX_INDEX_BYTES: u64 = 32 << 20;
const MAX_LICENCE_BYTES: u64 = 1 << 20;

/// Where bytes come from. Production uses [`HttpFetch`]; tests substitute a local server.
pub trait Fetch: Sync {
    /// Writes the body of `url`, at most `max` bytes, to `sink` as it arrives. A body over `max`
    /// is an error, not a truncated file. A failure may leave bytes in `sink`.
    fn get_to(&self, url: &str, max: u64, sink: &mut dyn Write) -> Result<(), String>;

    /// The body in memory, for the small files (indexes, lists).
    fn get(&self, url: &str, max: u64) -> Result<Vec<u8>, String> {
        let mut body = Vec::new();
        self.get_to(url, max, &mut body)?;
        Ok(body)
    }
}

/// HTTPS only, three redirects, no cookies. Fonts are streamed, never held whole.
pub struct HttpFetch(ureq::Agent);

impl HttpFetch {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(true)
            .user_agent(concat!("font-preview-service/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(std::time::Duration::from_secs(15)))
            .timeout_recv_response(Some(std::time::Duration::from_secs(30)))
            // The largest file is 88 MB.
            .timeout_global(Some(std::time::Duration::from_secs(600)))
            .max_redirects(3)
            // The status is read here, so a 429 or 5xx can be retried with its Retry-After.
            .http_status_as_error(false)
            .build();
        Self(ureq::Agent::new_with_config(config))
    }
}

impl Default for HttpFetch {
    fn default() -> Self {
        Self::new()
    }
}

/// How many times a request is tried, and the longest wait between tries.
const TRIES: u32 = 3;
const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether a response status is worth another try, and how long to wait first: the server's
/// `Retry-After` seconds when it gives them, else 1, 2, 4 seconds, never over [`MAX_WAIT`].
fn retry_wait(status: u16, retry_after: Option<&str>, attempt: u32) -> Option<std::time::Duration> {
    if status != 429 && !(500..600).contains(&status) {
        return None;
    }
    let secs = retry_after
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1 << attempt.min(5));
    Some(std::time::Duration::from_secs(secs).min(MAX_WAIT))
}

impl HttpFetch {
    /// The response to a GET of `url`; an HTTP error status is an `Err` after the retries.
    fn call_with_retries(
        &self,
        url: &str,
        describe: &dyn Fn(ureq::Error) -> String,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        for attempt in 0..TRIES {
            let response = self.0.get(url).call().map_err(describe)?;
            let status = response.status().as_u16();
            if response.status().is_success() {
                return Ok(response);
            }
            let after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok());
            match retry_wait(status, after, attempt) {
                Some(wait) if attempt + 1 < TRIES => std::thread::sleep(wait),
                _ => return Err(format!("HTTP {status}")),
            }
        }
        Err("no attempt was made".into())
    }
}

impl Fetch for HttpFetch {
    fn get_to(&self, url: &str, max: u64, sink: &mut dyn Write) -> Result<(), String> {
        let describe = |e: ureq::Error| match e {
            ureq::Error::StatusCode(code) => format!("HTTP {code}"),
            ureq::Error::Timeout(_) => "timed out".to_string(),
            other => other.to_string(),
        };
        let mut response = self.call_with_retries(url, &describe)?;
        let too_large = || format!("the response is larger than {max} bytes");
        if response.body().content_length().is_some_and(|n| n > max) {
            return Err(too_large());
        }
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(max.saturating_add(1))
            .reader();
        let mut buf = vec![0u8; 64 << 10];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("reading the response failed: {e}"))?;
            if n == 0 {
                return Ok(());
            }
            total += n as u64;
            if total > max {
                return Err(too_large());
            }
            sink.write_all(&buf[..n])
                .map_err(|e| format!("writing failed: {e}"))?;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub fonts_dir: PathBuf,
    pub repo: String,
    pub commit: String,
    pub sources_sha256: String,
    /// `SERVICE_URL`: see [`DEFAULT_SERVICE_URL`].
    pub service_url: String,
    /// `REMOVED_REPO` and `REMOVED_REF`: where `removed.json` is read, the mirror repository.
    pub removed_repo: String,
    pub removed_ref: String,
    pub tuning: Tuning,
}

/// How the precompute step runs, from the `SYNC_*` variables.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tuning {
    /// `SYNC_THREADS`; default the available parallelism, at most 4.
    pub threads: usize,
    /// `SYNC_MEMORY_MB`, default 512: the summed size of font files precomputed at once.
    pub memory_bytes: u64,
    /// `SYNC_MAX_FAILED_PERCENT`, default 1: above this share of faces with a failed subset, the
    /// run keeps `current` and fails.
    pub max_failed_percent: f64,
    /// `SYNC_FORCE=1`: build a generation even when nothing changed.
    pub force: bool,
    /// `SYNC_VERIFY`: `hash` (default) reads every stored file and checks its sha256, which finds
    /// a damaged one and fetches it again; `size` only checks its size, so a start reads no file.
    pub verify: Verify,
    /// `SYNC_KEEP_ON_FAILURE=1`: a run that was refused or failed still exits 0 when a complete
    /// generation is on the volume, so a starting pod is not held back. Unset, such a run exits 1
    /// and a caller that reads the exit status (`deploy.sh index`, the `fps-sync` unit) sees it.
    pub keep_on_failure: bool,
}

/// How much of a stored file the sync checks before it skips fetching it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verify {
    Hash,
    Size,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            threads: std::thread::available_parallelism()
                .map_or(1, std::num::NonZero::get)
                .min(4),
            memory_bytes: 512 << 20,
            max_failed_percent: 1.0,
            force: false,
            verify: Verify::Hash,
            keep_on_failure: false,
        }
    }
}

impl Tuning {
    fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        fn parse<T: std::str::FromStr>(
            get: &impl Fn(&str) -> Option<String>,
            key: &str,
        ) -> Result<Option<T>, String> {
            match get(key).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => v
                    .parse()
                    .map(Some)
                    .map_err(|_| format!("{key} `{v}` is not a valid value")),
            }
        }
        let default = Self::default();
        let threads = parse::<usize>(get, "SYNC_THREADS")?.unwrap_or(default.threads);
        let memory_mb = parse::<u64>(get, "SYNC_MEMORY_MB")?;
        let max_failed_percent =
            parse::<f64>(get, "SYNC_MAX_FAILED_PERCENT")?.unwrap_or(default.max_failed_percent);
        if threads == 0 || memory_mb == Some(0) {
            return Err("SYNC_THREADS and SYNC_MEMORY_MB must be above 0".into());
        }
        if !(0.0..=100.0).contains(&max_failed_percent) {
            return Err("SYNC_MAX_FAILED_PERCENT must be between 0 and 100".into());
        }
        Ok(Self {
            threads,
            memory_bytes: memory_mb.map_or(default.memory_bytes, |mb| mb << 20),
            max_failed_percent,
            force: get("SYNC_FORCE").as_deref() == Some("1"),
            keep_on_failure: get("SYNC_KEEP_ON_FAILURE").as_deref() == Some("1"),
            verify: match get("SYNC_VERIFY").filter(|v| !v.is_empty()).as_deref() {
                None | Some("hash") => Verify::Hash,
                Some("size") => Verify::Size,
                Some(other) => {
                    return Err(format!("SYNC_VERIFY `{other}` is not `hash` or `size`"));
                }
            },
        })
    }

    fn limits(&self) -> precompute::Limits {
        precompute::Limits {
            threads: self.threads,
            memory_bytes: self.memory_bytes,
        }
    }
}

pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_repo(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with('.')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    s.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
}

impl Config {
    /// Reads `FONTS_DIR`, `INDEX_REPO`, `INDEX_COMMIT`, `INDEX_SHA256`, `SERVICE_URL`,
    /// `REMOVED_REPO`, `REMOVED_REF` and the `SYNC_*` tuning through `get`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let need = |key: &str| {
            get(key)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{key} is not set"))
        };
        let fonts_dir = PathBuf::from(need("FONTS_DIR")?);
        let repo = get("INDEX_REPO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_INDEX_REPO.to_string());
        let commit = need("INDEX_COMMIT")?;
        let sources_sha256 = need("INDEX_SHA256")?;
        if !is_repo(&repo) {
            return Err(format!("INDEX_REPO `{repo}` is not owner/name"));
        }
        if !is_hex(&commit, 40) {
            return Err("INDEX_COMMIT must be 40 lowercase hex digits".into());
        }
        if !is_hex(&sources_sha256, 64) {
            return Err("INDEX_SHA256 must be 64 lowercase hex digits".into());
        }
        let or = |key: &str, default: &str| {
            get(key)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        let service_url = or("SERVICE_URL", DEFAULT_SERVICE_URL);
        let removed_repo = or("REMOVED_REPO", removed::DEFAULT_REPO);
        let removed_ref = or("REMOVED_REF", removed::DEFAULT_REF);
        if !is_repo(&removed_repo) {
            return Err(format!("REMOVED_REPO `{removed_repo}` is not owner/name"));
        }
        let ref_ok = !removed_ref.contains("..")
            && !removed_ref.starts_with(['/', '-'])
            && removed_ref
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
        if !ref_ok {
            return Err(format!(
                "REMOVED_REF `{removed_ref}` is not a branch, tag or commit"
            ));
        }
        if !service_url.starts_with("https://") {
            return Err(format!("SERVICE_URL `{service_url}` is not an https URL"));
        }
        let tuning = Tuning::from_lookup(&get)?;
        Ok(Self {
            fonts_dir,
            repo,
            commit,
            sources_sha256,
            service_url,
            removed_repo,
            removed_ref,
            tuning,
        })
    }

    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// The pinned index repository, for building (percent-encoded) download URLs. The strings are
    /// leaked because `IndexPin` holds `&'static str`; a process builds one per run.
    fn pin(&self) -> IndexPin {
        IndexPin {
            repo: Box::leak(self.repo.clone().into_boxed_str()),
            commit: Box::leak(self.commit.clone().into_boxed_str()),
            sha256: Box::leak(self.sources_sha256.clone().into_boxed_str()),
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct SourceReport {
    pub source: String,
    pub families: usize,
    pub files: usize,
    pub licences: usize,
    /// Notice files (`notice_file`, index 1.2), mirrored beside the licences.
    pub notices: usize,
    /// FONTLOG, AUTHORS and other extra files (index 1.3), mirrored beside the licences.
    pub extras: usize,
    /// Files the index gives only inside a release archive.
    pub archived: usize,
    /// Families with a licence path but no hashed `license_file`; their licence is not mirrored.
    pub licences_unhashed: usize,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    pub family: String,
    pub file: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Totals {
    pub fetched: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Serialize)]
pub struct Manifest {
    pub index_repo: String,
    pub index_commit: String,
    pub sources_sha256: String,
    pub sources: Vec<SourceReport>,
    pub totals: Totals,
    pub failures: Vec<Failure>,
    /// Problems that do not fail the run: a `removed.json` that could not be read, so the
    /// previous list stays.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Entries of `removed.json`, and how many of their blobs this run deleted.
    pub removed: usize,
    pub removed_deleted: usize,
    /// The generation directory a clean run built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precompute: Option<precompute::Report>,
    /// Why a generation was built but `current` not switched to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused_switch: Option<String>,
    /// Nothing changed since the generation `current` points to, which stays.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
}

impl Manifest {
    /// Whether the run had no failure at all.
    pub fn succeeded(&self) -> bool {
        self.failures.is_empty() && self.refused_switch.is_none()
    }

    /// Whether `current` holds this run's index, with or without files and indexes left out:
    /// the exit status of `sync`. A pod's init step must not fail over a font that is missing
    /// from the generation it can serve; the failures are in the log and the manifest.
    pub fn serving(&self) -> bool {
        self.generation.is_some() && self.refused_switch.is_none()
    }
}

/// Tries each URL in turn and returns the first body `accept` takes. A refusal (403 from jsDelivr
/// for large repositories) or a bad body moves on to the next URL.
fn fetch_first<T>(
    fetch: &dyn Fetch,
    urls: &[String],
    max: u64,
    accept: &dyn Fn(&[u8]) -> Result<T, String>,
) -> Result<T, String> {
    let mut last = "no URL to try".to_string();
    for url in urls {
        match fetch.get(url, max).and_then(|bytes| accept(&bytes)) {
            Ok(v) => return Ok(v),
            Err(e) => last = format!("{url}: {e}"),
        }
    }
    Err(last)
}

fn read_sources(cfg: &Config, pin: &IndexPin, fetch: &dyn Fetch) -> Result<SourcesFile, String> {
    fetch_first(fetch, &pin.urls(), MAX_SOURCES_BYTES, &|bytes| {
        if sha256_hex(bytes) != cfg.sources_sha256 {
            return Err("sources.json does not match INDEX_SHA256".into());
        }
        SourcesFile::from_json(bytes).map_err(|e| e.to_string())
    })
}

/// Reads an index, preferring its gzip form and falling back to the plain file when no mirror
/// serves a usable gzip. The second value reads the same verified JSON for the 1.2 fields.
fn read_index(
    entry: &SourceEntry,
    pin: &IndexPin,
    fetch: &dyn Fetch,
) -> Result<(Index, index12::Index), String> {
    let attempt = |path: &str, gz: bool| {
        fetch_first(fetch, &pin.file_urls(path), MAX_INDEX_BYTES, &|bytes| {
            let index = entry.read(bytes, gz).map_err(|e| e.to_string())?;
            let json = if gz {
                let mut json = Vec::new();
                flate2::read::GzDecoder::new(bytes)
                    .take(MAX_INDEX_BYTES)
                    .read_to_end(&mut json)
                    .map_err(|e| e.to_string())?;
                json
            } else {
                bytes.to_vec()
            };
            let view = index12::Index::from_json(&json).map_err(|e| e.to_string())?;
            Ok((index, view))
        })
    };
    match entry.gz() {
        Some((gz_path, _, _)) => attempt(gz_path, true).or_else(|gz_err| {
            attempt(&entry.path, false)
                .map_err(|plain_err| format!("{gz_err}; plain fallback: {plain_err}"))
        }),
        None => attempt(&entry.path, false),
    }
}

/// A file inside a release archive, as the index names it.
struct ArchiveRef {
    url: String,
    sha256: String,
    size: Option<u64>,
    member: String,
}

struct Job {
    family: String,
    label: String,
    kind: Kind,
    sha256: String,
    size: u64,
    urls: Vec<String>,
    archive: Option<ArchiveRef>,
}

/// The scheme, lowercased host (without a trailing dot) and effective port of an http(s) URL, so
/// `HTTPS://Fonts.Artcraft.Build.:443/x` is the origin of `https://fonts.artcraft.build/y`.
fn origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, port.parse().ok()?)
        }
        _ => (authority, default),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some((scheme, host, port))
}

/// The jobs of all sources. One job per distinct blob, so shared blobs are fetched once; a blob
/// already seen from another source gains this source's URLs as extra mirrors.
struct Jobs {
    seen: HashMap<(Kind, String), usize>,
    jobs: Vec<Job>,
    /// Templates for this origin are the service asking itself.
    own: Option<(String, String, u16)>,
    /// Files taken down: never fetched.
    removed: BTreeSet<String>,
}

impl Jobs {
    fn new(cfg: &Config, removed: BTreeSet<String>) -> Self {
        Self {
            seen: HashMap::new(),
            jobs: Vec::new(),
            own: origin(&cfg.service_url),
            removed,
        }
    }

    fn add(&mut self, mut job: Job) {
        if self.removed.contains(&job.sha256) {
            return;
        }
        job.urls
            .retain(|u| self.own.is_none() || origin(u) != self.own);
        match self.seen.get(&(job.kind, job.sha256.clone())) {
            Some(&i) => {
                for url in job.urls {
                    if !self.jobs[i].urls.contains(&url) {
                        self.jobs[i].urls.push(url);
                    }
                }
                if self.jobs[i].archive.is_none() {
                    self.jobs[i].archive = job.archive;
                }
            }
            None => {
                self.seen
                    .insert((job.kind, job.sha256.clone()), self.jobs.len());
                self.jobs.push(job);
            }
        }
    }
}

fn archive_ref(a: Option<&craft_font_store::ArchiveMember>) -> Option<ArchiveRef> {
    a.map(|a| ArchiveRef {
        url: a.url.clone(),
        sha256: a.sha256.clone(),
        size: a.size,
        member: a.member.clone(),
    })
}

/// Adds the jobs of one source's index: its fonts, licence, notice and extra files.
fn collect_jobs(source: &str, index: &Index, jobs: &mut Jobs) -> SourceReport {
    let mut report = SourceReport {
        source: source.to_string(),
        ..SourceReport::default()
    };
    for family in index.families() {
        report.families += 1;
        for file in &family.files {
            report.files += 1;
            report.archived += usize::from(file.archive.is_some());
            jobs.add(Job {
                family: family.family.clone(),
                label: file.path.clone(),
                kind: Kind::File,
                sha256: file.sha256.clone(),
                size: file.size,
                urls: index.file_urls(family, file),
                archive: archive_ref(file.archive.as_ref()),
            });
        }
        if family.license_file.is_none() && family.license_path.is_some() {
            report.licences_unhashed += 1;
        }
        let mut texts = Vec::new();
        texts.extend(family.license_file.as_ref());
        report.licences += texts.len();
        let before = texts.len();
        texts.extend(family.notice_file.as_ref());
        report.notices += texts.len() - before;
        let before = texts.len();
        texts.extend(&family.extra_files);
        report.extras += texts.len() - before;
        for file in texts {
            jobs.add(Job {
                family: family.family.clone(),
                label: file.path.clone(),
                kind: Kind::Licence,
                sha256: file.sha256.clone(),
                size: file.size,
                urls: index.text_file_urls(family, file),
                archive: archive_ref(file.archive.as_ref()),
            });
        }
    }
    report
}

enum Outcome {
    Skipped,
    Fetched,
    /// The URLs did not give it, and the index names an archive that holds it.
    NeedsArchive(String),
    Failed(String),
}

fn max_bytes(job: &Job) -> u64 {
    if job.kind == Kind::File {
        job.size
    } else {
        job.size.min(MAX_LICENCE_BYTES)
    }
}

/// `Err` when `len` and `sha256` are not the job's.
fn check_body(job: &Job, len: u64, sha256: &str) -> Result<(), String> {
    if len != job.size {
        return Err(format!("size {len} instead of {}", job.size));
    }
    if sha256 != job.sha256 {
        return Err("sha256 mismatch".into());
    }
    Ok(())
}

/// Streams the job's file from the first URL that gives exactly its size and sha256 into the
/// store. Nothing is held in memory but the read buffer, and a file that differs is never kept.
fn fetch_direct(job: &Job, store: &Store, fetch: &dyn Fetch) -> Result<(), String> {
    if job.urls.is_empty() {
        return Err("no URL to try".into());
    }
    let max = max_bytes(job);
    store.put_with(job.kind, &job.sha256, |file| {
        let mut last = String::new();
        for url in &job.urls {
            file.set_len(0)
                .and_then(|()| file.rewind())
                .map_err(|e| format!("writing failed: {e}"))?;
            let mut out = HashingWriter::new(&mut *file);
            let got = fetch
                .get_to(url, max, &mut out)
                .and_then(|()| {
                    let (len, sha256) = out.finish();
                    check_body(job, len, &sha256)
                })
                .and_then(|()| match job.kind {
                    Kind::File => check_signature(file),
                    Kind::Licence => Ok(()),
                });
            match got {
                Ok(()) => return Ok(()),
                Err(e) => last = format!("{url}: {e}"),
            }
        }
        Err(last)
    })
}

/// A font file starts with one of the signatures of TrueType, OpenType, collections and the web
/// formats. The deeper check is the precompute step's: reading the whole file back would put it in
/// memory.
fn check_signature(file: &mut std::fs::File) -> Result<(), String> {
    let mut head = [0u8; 4];
    file.rewind()
        .and_then(|()| file.read_exact(&mut head))
        .map_err(|e| format!("reading failed: {e}"))?;
    match &head {
        b"\0\x01\0\0" | b"true" | b"OTTO" | b"ttcf" | b"wOFF" | b"wOF2" => Ok(()),
        _ => Err("the file is not a font".into()),
    }
}

fn process(job: &Job, store: &Store, fetch: &dyn Fetch, verify: Verify) -> Outcome {
    let present = match verify {
        Verify::Hash => store.has(job.kind, &job.sha256, job.size),
        Verify::Size => store.has_size(job.kind, &job.sha256, job.size),
    };
    if present {
        return Outcome::Skipped;
    }
    match fetch_direct(job, store, fetch) {
        Ok(()) => Outcome::Fetched,
        Err(reason) if job.archive.is_some() => Outcome::NeedsArchive(reason),
        Err(reason) => Outcome::Failed(reason),
    }
}

/// What a run of the jobs found.
#[derive(Default)]
struct Run {
    totals: Totals,
    failures: Vec<Failure>,
    /// The sha256 of every blob that is not in the store because its job failed.
    missing: HashSet<(Kind, String)>,
}

impl Run {
    fn count(&mut self, job: &Job, outcome: Outcome, log: &(dyn Fn(&str) + Sync)) {
        match outcome {
            Outcome::Skipped => self.totals.skipped += 1,
            Outcome::Fetched => self.totals.fetched += 1,
            Outcome::NeedsArchive(reason) | Outcome::Failed(reason) => {
                log(&format!("FAILED {} / {}: {reason}", job.family, job.label));
                self.totals.failed += 1;
                self.missing.insert((job.kind, job.sha256.clone()));
                self.failures.push(Failure {
                    family: job.family.clone(),
                    file: job.label.clone(),
                    reason,
                });
            }
        }
    }
}

/// Fetches every job over `WORKERS` threads, then unpacks what only an archive gives.
fn run_jobs(
    jobs: &[Job],
    store: &Store,
    fetch: &dyn Fetch,
    verify: Verify,
    log: &(dyn Fn(&str) + Sync),
) -> Run {
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results = Mutex::new((Run::default(), Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let outcome = process(job, store, fetch, verify);
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_multiple_of(LOG_EVERY) {
                        log(&format!("{n}/{} files handled", jobs.len()));
                    }
                    let Ok(mut guard) = results.lock() else {
                        return;
                    };
                    let (run, pending) = &mut *guard;
                    match outcome {
                        Outcome::NeedsArchive(reason) => pending.push((job, reason)),
                        other => run.count(job, other, log),
                    }
                }
            });
        }
    });
    let (mut run, pending) = results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    run_archives(pending, store, fetch, &mut run, log);
    run
}

/// Groups the files only an archive gives by archive, and handles one archive at a time: it is
/// read into memory to unpack.
fn run_archives(
    pending: Vec<(&Job, String)>,
    store: &Store,
    fetch: &dyn Fetch,
    run: &mut Run,
    log: &(dyn Fn(&str) + Sync),
) {
    let mut groups: Vec<(String, Vec<(&Job, String)>)> = Vec::new();
    for (job, direct) in pending {
        let Some(a) = &job.archive else { continue };
        match groups.iter_mut().find(|(sha, _)| *sha == a.sha256) {
            Some((_, members)) => members.push((job, direct)),
            None => groups.push((a.sha256.clone(), vec![(job, direct)])),
        }
    }
    for (sha, members) in groups {
        log(&format!("archive {sha}: {} files to unpack", members.len()));
        let outcomes = unpack_group(&members, store, fetch);
        for ((job, direct), outcome) in members.into_iter().zip(outcomes) {
            let outcome = match outcome {
                Err(reason) if direct == "no URL to try" => Outcome::Failed(reason),
                Err(reason) => Outcome::Failed(format!("{direct}; archive: {reason}")),
                Ok(()) => Outcome::Fetched,
            };
            run.count(job, outcome, log);
        }
    }
}

/// Downloads the archive of `members` (all one archive) to a scratch file, checks its sha256 and
/// size, and stores each member that has the size and sha256 its job names.
fn unpack_group(
    members: &[(&Job, String)],
    store: &Store,
    fetch: &dyn Fetch,
) -> Vec<Result<(), String>> {
    let Some(a) = members.first().and_then(|(job, _)| job.archive.as_ref()) else {
        return Vec::new();
    };
    let all = |e: String| members.iter().map(|_| Err(e.clone())).collect::<Vec<_>>();
    let urls: Vec<&str> = members
        .iter()
        .filter_map(|(job, _)| job.archive.as_ref().map(|a| a.url.as_str()))
        .fold(Vec::new(), |mut urls, u| {
            if !urls.contains(&u) {
                urls.push(u);
            }
            urls
        });
    let bytes = match download_archive(a, &urls, store, fetch) {
        Ok(bytes) => bytes,
        Err(e) => return all(e),
    };
    let wanted: Vec<(&str, u64)> = members
        .iter()
        .filter_map(|(job, _)| Some((job.archive.as_ref()?.member.as_str(), max_bytes(job))))
        .collect();
    let mut outcomes: Vec<Result<(), String>> = members.iter().map(|_| Ok(())).collect();
    let unpacked = archive::unpack(&bytes, &wanted, &mut |n, got| {
        let Some((job, _)) = members.get(n) else {
            return;
        };
        outcomes[n] = got.and_then(|body| {
            check_body(job, body.len() as u64, &sha256_hex(&body))?;
            if job.kind == Kind::File && !craft_font_store::is_font(&body) {
                return Err("the file is not a font, or a damaged one".into());
            }
            store.put_with(job.kind, &job.sha256, |file| {
                file.write_all(&body).map_err(|e| e.to_string())
            })
        });
    });
    match unpacked {
        Ok(()) => outcomes,
        Err(e) => all(e),
    }
}

/// The archive's bytes, from the first URL that gives its size (when the index has it) and sha256.
fn download_archive(
    a: &ArchiveRef,
    urls: &[&str],
    store: &Store,
    fetch: &dyn Fetch,
) -> Result<Vec<u8>, String> {
    let max = a.size.unwrap_or(MAX_ARCHIVE_BYTES).min(MAX_ARCHIVE_BYTES);
    let tmp = store.archive_tmp(&a.sha256);
    let mut last = "no URL to try".to_string();
    let mut got = None;
    for url in urls {
        let attempt = || -> Result<Vec<u8>, String> {
            let file = std::fs::File::create(&tmp).map_err(|e| format!("writing failed: {e}"))?;
            let mut out = HashingWriter::new(file);
            fetch.get_to(url, max, &mut out)?;
            let (len, sha256) = out.finish();
            if a.size.is_some_and(|size| size != len) {
                return Err(format!("size {len} instead of {}", a.size.unwrap_or(0)));
            }
            if sha256 != a.sha256 {
                return Err("sha256 mismatch".into());
            }
            std::fs::read(&tmp).map_err(|e| format!("reading failed: {e}"))
        };
        match attempt() {
            Ok(bytes) => {
                got = Some(bytes);
                break;
            }
            Err(e) => last = format!("{url}: {e}"),
        }
    }
    let _ = std::fs::remove_file(&tmp);
    got.ok_or(last)
}

/// Reads `removed.json`, stores the list where servers read it whatever generation they serve,
/// and returns it. A mirror without the file has no removals unless one was read before; one that
/// can't be read leaves the lists already in force (the volume's and the current generation's),
/// with a warning, so a network failure or a vanished file doesn't lift a takedown.
fn read_removed(
    cfg: &Config,
    store: &Store,
    fetch: &dyn Fetch,
    log: &(dyn Fn(&str) + Sync),
    warnings: &mut Vec<String>,
) -> Result<BTreeSet<String>, String> {
    let urls = removed::urls(&cfg.removed_repo, &cfg.removed_ref);
    let previous = previous_removed(store);
    let mut keep = |why: String| {
        let warning = format!(
            "removed.json: {why}; the {} files already removed stay removed",
            previous.len()
        );
        log(&format!("WARNING {warning}"));
        warnings.push(warning);
        previous.clone()
    };
    let list = match removed::fetch(fetch, &urls) {
        Ok(Some(found)) if found.authoritative => found.list,
        Ok(Some(found)) => {
            // A CDN copy can be hours old: it may add entries, never lift one.
            let mut list = found.list;
            list.extend(previous.iter().cloned());
            log(
                "WARNING removed.json: read from the CDN copy, merged with the list already in force",
            );
            list
        }
        Ok(None) if previous.is_empty() => {
            log("removed.json: the mirror has none");
            return Ok(BTreeSet::new());
        }
        Ok(None) => keep("the mirror has none any more".into()),
        Err(e) => keep(format!("could not be read ({e})")),
    };
    // Compared with the volume's own file: the fallback also holds the generation's list.
    let on_volume = std::fs::read(store.removed_path())
        .ok()
        .and_then(|bytes| removed::parse(&bytes).ok());
    if on_volume.as_ref() != Some(&list) && !(on_volume.is_none() && list.is_empty()) {
        write_json(&store.removed_path(), &list, false)?;
    }
    Ok(list)
}

/// The list on the volume and the one in the generation `current` points to, together.
fn previous_removed(store: &Store) -> BTreeSet<String> {
    let read = |path: PathBuf| {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| removed::parse(&bytes).ok())
            .unwrap_or_default()
    };
    let mut list = read(store.removed_path());
    list.extend(read(store.current_link().join(removed::FILE)));
    list
}

/// The sources the generation `current` points to was built from.
fn served_sources(store: &Store) -> Vec<String> {
    let Ok(bytes) = std::fs::read(store.current_manifest_path()) else {
        return Vec::new();
    };
    let Ok(current) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    current["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["source"].as_str().map(str::to_owned))
        .collect()
}

/// Runs the sync. `Err` means `sources.json` could not be read at all, or the generation could not
/// be written. Per-index and per-file problems are in the returned manifest's `failures`: the
/// index or file is left out, never stored when its bytes differ from the index, and the rest
/// goes on into the generation (see [`build_or_refuse`] for when it does not). Per-subset ones
/// are in its `precompute` report.
pub fn run(
    cfg: &Config,
    fetch: &dyn Fetch,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Manifest, String> {
    let _lock = lock(&Store::new(&cfg.fonts_dir), log)?;
    run_locked(cfg, fetch, log)
}

/// [`run`] for a caller that already holds the sync [`lock`] on `cfg.fonts_dir`.
pub(crate) fn run_locked(
    cfg: &Config,
    fetch: &dyn Fetch,
    log: &(dyn Fn(&str) + Sync),
) -> Result<Manifest, String> {
    let store = Store::new(&cfg.fonts_dir);
    store.remove_stale_tmp();
    for problem in store.remove_incomplete_generations() {
        log(&format!("WARNING {problem}"));
    }
    let pin = cfg.pin();
    let mut warnings = Vec::new();
    let removed = read_removed(cfg, &store, fetch, log, &mut warnings)?;
    let mut removed_deleted = 0;
    for sha in &removed {
        match store.remove(sha) {
            Ok(true) => removed_deleted += 1,
            Ok(false) => {}
            Err(e) => {
                // Logged here too: a run that fails later returns no manifest to carry it.
                let warning = format!("deleting {sha}: {e}");
                log(&format!("WARNING {warning}"));
                warnings.push(warning);
            }
        }
    }
    log(&format!(
        "removed.json: {} files, {removed_deleted} deleted",
        removed.len()
    ));
    let sources =
        read_sources(cfg, &pin, fetch).map_err(|e| format!("reading sources.json: {e}"))?;
    log(&format!(
        "sources.json lists {} indexes",
        sources.indexes.len()
    ));
    let mut jobs = Jobs::new(cfg, removed.clone());
    let (mut reports, mut failures, mut failed_indexes) = (Vec::new(), Vec::new(), Vec::new());
    let (mut seen_faces, mut faces) = (HashSet::new(), Vec::new());
    for entry in &sources.indexes {
        match read_index(entry, &pin, fetch) {
            Ok((index, view)) => {
                let report = collect_jobs(&entry.source, &index, &mut jobs);
                precompute::collect_faces(&view, &mut seen_faces, &mut faces);
                log(&format!(
                    "{}: {} families, {} files",
                    entry.source, report.families, report.files
                ));
                reports.push(report);
            }
            Err(reason) => {
                log(&format!("FAILED index {}: {reason}", entry.source));
                failed_indexes.push(entry.source.clone());
                failures.push(Failure {
                    family: entry.source.clone(),
                    file: entry.path.clone(),
                    reason,
                });
            }
        }
    }
    let jobs = jobs.jobs;
    let found = run_jobs(&jobs, &store, fetch, cfg.tuning.verify, log);
    // Only a file the run holds has a face in the generation: not one it could not store, one that
    // was taken down, or one the index reader left out (a file name the store can't write).
    let held: HashSet<&str> = jobs
        .iter()
        .filter(|j| {
            j.kind == Kind::File && !found.missing.contains(&(Kind::File, j.sha256.clone()))
        })
        .map(|j| j.sha256.as_str())
        .collect();
    faces.retain(|f| held.contains(f.sha256.as_str()));
    let licences: BTreeSet<String> = jobs
        .iter()
        .filter(|j| j.kind == Kind::Licence && !found.missing.contains(&(j.kind, j.sha256.clone())))
        .map(|j| j.sha256.clone())
        .collect();
    failures.extend(found.failures);
    let mut manifest = Manifest {
        index_repo: cfg.repo.clone(),
        index_commit: cfg.commit.clone(),
        sources_sha256: cfg.sources_sha256.clone(),
        sources: reports,
        totals: Totals {
            failed: failures.len(),
            ..found.totals
        },
        failures,
        warnings,
        removed: removed.len(),
        removed_deleted,
        generation: None,
        precompute: None,
        refused_switch: None,
        unchanged: false,
    };
    log(&format!(
        "fetch: {} fetched, {} already present, {} failed",
        manifest.totals.fetched, manifest.totals.skipped, manifest.totals.failed
    ));
    let build = Build {
        faces: &faces,
        licences: &licences,
        removed: &removed,
        failed_indexes: &failed_indexes,
    };
    build_or_refuse(&store, &build, &mut manifest, &cfg.tuning, log)?;
    Ok(manifest)
}

/// What a generation is built from.
struct Build<'a> {
    faces: &'a [Face],
    licences: &'a BTreeSet<String>,
    removed: &'a BTreeSet<String>,
    failed_indexes: &'a [String],
}

/// Builds the generation and switches `current` to it, unless it would serve less than `current`
/// does: no index could be read, or the index of a source `current` serves failed (a network
/// failure must not take Google Fonts out of the mirror because another source went wrong). An
/// index of a source `current` doesn't have, and single files, are left out and reported, and the
/// generation is built without them. When nothing changed since `current`, it stays.
fn build_or_refuse(
    store: &Store,
    build: &Build<'_>,
    manifest: &mut Manifest,
    tuning: &Tuning,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), String> {
    let served = served_sources(store);
    let lost: Vec<&String> = build
        .failed_indexes
        .iter()
        .filter(|s| served.contains(s))
        .collect();
    let refusal = if manifest.sources.is_empty() {
        Some("no index could be read".to_string())
    } else if !lost.is_empty() {
        Some(format!(
            "the index of {} failed and the current generation serves it",
            lost.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    } else {
        None
    };
    if let Some(reason) = refusal {
        return refuse(store, manifest, reason, log);
    }
    if !tuning.force
        && let Some(name) = unchanged_generation(store, manifest, build)
    {
        log(&format!("unchanged: current -> {name} stays"));
        manifest.generation = Some(name);
        manifest.unchanged = true;
        store.remove_failed_manifest();
        return Ok(());
    }
    // Many files failing at once is an outage or a bad pin, not a few bad files: keep what is
    // served rather than publish a generation that lacks them. Measured against all the files the
    // run handles, so one bad new file among thousands does not stop an update.
    let files_failed = manifest.failures.len() - build.failed_indexes.len();
    let handled = manifest.totals.fetched + manifest.totals.skipped + files_failed;
    if files_failed as f64 > tuning.max_failed_percent / 100.0 * handled as f64 {
        let reason = format!(
            "{files_failed} of {handled} files failed, more than {}%",
            tuning.max_failed_percent
        );
        return refuse(store, manifest, reason, log);
    }
    build_generation(store, build, manifest, tuning, log)
}

/// Keeps `current` and records why in `manifest.failed.json`.
fn refuse(
    store: &Store,
    manifest: &mut Manifest,
    reason: String,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), String> {
    log(&format!(
        "{reason}: no new generation; `current` is unchanged"
    ));
    manifest.refused_switch = Some(reason);
    write_json(&store.failed_manifest_path(), manifest, true)
}

/// The generation `current` points to, when it exists, holds this index commit, sources, failures
/// and removal list and a `faces.json`, and this run fetched nothing new.
fn unchanged_generation(store: &Store, manifest: &Manifest, build: &Build<'_>) -> Option<String> {
    let removed = build.removed;
    if manifest.totals.fetched != 0 {
        return None;
    }
    let name = store.current_generation()?;
    let dir = store.generation_dir(&name);
    // The same faces and licence files: two sources can name one family and file with different
    // hashes, and which of them is available can change without a download.
    let record: faces::Faces =
        serde_json::from_slice(&std::fs::read(dir.join(FACES)).ok()?).ok()?;
    let now: BTreeSet<&str> = build.faces.iter().map(|f| f.sha256.as_str()).collect();
    if record
        .faces
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        != now
        || record.licences.iter().collect::<BTreeSet<_>>()
            != build.licences.iter().collect::<BTreeSet<_>>()
    {
        return None;
    }
    let kept = std::fs::read(dir.join(removed::FILE))
        .unwrap_or_else(|_| removed::to_json(&BTreeSet::new()));
    if kept != removed::to_json(removed) {
        return None;
    }
    let bytes = std::fs::read(store.current_manifest_path()).ok()?;
    let current: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let pairs = |failures: Vec<(String, String)>| {
        let mut failures = failures;
        failures.sort();
        failures
    };
    let before = pairs(
        current["failures"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                (
                    f["family"].as_str().unwrap_or_default().to_owned(),
                    f["file"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect(),
    );
    let now = pairs(
        manifest
            .failures
            .iter()
            .map(|f| (f.family.clone(), f.file.clone()))
            .collect(),
    );
    (current["index_commit"] == manifest.index_commit.as_str()
        && current["sources_sha256"] == manifest.sources_sha256.as_str()
        && before == now)
        .then_some(name)
}

fn log_report(report: &precompute::Report, log: &(dyn Fn(&str) + Sync)) {
    for f in &report.failures {
        log(&format!(
            "FAILED subset {} / {} {}: {}",
            f.family, f.sha256, f.inst, f.reason
        ));
    }
    for w in &report.warnings {
        log(&format!(
            "WARNING {} / {}: {}",
            w.family, w.sha256, w.reason
        ));
    }
    log(&format!(
        "precompute: {} faces, {} sample, {} ascii, {} var written, {} faces failed",
        report.faces,
        report.written.sample,
        report.written.ascii,
        report.written.var,
        report.failed_faces()
    ));
}

/// Why precompute failed too often to switch to its generation, if it did.
fn too_many_failures(report: &precompute::Report, max_percent: f64) -> Option<String> {
    let failed = report.failed_faces();
    let allowed = max_percent / 100.0 * report.faces as f64;
    (failed as f64 > allowed).then(|| {
        format!(
            "{failed} of {} faces failed precompute, more than {max_percent}%",
            report.faces
        )
    })
}

/// Precomputes the static subsets into a new generation, writes `faces.json` and then its manifest,
/// syncs it to disk, switches `current` to it and removes old generations. With too many failed
/// faces, it removes the new generation instead and reports in `manifest.failed.json`.
fn build_generation(
    store: &Store,
    build: &Build<'_>,
    manifest: &mut Manifest,
    tuning: &Tuning,
    log: &(dyn Fn(&str) + Sync),
) -> Result<(), String> {
    let (name, dir) = store
        .new_generation(&manifest.index_commit)
        .map_err(|e| format!("creating a generation in {}: {e}", store.root().display()))?;
    let report = precompute::run(build.faces, store, &dir, tuning.limits());
    log_report(&report, log);
    let refused = too_many_failures(&report, tuning.max_failed_percent);
    manifest.precompute = Some(report);
    if let Some(reason) = refused {
        log(&format!("{reason}: `current` is unchanged"));
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            log(&format!("WARNING removing {}: {e}", dir.display()));
        }
        manifest.refused_switch = Some(reason);
        return write_json(&store.failed_manifest_path(), manifest, true);
    }
    manifest.generation = Some(name.clone());
    write_json(
        &dir.join(FACES),
        &faces::build(build.faces, build.licences, &dir),
        false,
    )?;
    let list = dir.join(removed::FILE);
    std::fs::write(&list, removed::to_json(build.removed))
        .map_err(|e| format!("writing {}: {e}", list.display()))?;
    write_json(&dir.join(MANIFEST), manifest, true)?;
    store
        .sync_tree(&dir)
        .map_err(|e| format!("syncing {}: {e}", dir.display()))?;
    let previous = store.current_generation();
    store
        .switch_current(&name)
        .map_err(|e| format!("switching current to {name}: {e}"))?;
    log(&format!("current -> {name}"));
    for warning in store.after_switch(&name, previous.as_deref(), KEPT_GENERATIONS) {
        log(&format!("WARNING {warning}"));
    }
    Ok(())
}

/// Generations kept besides the new one: servers may still read the previous one until they
/// reload, and the one before stays for rolling back by hand.
const KEPT_GENERATIONS: usize = 2;

/// Takes an exclusive lock on `FONTS_DIR/.sync.lock`, waiting for another sync to release it, and
/// holds it until the returned file is dropped.
pub(crate) fn lock(store: &Store, log: &(dyn Fn(&str) + Sync)) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(store.root())
        .map_err(|e| format!("creating {}: {e}", store.root().display()))?;
    let path = store.root().join(".sync.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Another pod is syncing the shared volume. When it is done, this run is the cheap
            // "nothing changed" one instead of a crash-looping init container.
            log("another sync is running; waiting for it");
            file.lock()
                .map_err(|e| format!("locking {}: {e}", path.display()))?;
            Ok(file)
        }
        Err(std::fs::TryLockError::Error(e)) => Err(format!("locking {}: {e}", path.display())),
    }
}

/// Writes `value` to `path` through a synced temporary file.
fn write_json(path: &Path, value: &impl Serialize, pretty: bool) -> Result<(), String> {
    let json = if pretty {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, &json)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("writing {}: {e}", path.display())
    })
}

/// The `sync` subcommand. Returns the process exit code.
pub fn main() -> i32 {
    let cfg = match Config::from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("sync: {e}");
            return 2;
        }
    };
    let kept = || cfg.tuning.keep_on_failure && has_loadable_current(&Store::new(&cfg.fonts_dir));
    match run(&cfg, &HttpFetch::new(), &|line| println!("{line}")) {
        Ok(m) if m.serving() => {
            if !m.failures.is_empty() {
                println!(
                    "WARNING {} failures: those indexes and files are left out of the generation",
                    m.failures.len()
                );
            }
            0
        }
        // With `SYNC_KEEP_ON_FAILURE=1` a pod starts when the mirror's sources are down or a run
        // was refused, as long as a generation it can serve is on the volume. The reason is in
        // the log and in `manifest.failed.json`. Without it the run fails, so a deploy sees that
        // the new pin is not live.
        Ok(m) if kept() => {
            println!(
                "WARNING {}: serving the generation already on the volume",
                m.refused_switch.as_deref().unwrap_or("no new generation")
            );
            0
        }
        Ok(_) => 1,
        Err(e) if kept() => {
            println!("WARNING sync: {e}: serving the generation already on the volume");
            0
        }
        Err(e) => {
            eprintln!("sync: {e}");
            1
        }
    }
}

/// Whether `current` points to a complete generation.
fn has_loadable_current(store: &Store) -> bool {
    store.current_generation().is_some_and(|name| {
        let dir = store.generation_dir(&name);
        dir.join(FACES).is_file() && dir.join(MANIFEST).is_file()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn good() -> Vec<(&'static str, String)> {
        vec![
            ("FONTS_DIR", "/data".into()),
            ("INDEX_COMMIT", COMMIT.into()),
            ("INDEX_SHA256", "a".repeat(64)),
        ]
    }

    fn lookup(pairs: &[(&str, String)]) -> Result<Config, String> {
        let owned: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Config::from_lookup(env(&owned))
    }

    #[test]
    fn config_defaults_the_repo() {
        let cfg = lookup(&good()).unwrap();
        assert_eq!(cfg.repo, DEFAULT_INDEX_REPO);
        assert_eq!(
            cfg.pin().file_urls("ofl/a b/X.ttf"),
            [
                format!(
                    "https://cdn.jsdelivr.net/gh/storytold/craft-font-index@{COMMIT}/ofl/a%20b/X.ttf"
                ),
                format!(
                    "https://raw.githubusercontent.com/storytold/craft-font-index/{COMMIT}/ofl/a%20b/X.ttf"
                ),
            ]
        );
    }

    #[test]
    fn config_refuses_missing_or_malformed_pins() {
        let without = |key: &str| {
            good()
                .into_iter()
                .filter(|(k, _)| *k != key)
                .collect::<Vec<_>>()
        };
        assert!(lookup(&without("INDEX_COMMIT")).is_err());
        assert!(lookup(&without("INDEX_SHA256")).is_err());
        assert!(lookup(&without("FONTS_DIR")).is_err());
        for (key, bad) in [
            ("INDEX_COMMIT", "main"),
            ("INDEX_COMMIT", "ABCDEF0123456789abcdef0123456789abcdef01"),
            ("INDEX_SHA256", "abc"),
            ("INDEX_REPO", "no-slash"),
            ("INDEX_REPO", "a/../b"),
            ("SYNC_THREADS", "0"),
            ("SYNC_MEMORY_MB", "lots"),
            ("SYNC_MAX_FAILED_PERCENT", "101"),
            ("SYNC_VERIFY", "fast"),
        ] {
            let mut pairs = without(key);
            pairs.push((key, bad.to_string()));
            assert!(lookup(&pairs).is_err(), "{key}={bad}");
        }
    }

    /// Serves the raw URL and the CDN URL of `removed.json` separately.
    struct TwoUrls {
        raw: Result<String, String>,
        cdn: Result<String, String>,
    }

    impl Fetch for TwoUrls {
        fn get_to(&self, url: &str, _: u64, sink: &mut dyn Write) -> Result<(), String> {
            let answer = if url.contains("raw.githubusercontent.com") {
                &self.raw
            } else {
                &self.cdn
            };
            sink.write_all(answer.clone()?.as_bytes())
                .map_err(|e| e.to_string())
        }
    }

    #[test]
    fn a_stale_cdn_copy_of_the_takedown_list_cannot_lift_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let cfg = lookup(&good()).unwrap();
        let (kept, new) = ("a".repeat(64), "b".repeat(64));
        let in_force = || std::fs::write(store.removed_path(), format!("[\"{kept}\"]")).unwrap();
        let list_of =
            |fetch: TwoUrls| read_removed(&cfg, &store, &fetch, &|_| {}, &mut Vec::new()).unwrap();
        let only_new = format!("[\"{new}\"]");

        // The repository's own file is the authority and may drop an entry.
        in_force();
        let raw = list_of(TwoUrls {
            raw: Ok(only_new.clone()),
            cdn: Ok("[]".into()),
        });
        assert_eq!(raw, BTreeSet::from([new.clone()]));

        // Only the CDN copy answered: it may add, and the entries in force stay.
        in_force();
        let cdn = list_of(TwoUrls {
            raw: Err("HTTP 503".into()),
            cdn: Ok(only_new),
        });
        assert_eq!(cdn, BTreeSet::from([new, kept]));
    }

    #[test]
    fn a_sync_waits_for_another_one_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let held = lock(&store, &|_| {}).unwrap();
        let other = store.clone();
        let waiter = std::thread::spawn(move || lock(&other, &|_| {}).is_ok());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!waiter.is_finished(), "it waits while the lock is held");
        drop(held);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn only_overload_and_server_errors_are_retried_and_the_wait_is_capped() {
        use std::time::Duration;
        assert_eq!(retry_wait(404, None, 0), None);
        assert_eq!(retry_wait(403, Some("5"), 0), None);
        assert_eq!(retry_wait(503, None, 1), Some(Duration::from_secs(2)));
        assert_eq!(retry_wait(429, Some("7"), 0), Some(Duration::from_secs(7)));
        assert_eq!(retry_wait(429, Some("3600"), 0), Some(MAX_WAIT));
    }

    #[test]
    fn the_service_is_recognised_in_every_spelling_of_its_origin() {
        let own = origin("https://fonts.artcraft.build");
        for same in [
            "https://fonts.artcraft.build/v1/files/{sha256}",
            "HTTPS://Fonts.ArtCraft.Build:443/v1/files/x",
            "https://fonts.artcraft.build./v1/files/x",
            "https://user@fonts.artcraft.build/x",
        ] {
            assert_eq!(origin(same), own, "{same}");
        }
        for other in [
            "https://fonts.artcraft.build:8443/x",
            "http://fonts.artcraft.build/x",
            "https://fonts.artcraft.build.evil.example/x",
            "https://raw.githubusercontent.com/a/b/c/d",
        ] {
            assert_ne!(origin(other), own, "{other}");
        }
    }

    struct Failing;
    impl Fetch for Failing {
        fn get_to(&self, url: &str, _: u64, _: &mut dyn Write) -> Result<(), String> {
            Err(format!("no route to {url}"))
        }
    }

    #[test]
    fn present_blobs_are_skipped_without_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let bytes = b"licence text";
        let sha = sha256_hex(bytes);
        store.put(Kind::Licence, &sha, bytes).unwrap();
        let job = Job {
            family: "f".into(),
            label: "OFL.txt".into(),
            kind: Kind::Licence,
            sha256: sha,
            size: bytes.len() as u64,
            urls: vec!["https://example.invalid/x".into()],
            archive: None,
        };
        assert!(matches!(
            process(&job, &store, &Failing, Verify::Hash),
            Outcome::Skipped
        ));
        let missing = Job {
            sha256: sha256_hex(b"other"),
            size: 5,
            ..job
        };
        assert!(matches!(
            process(&missing, &store, &Failing, Verify::Hash),
            Outcome::Failed(_)
        ));
    }

    /// Serves `removed.json` and fails everything else, `sources.json` included.
    struct OnlyRemoved(String);
    impl Fetch for OnlyRemoved {
        fn get_to(&self, url: &str, _: u64, sink: &mut dyn Write) -> Result<(), String> {
            if url.ends_with("/removed.json") {
                sink.write_all(self.0.as_bytes()).map_err(|e| e.to_string())
            } else {
                Err(format!("no route to {url}"))
            }
        }
    }

    #[test]
    fn takedowns_apply_when_sources_json_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let bytes = b"taken down";
        let sha = sha256_hex(bytes);
        store.put(Kind::File, &sha, bytes).unwrap();
        let mut pairs = good();
        pairs.retain(|(k, _)| *k != "FONTS_DIR");
        pairs.push(("FONTS_DIR", dir.path().to_str().unwrap().to_string()));
        let cfg = lookup(&pairs).unwrap();

        let result = run(&cfg, &OnlyRemoved(format!("[\"{sha}\"]")), &|_| {});

        assert!(result.is_err());
        assert!(!store.path(Kind::File, &sha).exists());
        let on_volume = std::fs::read(store.removed_path()).unwrap();
        assert_eq!(removed::parse(&on_volume).unwrap(), BTreeSet::from([sha]));
    }

    #[test]
    fn failed_takedown_deletion_is_logged_when_sources_json_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let sha = sha256_hex(b"taken down");
        // A directory where the blob should be: removing it as a file fails.
        std::fs::create_dir_all(store.path(Kind::File, &sha)).unwrap();
        let mut pairs = good();
        pairs.retain(|(k, _)| *k != "FONTS_DIR");
        pairs.push(("FONTS_DIR", dir.path().to_str().unwrap().to_string()));
        let cfg = lookup(&pairs).unwrap();
        let lines = Mutex::new(Vec::new());
        let log = |line: &str| lines.lock().unwrap().push(line.to_string());

        let result = run(&cfg, &OnlyRemoved(format!("[\"{sha}\"]")), &log);

        assert!(result.is_err());
        let warning = format!("WARNING deleting {sha}:");
        let lines = lines.into_inner().unwrap();
        assert!(lines.iter().any(|l| l.starts_with(&warning)));
    }
}
