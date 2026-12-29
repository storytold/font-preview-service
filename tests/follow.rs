//! `sync --follow` against a fake release: a newer valid record syncs, switches, then serves; a
//! bad, older or incomplete one keeps the generation and record in use.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::sign::{Key, REPO, record};
use common::{Local, config, file_entry, fixture_from, serve};
use craft_font_store::{SignedError, Trust};
use font_preview_service::follow::{Followed, Options, check_repo, follow, saved_record};
use font_preview_service::server::{App, Config};
use font_preview_service::store::Store;
use font_preview_service::sync::{Fetch, run};
use serde_json::json;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use tower::ServiceExt;

const ABEEZEE: &[u8] = include_bytes!("data/ABeeZee-Regular.ttf");
const BARTLE: &[u8] = include_bytes!("data/BBHBartle-Regular.ttf");
const NOW: u64 = 5_000;
/// Two index commits: the deployment pin, and a newer one.
const PIN: &str = "1111111111111111111111111111111111111111";
const NEWER: &str = "2222222222222222222222222222222222222222";

/// Signing is slow in a debug build: one key pair for all tests.
fn keys() -> &'static (Key, Key) {
    static KEYS: OnceLock<(Key, Key)> = OnceLock::new();
    KEYS.get_or_init(|| (Key::new(), Key::new()))
}

fn trust() -> Trust {
    keys().0.trust()
}

/// One Google Fonts index, served locally. `with_bartle` adds a second family, so the two
/// versions differ.
fn index(with_bartle: bool) -> common::Fixture {
    let abeezee = json!({"family": "ABeeZee", "license": "OFL", "sample_script": "Latn",
        "files": [file_entry("ofl/abeezee/ABeeZee-Regular.ttf", ABEEZEE)]});
    let bartle = json!({"family": "BBH Bartle", "license": "OFL", "sample_script": "Latn",
        "files": [file_entry("ofl/bbhbartle/BBHBartle-Regular.ttf", BARTLE)]});
    let families = if with_bartle {
        json!([abeezee, bartle])
    } else {
        json!([abeezee])
    };
    fixture_from(
        families,
        vec![
            ("ofl/abeezee/ABeeZee-Regular.ttf", ABEEZEE.to_vec()),
            ("ofl/bbhbartle/BBHBartle-Regular.ttf", BARTLE.to_vec()),
        ],
        json!({"Latn": {"text": "Whereas recognition", "method": "udhr", "language": "en_Latn"}}),
    )
}

/// The network: two index repositories by commit and the latest release's assets, which a test
/// replaces between runs.
struct World {
    pin: (Local, String),
    newer: (Local, String),
    release: Mutex<HashMap<String, Vec<u8>>>,
    /// Served once instead of the release's `index-pin.json.sig`.
    stale_signature: Mutex<Option<Vec<u8>>>,
    /// The release answers 503.
    down: std::sync::atomic::AtomicBool,
    /// Requests made to the release.
    release_requests: std::sync::atomic::AtomicUsize,
    /// Whether the volume held a served record when the newer index was first read.
    saved_when_syncing: Mutex<Vec<bool>>,
    volume: std::path::PathBuf,
}

impl World {
    fn new(volume: &std::path::Path) -> Self {
        let (a, b) = (index(false), index(true));
        let (pa, pb) = (serve(a.server.clone()), serve(b.server.clone()));
        Self {
            pin: (Local(pa), a.sources_sha256),
            newer: (Local(pb), b.sources_sha256),
            release: Mutex::default(),
            stale_signature: Mutex::default(),
            down: std::sync::atomic::AtomicBool::new(false),
            release_requests: std::sync::atomic::AtomicUsize::new(0),
            saved_when_syncing: Mutex::default(),
            volume: volume.to_path_buf(),
        }
    }

    fn pin_sha(&self) -> &str {
        &self.pin.1
    }

    fn newer_sha(&self) -> &str {
        &self.newer.1
    }

