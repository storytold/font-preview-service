//! Sync and serve of index format 1.3: archives, extra files, failures that don't stop the run,
//! and takedowns.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{COMMIT, Local, Server, config, file_entry, gzip, serve};
use craft_font_store::sha256_hex;
use craft_zip::{Compression, Writer};
use font_preview_service::server::{App, Config};
use font_preview_service::store::{Kind, Store};
use font_preview_service::sync::{Fetch, Manifest, run};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const ABEEZEE: &[u8] = include_bytes!("data/abeezee/ABeeZee-Regular.ttf");
const BARTLE: &[u8] = include_bytes!("data/BBHBartle-Regular.ttf");
const ORBITRON: &[u8] = include_bytes!("data/orbitron/Orbitron[wght].ttf");
const SARABUN: &[u8] = include_bytes!("data/sarabun/Sarabun-Regular.ttf");
const OFL: &[u8] = include_bytes!("data/OFL.txt");
const FONTLOG: &[u8] = b"FONTLOG for Direct Sans\n";
const ZIP_URL: &str = "https://github.com/acme/zipped/releases/download/v1/ZippedSans.zip";
const OWN: &str = "https://fonts.artcraft.build/";

fn sha(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

/// `bytes` with one byte changed: same size, other sha256.
fn tampered(bytes: &[u8], at: usize) -> Vec<u8> {
    let mut v = bytes.to_vec();
    v[at] ^= 1;
    v
}

fn text(path: &str, bytes: &[u8]) -> Value {
    json!({"path": path, "size": bytes.len(), "sha256": sha(bytes)})
}

fn archived(mut entry: Value, zip: &[u8], member: &str) -> Value {
    entry["archive"] = json!({"url": ZIP_URL, "sha256": sha(zip), "member": member});
    entry
}

struct World {
    server: Arc<Server>,
    sources_sha256: String,
    removed: Vec<u8>,
}

/// Three sources: Google Fonts (1.2, ABeeZee), the 1.3 mirror index, and an index whose bytes do
/// not match its `sources.json` entry.
fn world(removed: &[&str]) -> World {
    let zip = {
        let mut w = Writer::new();
        w.add("ttf/ZippedSans-Regular.ttf", BARTLE, Compression::Deflated)
            .unwrap();
        w.add("ttf/ZippedSans-Bold.ttf", ABEEZEE, Compression::Deflated)
            .unwrap();
        w.add("OFL.txt", OFL, Compression::Deflated).unwrap();
        w.add("unrelated.bin", &[7u8; 5000], Compression::Deflated)
            .unwrap();
        w.finish().unwrap()
    };
    // Declared as other bytes than the archive's member has.
    let bad_in_zip = tampered(ABEEZEE, 100);
    // Declared as other bytes than the mirror serves.
    let bad_direct = tampered(ABEEZEE, 200);
    let direct = json!({
        "family": "Direct Sans", "license": "MIT", "license_spdx": "MIT", "license_path": null,
        "license_file": text("LICENSE", OFL), "reserved_names": [], "sample_script": "Latn",
        "repo": "acme/direct", "ref": "v1",
        "extra_files": [{"path": "FONTLOG.txt", "size": FONTLOG.len(), "sha256": sha(FONTLOG), "kind": "fontlog"}],
        // The store reader leaves out a file name it can't write; the face must go with it.
        "files": [file_entry("fonts/DirectSans.ttf", ABEEZEE), file_entry("fonts/宋体-Regular.ttf", SARABUN)],
    });
    let zipped = json!({
        "family": "Zipped Sans", "license": "CC0", "license_spdx": "CC0-1.0", "license_path": null,
        "license_file": archived(text("OFL.txt", OFL), &zip, "OFL.txt"),
        "reserved_names": [], "sample_script": "Latn", "repo": "acme/zipped", "ref": "v1",
        "files": [
            archived(file_entry("ttf/ZippedSans-Regular.ttf", BARTLE), &zip, "ttf/ZippedSans-Regular.ttf"),
            archived(file_entry("ttf/ZippedSans-Bold.ttf", &bad_in_zip), &zip, "ttf/ZippedSans-Bold.ttf"),
        ],
    });
    let wrong = json!({
        "family": "Wrong Sans", "license": "OFL", "license_path": null, "reserved_names": [],
        "sample_script": "Latn", "repo": "acme/wrong", "ref": "v1",
        "files": [file_entry("WrongSans.ttf", &bad_direct)],
    });
    let taken_down = json!({
        "family": "Taken Down Sans", "license": "OFL", "license_path": null, "reserved_names": [],
        "sample_script": "Latn", "repo": "acme/taken", "ref": "v1",
        "files": [file_entry("TakenDown.ttf", ORBITRON)],
    });
    let samples =
        json!({"Latn": {"text": "Whereas recognition", "method": "udhr", "language": "en_Latn"}});
    let mirror = json!({
        "schema": 1, "version": "1.3", "source": "artcraft-fonts", "commit": COMMIT,
        "source_info": {"id": "artcraft-fonts", "name": "ArtCraft Fonts", "curated": true,
            "file_urls": [format!("{OWN}v1/files/{{sha256}}"),
                          "https://raw.githubusercontent.com/{repo}/{ref}/{path}"]},
        "samples": samples,
        "families": [direct, zipped, wrong, taken_down],
    })
    .to_string()
    .into_bytes();
    let google = json!({
        "schema": 1, "version": "1.2", "source": "google/fonts", "commit": COMMIT,
        "base_url": format!("https://cdn.jsdelivr.net/gh/google/fonts@{COMMIT}/"),
        "fallback_base_url": format!("https://raw.githubusercontent.com/google/fonts/{COMMIT}/"),
        "samples": samples,
        "families": [{"family": "Google Sans", "license": "OFL", "license_path": null,
            "reserved_names": [], "sample_script": "Latn",
            "files": [file_entry("ofl/google/Google-Regular.ttf", ORBITRON)]}],
    })
    .to_string()
    .into_bytes();
    let broken = b"{\"this\": \"is not what sources.json hashed\"}".to_vec();

    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut entries = Vec::new();
    for (source, name, index, served) in [
        ("google/fonts", "Google Fonts", &google, &google),
        ("artcraft-fonts", "ArtCraft Fonts", &mirror, &mirror),
        ("broken/index", "Broken", &mirror, &broken),
    ] {
        let slug = source.replace('/', "-");
        let gz = gzip(index);
        files.insert(format!("indexes/{slug}.json.gz"), gzip(served));
        files.insert(format!("indexes/{slug}.json"), served.clone());
        entries.push(json!({
            "source": source, "name": name, "curated": true,
            "path": format!("indexes/{slug}.json"), "size": index.len(), "sha256": sha(index),
            "gz_path": format!("indexes/{slug}.json.gz"), "gz_size": gz.len(), "gz_sha256": sha(&gz),
            "commit": COMMIT,
        }));
    }
    let sources = json!({"version": "1.0", "indexes": entries})
        .to_string()
        .into_bytes();
    files.insert("sources.json".into(), sources.clone());
    files.insert("ofl/google/Google-Regular.ttf".into(), ORBITRON.to_vec());
    // The mirror's own files, by their path in the upstream repository.
    files.insert("fonts/DirectSans.ttf".into(), ABEEZEE.to_vec());
    files.insert("LICENSE".into(), OFL.to_vec());
    files.insert("FONTLOG.txt".into(), FONTLOG.to_vec());
    files.insert("WrongSans.ttf".into(), ABEEZEE.to_vec());
    files.insert("TakenDown.ttf".into(), ORBITRON.to_vec());
    files.insert(
        "acme/zipped/releases/download/v1/ZippedSans.zip".into(),
        zip,
    );
    let removed_json = serde_json::to_vec(&removed).unwrap();
    files.insert("removed.json".into(), removed_json.clone());
    World {
        server: Arc::new(Server {
            files,
            refused_on_jsdelivr: HashSet::new(),
            font_hits: AtomicUsize::new(0),
        }),
        sources_sha256: sha(&sources),
        removed: removed_json,
    }
}

/// `Local` that remembers every URL asked for.
struct Recording(Local, Mutex<Vec<String>>);

impl Fetch for Recording {
    fn get_to(&self, url: &str, max: u64, sink: &mut dyn Write) -> Result<(), String> {
        self.1.lock().unwrap().push(url.to_string());
        self.0.get_to(url, max, sink)
    }
}

impl Recording {
    fn count(&self, needle: &str) -> usize {
        self.1
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.contains(needle))
            .count()
    }
}