    /// Publishes a release with `record` signed by `key`.
    fn publish(&self, record: &[u8], key: &Key) {
        let mut release = self.release.lock().unwrap();
        release.insert("index-pin.json".into(), record.to_vec());
        release.insert("index-pin.json.sig".into(), key.sign(record));
    }

    fn publish_signed(&self, record: &[u8]) {
        self.publish(record, &keys().0);
    }

    fn config(&self) -> font_preview_service::sync::Config {
        config(&self.volume, self.pin_sha())
    }

    fn follow(&self, options: &Options) -> Result<Followed, String> {
        self.follow_trusting(options, &trust())
    }

    fn follow_trusting(&self, options: &Options, trust: &Trust) -> Result<Followed, String> {
        let mut cfg = self.config();
        cfg.commit = PIN.into();
        follow(&cfg, options, trust, self, NOW, &|_| {})
    }

    fn served(&self) -> Option<Vec<u8>> {
        saved_record(&Store::new(&self.volume)).map(|(record, _)| record)
    }

    fn current(&self) -> String {
        Store::new(&self.volume).current_generation().unwrap()
    }
}

impl Fetch for World {
    fn get_to(&self, url: &str, max: u64, sink: &mut dyn Write) -> Result<(), String> {
        if let Some(name) = url.strip_prefix(&format!(
            "https://github.com/{REPO}/releases/latest/download/"
        )) {
            self.release_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("HTTP 503".into());
            }
            if name == "index-pin.json.sig"
                && let Some(stale) = self.stale_signature.lock().unwrap().take()
            {
                return sink.write_all(&stale).map_err(|e| e.to_string());
            }
            let release = self.release.lock().unwrap();
            let bytes = release.get(name).ok_or("HTTP 404")?;
            return sink.write_all(bytes).map_err(|e| e.to_string());
        }
        // Fetches are made against the index commit they name.
        if url.contains(NEWER) {
            self.saved_when_syncing.lock().unwrap().push(
                self.served()
                    .is_some_and(|r| r.windows(NEWER.len()).any(|w| w == NEWER.as_bytes())),
            );
            return self.newer.0.get_to(url, max, sink);
        }
        self.pin.0.get_to(url, max, sink)
    }
}

/// A volume that serves the pin, as a fresh pod does after its first plain sync.
fn volume_on_the_pin(world: &World) {
    let mut cfg = world.config();
    cfg.commit = PIN.into();
    run(&cfg, world, &|_| {}).unwrap();
}

async fn get(app: &Arc<App>, uri: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .router()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, body.to_vec())
}

#[tokio::test]
async fn a_newer_record_syncs_switches_and_only_then_is_served() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let app = App::new(Config::new(dir.path())).unwrap();
    assert!(app.reload().unwrap());
    let before = world.current();

    let newer = record(NEWER, world.newer_sha(), 2000);
    world.publish_signed(&newer);
    let followed = world.follow(&Options::default()).unwrap();
    assert_eq!(
        followed,
        Followed::Moved {
            issued: 2000,
            commit: NEWER.into()
        }
    );

    assert_ne!(world.current(), before, "current moved to a new generation");
    assert!(world.current().contains(NEWER));
    assert!(
        !world
            .saved_when_syncing
            .lock()
            .unwrap()
            .iter()
            .any(|saved| *saved),
        "the record was not served while its files were synced"
    );
    assert_eq!(world.served().unwrap(), newer);

    // The server serves it once it has loaded the generation, not before.
    assert_eq!(
        get(&app, "/v1/index-pin.json").await.0,
        StatusCode::NOT_FOUND
    );
    assert!(app.reload().unwrap());
    let (status, body) = get(&app, "/v1/index-pin.json").await;
    assert_eq!((status, body), (StatusCode::OK, newer.clone()));
    let (status, sig) = get(&app, "/v1/index-pin.json.sig").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sig, keys().0.sign(&newer), "the envelope as published");

    // The same record again: nothing to do.
    assert_eq!(
        world.follow(&Options::default()).unwrap(),
        Followed::UpToDate { issued: 2000 }
    );
}

#[tokio::test]
async fn a_record_is_not_served_for_another_generation() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let newer = record(NEWER, world.newer_sha(), 2000);
    world.publish_signed(&newer);
    world.follow(&Options::default()).unwrap();

    // An operator pins the older index again: its generation is built and switched.
    let mut cfg = world.config();
    cfg.commit = PIN.into();
    cfg.tuning.force = true;
    run(&cfg, &world, &|_| {}).unwrap();
    let app = App::new(Config::new(dir.path())).unwrap();
    assert!(app.reload().unwrap());
    assert_eq!(
        get(&app, "/v1/index-pin.json").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&app, "/v1/index-pin.json.sig").await.0,
        StatusCode::NOT_FOUND
    );
}

/// Follows the newer record, then returns what is in force.
fn followed_newer(world: &World) -> (String, Vec<u8>) {
    let newer = record(NEWER, world.newer_sha(), 2000);
    world.publish_signed(&newer);
    world.follow(&Options::default()).unwrap();
    (world.current(), newer)
}

fn assert_kept(world: &World, current: &str, served: Option<&[u8]>) {
    assert_eq!(world.current(), current, "current stays");
    assert_eq!(world.served().as_deref(), served, "the served record stays");
}

#[test]
fn a_bad_signature_keeps_the_current_generation_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let before = world.current();

    // Signed by a key the service does not trust.
    let newer = record(NEWER, world.newer_sha(), 2000);
    world.publish(&newer, &keys().1);
    let err = world.follow(&Options::default()).unwrap_err();
    assert!(err.contains(&SignedError::NotSigned.to_string()), "{err}");
    assert_kept(&world, &before, None);

    // A record changed after signing.
    world.publish_signed(&newer);
    let changed = String::from_utf8(newer.clone())
        .unwrap()
        .replace("2000", "2001");
    world
        .release
        .lock()
        .unwrap()
        .insert("index-pin.json".into(), changed.into_bytes());
    assert!(world.follow(&Options::default()).is_err());
    assert_kept(&world, &before, None);
    assert!(
        !world.saved_when_syncing.lock().unwrap().iter().any(|s| *s),
        "never served"
    );
}

#[test]
fn an_older_record_or_one_below_the_pin_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let (current, newer) = followed_newer(&world);

    // The release goes back to an older record.
    world.publish_signed(&record(PIN, world.pin_sha(), 1000));
    let err = world.follow(&Options::default()).unwrap_err();
    assert!(
        err.contains("older") || err.to_lowercase().contains("rollback") || err.contains("floor"),
        "{err}"
    );
    assert_kept(&world, &current, Some(&newer));

    // On a fresh volume the pin's own `issued` is the floor.
    let fresh = tempfile::tempdir().unwrap();
    let world = World::new(fresh.path());
    volume_on_the_pin(&world);
    let before = world.current();
    world.publish_signed(&record(NEWER, world.newer_sha(), 1500));
    assert!(
        world
            .follow(&Options {
                issued_floor: 2000,
                ..Options::default()
            })
            .is_err()
    );
    assert_kept(&world, &before, None);
    assert!(
        world
            .follow(&Options {
                issued_floor: 1499,
                ..Options::default()
            })
            .is_ok()
    );
}

#[test]
fn a_missing_file_keeps_the_current_generation_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let before = world.current();

    // No release at all, then a record without its signature.
    assert!(
        world
            .follow(&Options::default())
            .unwrap_err()
            .contains("no index-pin.json")
    );
    let newer = record(NEWER, world.newer_sha(), 2000);
    world.publish_signed(&newer);
    world.release.lock().unwrap().remove("index-pin.json.sig");
    assert!(
        world
            .follow(&Options::default())
            .unwrap_err()
            .contains("404")
    );
    assert_kept(&world, &before, None);

    // A record whose index the mirror does not have (the sha is not its `sources.json`).
    world.publish_signed(&record(NEWER, &"0".repeat(64), 3000));
    assert!(world.follow(&Options::default()).is_err());
    assert_kept(&world, &before, None);
}