/// A sync that tolerates the fixture's bad files (a third of its new ones).
fn sync(w: &World, dir: &std::path::Path) -> (Manifest, Recording) {
    sync_at(w, dir, 50.0)
}

fn sync_at(w: &World, dir: &std::path::Path, max_failed_percent: f64) -> (Manifest, Recording) {
    let port = serve(w.server.clone());
    let fetch = Recording(Local(port), Mutex::new(Vec::new()));
    let mut cfg = config(dir, &w.sources_sha256);
    cfg.tuning.max_failed_percent = max_failed_percent;
    let m = run(&cfg, &fetch, &|_| {}).unwrap();
    (m, fetch)
}

fn stored(store: &Store, kind: Kind, bytes: &[u8]) -> bool {
    store.has(kind, &sha(bytes), bytes.len() as u64)
}

#[test]
fn a_1_3_sync_stores_what_checks_out_and_reports_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(&[&sha(ORBITRON)]);
    let (m, fetch) = sync(&w, dir.path());
    let store = Store::new(dir.path());

    // Archive members, a direct file, and licence-type files of every kind are stored.
    assert!(
        stored(&store, Kind::File, BARTLE),
        "a member of the archive"
    );
    assert!(
        stored(&store, Kind::File, ABEEZEE),
        "a file from the upstream"
    );
    assert!(
        stored(&store, Kind::Licence, OFL),
        "a licence from the archive"
    );
    assert!(stored(&store, Kind::Licence, FONTLOG), "an extra file");
    assert_eq!(
        fetch.count("ZippedSans.zip"),
        1,
        "the archive is fetched once"
    );
    assert_eq!(
        fetch.count("fonts.artcraft.build"),
        0,
        "the service never asks itself"
    );

    // A file that differs from the index is never stored, whichever way it came.
    for bad in [tampered(ABEEZEE, 100), tampered(ABEEZEE, 200)] {
        assert!(!store.path(Kind::File, &sha(&bad)).exists());
    }
    // A taken-down file is not fetched, and the face is not in the generation.
    assert_eq!(fetch.count("TakenDown.ttf"), 0);
    assert!(!store.path(Kind::File, &sha(ORBITRON)).exists());

    // The bad index, bad member and bad download are reported; the run still built a generation.
    let failed: Vec<&str> = m.failures.iter().map(|f| f.family.as_str()).collect();
    assert_eq!(m.failures.len(), 3, "{failed:?}");
    for family in ["broken/index", "Zipped Sans", "Wrong Sans"] {
        assert!(failed.contains(&family), "{family} in {failed:?}");
    }
    assert!(!m.succeeded());
    assert!(
        m.generation.is_some() && m.refused_switch.is_none(),
        "{m:?}"
    );
    let faces: Value = serde_json::from_slice(
        &std::fs::read(
            store
                .generation_dir(m.generation.as_ref().unwrap())
                .join("faces.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let in_faces = |bytes: &[u8]| faces["faces"].get(sha(bytes)).is_some();
    assert!(in_faces(ABEEZEE) && in_faces(BARTLE));
    assert!(!in_faces(ORBITRON), "taken down");
    assert!(
        !in_faces(SARABUN),
        "a file the index reader left out has no face"
    );
    assert!(!in_faces(&tampered(ABEEZEE, 100)) && !in_faces(&tampered(ABEEZEE, 200)));
    let licences: Vec<&str> = faces["licences"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        licences.contains(&sha(FONTLOG).as_str()),
        "extra files are served beside the licences"
    );

    let blobs = |kind: &str| {
        std::fs::read_dir(dir.path().join(kind))
            .unwrap()
            .flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap())
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .count()
    };
    assert_eq!(
        blobs("files") + blobs("licences"),
        0,
        "no scratch files stay"
    );

    // The same failures again change nothing: the generation stays.
    let (again, _) = sync(&w, dir.path());
    assert!(again.unchanged, "{again:?}");
    assert_eq!(again.generation, m.generation);
}

#[test]
fn many_new_files_failing_refuse_the_switch() {
    let dir = tempfile::tempdir().unwrap();
    // Two of the fixture's files are bad: far above the default 1%.
    let (m, _) = sync_at(&world(&[]), dir.path(), 1.0);
    assert!(
        m.refused_switch
            .as_deref()
            .is_some_and(|r| r.contains("files failed")),
        "{m:?}"
    );
    assert!(m.generation.is_none());
    assert!(Store::new(dir.path()).failed_manifest_path().is_file());
}

#[test]
fn an_unreadable_index_of_a_served_source_keeps_the_current_generation() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(&[]);
    let (first, _) = sync(&w, dir.path());
    let store = Store::new(dir.path());
    let before = store.current_generation().unwrap();
    assert_eq!(first.generation.as_deref(), Some(before.as_str()));

    // Google Fonts' index now arrives damaged.
    let mut w2 = world(&[]);
    let server = Arc::get_mut(&mut w2.server).unwrap();
    server
        .files
        .insert("indexes/google-fonts.json.gz".into(), b"damaged".to_vec());
    server
        .files
        .insert("indexes/google-fonts.json".into(), b"damaged".to_vec());
    let (m, _) = sync(&w2, dir.path());
    assert!(
        m.refused_switch
            .as_deref()
            .is_some_and(|r| r.contains("google/fonts")),
        "{m:?}"
    );
    assert_eq!(store.current_generation().unwrap(), before);
}