#[test]
fn a_release_that_lands_between_the_two_requests_is_fetched_again() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    world.publish_signed(&record(NEWER, world.newer_sha(), 2000));
    // The first signature belongs to the previous release.
    *world.stale_signature.lock().unwrap() = Some(keys().0.sign(b"the previous record"));
    assert!(matches!(
        world.follow(&Options::default()),
        Ok(Followed::Moved { .. })
    ));
}

#[test]
fn options_read_the_pin_floor() {
    let get = |v: &'static str| move |k: &str| (k == "INDEX_ISSUED").then(|| v.to_string());
    assert_eq!(Options::from_lookup(|_| None).unwrap().issued_floor, 0);
    assert_eq!(
        Options::from_lookup(get("1766150000"))
            .unwrap()
            .issued_floor,
        1_766_150_000
    );
    assert!(Options::from_lookup(get("yesterday")).is_err());
}

const OFFLINE_OK: Options = Options {
    issued_floor: 0,
    offline_ok: true,
};

#[test]
fn an_unreachable_release_keeps_a_generation_built_from_a_verified_record() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let (current, newer) = followed_newer(&world);
    world.down.store(true, std::sync::atomic::Ordering::Relaxed);

    assert!(world.follow(&Options::default()).is_err(), "off by default");
    assert_eq!(
        world.follow(&OFFLINE_OK).unwrap(),
        Followed::Kept { issued: 2000 }
    );
    assert_kept(&world, &current, Some(&newer));

    // A floor above the record: the generation is not at or above the pin.
    let above = Options {
        issued_floor: 2500,
        ..OFFLINE_OK
    };
    assert!(world.follow(&above).is_err());
}

#[test]
fn an_unreachable_release_without_a_verified_generation_fails() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    world.down.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(world.follow(&OFFLINE_OK).is_err(), "no current");

    // A generation from the plain pin has no verified record.
    world
        .down
        .store(false, std::sync::atomic::Ordering::Relaxed);
    volume_on_the_pin(&world);
    world.down.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(world.follow(&OFFLINE_OK).is_err());

    // A reachable release that refuses the record still fails.
    world
        .down
        .store(false, std::sync::atomic::Ordering::Relaxed);
    world.publish(&record(NEWER, world.newer_sha(), 2000), &keys().1);
    assert!(world.follow(&OFFLINE_OK).is_err());
}

#[test]
fn offline_ok_keeps_a_verified_generation_on_any_failure() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let (current, newer) = followed_newer(&world);
    let kept = || {
        assert_eq!(
            world.follow(&OFFLINE_OK).unwrap(),
            Followed::Kept { issued: 2000 }
        );
        assert_kept(&world, &current, Some(&newer));
    };

    // A record signed by a key the service does not trust.
    world.publish(&record(NEWER, world.newer_sha(), 3000), &keys().1);
    assert!(world.follow(&Options::default()).is_err(), "off by default");
    kept();

    // The release goes back to an older record.
    world.publish_signed(&record(PIN, world.pin_sha(), 1000));
    assert!(world.follow(&Options::default()).is_err());
    kept();

    // A newer record whose sync fails: its sha is not the index's `sources.json`.
    world.publish_signed(&record(NEWER, &"0".repeat(64), 3000));
    assert!(world.follow(&Options::default()).is_err());
    kept();

    // No record at all.
    world.release.lock().unwrap().clear();
    assert!(world.follow(&Options::default()).is_err());
    kept();
}

#[test]
fn offline_ok_keeps_a_verified_generation_when_a_key_list_drops_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let (current, _) = followed_newer(&world);

    // The root replaces the CI key that signed the saved record, and the release still holds
    // that record.
    let (ci, other) = keys();
    let trust = ci.trust_with_root(other);
    let list = other.key_list(1);
    {
        let mut release = world.release.lock().unwrap();
        release.insert("index-keys.json.sig".into(), other.sign(&list));
        release.insert("index-keys.json".into(), list);
    }
    assert_eq!(
        world.follow_trusting(&OFFLINE_OK, &trust).unwrap(),
        Followed::Kept { issued: 2000 }
    );
    assert_kept(&world, &current, None);

    // The next run finds no verified record for the generation, so it fails.
    assert!(world.follow_trusting(&OFFLINE_OK, &trust).is_err());
    assert_eq!(world.current(), current);
}

#[test]
fn a_record_that_cannot_be_saved_after_the_switch_says_current_moved() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    let before = world.current();
    world.publish_signed(&record(NEWER, world.newer_sha(), 2000));
    // A directory where the saved record goes: the sync works, the save does not.
    std::fs::create_dir(dir.path().join("index-pin.json.saved")).unwrap();

    let err = world.follow(&Options::default()).unwrap_err();
    assert!(err.contains("current now serves"), "{err}");
    assert!(err.contains("could not be saved"), "{err}");
    assert!(!err.contains("in use stay"), "{err}");
    assert_ne!(world.current(), before, "current did move");
    assert!(world.served().is_none());
}

#[test]
fn another_index_repo_is_a_configuration_error() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    let mut cfg = world.config();
    cfg.repo = "someone/else".into();
    assert!(check_repo(&world.config(), &trust()).is_ok());
    assert!(
        check_repo(&cfg, &trust())
            .unwrap_err()
            .contains("INDEX_REPO")
    );
    assert!(follow(&cfg, &Options::default(), &trust(), &world, NOW, &|_| {}).is_err());
}

/// The release's files are served, but the file of BBH Bartle is not.
struct WithoutBartle<'a>(&'a World);

impl Fetch for WithoutBartle<'_> {
    fn get_to(&self, url: &str, max: u64, sink: &mut dyn Write) -> Result<(), String> {
        if url.contains("BBHBartle") {
            return Err("HTTP 404".into());
        }
        self.0.get_to(url, max, sink)
    }
}

#[test]
fn a_generation_built_with_failures_is_logged_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    world.publish_signed(&record(NEWER, world.newer_sha(), 2000));
    let mut cfg = world.config();
    cfg.commit = PIN.into();
    // One of the new index's two files: far above the default share that refuses a switch.
    cfg.tuning.max_failed_percent = 60.0;

    let lines = Mutex::new(Vec::<String>::new());
    let log = |line: &str| lines.lock().unwrap().push(line.to_string());
    let followed = follow(
        &cfg,
        &Options::default(),
        &trust(),
        &WithoutBartle(&world),
        NOW,
        &log,
    );
    assert!(
        matches!(followed, Ok(Followed::Moved { .. })),
        "{followed:?}"
    );
    assert!(
        lines.lock().unwrap().iter().any(|l| l.starts_with(
            "WARNING 1 failures: those indexes and files are left out of the generation"
        )),
        "{:?}",
        lines.lock().unwrap()
    );
}

#[test]
fn a_follow_run_waits_for_the_sync_lock_before_reading_the_release() {
    let dir = tempfile::tempdir().unwrap();
    let world = World::new(dir.path());
    volume_on_the_pin(&world);
    world.publish_signed(&record(NEWER, world.newer_sha(), 2000));

    // Another sync or follow run holds the lock.
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(".sync.lock"))
        .unwrap();
    held.lock().unwrap();
    std::thread::scope(|s| {
        let run = s.spawn(|| world.follow(&Options::default()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            world
                .release_requests
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "nothing is read while another run holds the lock"
        );
        held.unlock().unwrap();
        assert!(matches!(run.join().unwrap(), Ok(Followed::Moved { .. })));
    });
}