#[tokio::test]
async fn a_takedown_applies_even_when_the_switch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = sync(&world(&[]), dir.path());
    let before = first.generation.unwrap();
    let app = app(dir.path());
    let served = sha(ORBITRON);
    let face = format!("/v1/faces/{served}/list/ascii.woff2");
    assert_eq!(
        status(&app, &format!("/v1/files/{served}")).await,
        StatusCode::OK
    );
    assert_eq!(status(&app, &face).await, StatusCode::OK);

    // The next sync reads a takedown of that font, but Google Fonts' index arrives damaged, so it
    // keeps the old generation (which still holds the font's subsets).
    let mut w = world(&[&served]);
    let server = Arc::get_mut(&mut w.server).unwrap();
    server
        .files
        .insert("indexes/google-fonts.json.gz".into(), b"damaged".to_vec());
    server
        .files
        .insert("indexes/google-fonts.json".into(), b"damaged".to_vec());
    let (m, _) = sync(&w, dir.path());
    assert!(m.refused_switch.is_some(), "{m:?}");
    assert_eq!(Store::new(dir.path()).current_generation().unwrap(), before);

    // The running server picks the list up with its next poll, without a new generation.
    assert!(!app.reload().unwrap());
    assert_eq!(
        status(&app, &format!("/v1/files/{served}")).await,
        StatusCode::GONE
    );
    assert_eq!(status(&app, &face).await, StatusCode::GONE);
}

fn app(dir: &std::path::Path) -> Arc<App> {
    let app = App::new(Config::new(dir)).unwrap();
    assert!(app.reload().unwrap());
    app
}

async fn status(app: &Arc<App>, path: &str) -> StatusCode {
    app.router()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn the_server_answers_410_for_taken_down_files_and_serves_extra_files() {
    let dir = tempfile::tempdir().unwrap();
    let orbitron = sha(ORBITRON);
    let w = world(&[&orbitron]);
    // A copy from before the takedown is on the volume: the sync deletes it.
    let store = Store::new(dir.path());
    store.put(Kind::File, &orbitron, ORBITRON).unwrap();
    let (m, _) = sync(&w, dir.path());
    assert_eq!(m.removed_deleted, 1);
    assert!(!store.path(Kind::File, &orbitron).exists());

    let app = app(dir.path());
    assert_eq!(
        status(&app, &format!("/v1/files/{orbitron}")).await,
        StatusCode::GONE
    );
    assert_eq!(
        status(&app, &format!("/v1/licences/{orbitron}")).await,
        StatusCode::GONE
    );
    assert_eq!(
        status(
            &app,
            &format!("/v1/faces/{orbitron}/list/sample-abcdef012345.woff2")
        )
        .await,
        StatusCode::GONE
    );
    assert_eq!(
        status(&app, &format!("/v1/files/{}", sha(BARTLE))).await,
        StatusCode::OK
    );
    assert_eq!(
        status(&app, &format!("/v1/licences/{}", sha(FONTLOG))).await,
        StatusCode::OK
    );
    // A file the index lists but the sync dropped, and one nobody listed, are plain misses.
    for bad in [tampered(ABEEZEE, 100), b"never listed".to_vec()] {
        assert_eq!(
            status(&app, &format!("/v1/files/{}", sha(&bad))).await,
            StatusCode::NOT_FOUND
        );
    }
    let _ = &w.removed;
}
