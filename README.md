# font-preview-service

A small Rust web service that serves font previews: the font files and licence
files themselves, the subsets precomputed for a generation, and WOFF2 subsets
built on demand for an arbitrary list of codepoints.

> **Status:** serving. The service reads a *generation* built by its own `sync`
> subcommand; `FONTS_DIR` points at the volume that holds it.

## Image

Published to GitHub Packages as `ghcr.io/storytold/font-preview-service`, with a mirror at
`docker.io/storytold/font-preview-service`.

- Built for `linux/amd64` and `linux/arm64`, each on a native Ubuntu 26.04 runner, then merged into one multi-arch manifest.
- Builds on the [Docker Hardened Images](https://docs.docker.com/dhi/) Rust images (`dhi.io/rust`, `-dev` variant for the build stage), pinned by digest. The runtime stage runs as a nonroot user (uid 65532).
- A single `ENTRYPOINT` runs the binary. Pass configuration through environment variables, not arguments.

Tags:

| Trigger | Tags |
| --- | --- |
| Push to `main` | `main`, `latest` |
| Push of `v*` tag | semver tags (for example `1.2.3`, `1.2`) |
| Manual run | branch tag |

## How it serves

The binary never reads the font sets baked into the image. It serves whatever
`FONTS_DIR` holds, which is a volume `sync` writes:

```
$FONTS_DIR/
  current -> gen-<index commit>-<n>   symlink, switched atomically
  removed.json                        takedown list; servers re-read it every 30 s, whatever the generation
  files/<sha256>                      every font the index lists
  licences/<sha256>                   their licence, notice and extra files (FONTLOG, AUTHORS)
  gen-.../static/<sha256>/<inst>.woff2  precomputed subsets
  gen-.../faces.json                    what the server loads
  gen-.../removed.json                  sha256 of the files the mirror took down
  gen-.../manifest.json                 how the generation was built
```

The server resolves `current` every 30 seconds and loads the generation behind
it, so a new one appears without a restart. It also re-reads on `SIGHUP`.

## Sync

`sync` mirrors every font and licence the pinned index lists into the
content-addressed store, precomputes the static subsets, and only then switches
`current`:

```sh
FONTS_DIR=/data \
INDEX_COMMIT=995ef2000a0159d70da245e22cfa0797a0756ae8 \
INDEX_SHA256=743cfb4c57176befe8190108efcba43f315de33e747b15ec8694c0625a14c24f \
/font-preview-service sync
```

| Variable | Default | Purpose |
| --- | --- | --- |
| `FONTS_DIR` | required | The store and the generations. Must be writable. |
| `INDEX_REPO` | `storytold/craft-font-index` | Index repository, `owner/name`. |
| `INDEX_COMMIT` | required | 40 lowercase hex digits. |
| `INDEX_SHA256` | required | sha256 of `sources.json` at that commit, 64 lowercase hex digits. |
| `SERVICE_URL` | `https://fonts.artcraft.build` | The service's own address. URL templates that start with it are skipped: the sync is filling the store they would read. |
| `REMOVED_REPO` | `storytold/craft-font-mirror` | Repository whose `removed.json` lists the files taken down, `owner/name`. |
| `REMOVED_REF` | `main` | Branch, tag or commit of that file. |
| `SYNC_THREADS` | available parallelism, at most 4 | Workers. |
| `SYNC_MEMORY_MB` | `512` | Summed size of the font files being subset at once. |
| `SYNC_MAX_FAILED_PERCENT` | `1` | Above this share of faces whose subset failed, or of files that could not be fetched or checked, the run keeps `current` and records why in `manifest.failed.json`. |
| `SYNC_VERIFY` | `hash` | `hash` reads every stored file and checks its sha256 on each run, so a damaged file is fetched again; `size` only checks sizes and reads no file, which makes a start with nothing new fast on a large volume. |
| `SYNC_FORCE` | unset | `1` builds a generation even when the index is unchanged. |
| `SYNC_KEEP_ON_FAILURE` | unset | `1` makes a refused or failed run exit 0 when a complete generation is on the volume, for pods that must start on it. Unset, such a run exits 1. |

Behaviour worth knowing:

- **Format 1.3 (the ArtCraft Fonts index).** A file may come from a URL template
  (entry, family or source level) or, for a release's zip, from `archive`. The sync
  downloads each archive once, checks its sha256 (and size when the index gives
  it), reads only the members the index lists, and refuses links, folders, paths
  outside the archive, repeated names and members over their size. Archives are
  capped at 256 MiB and handled one at a time. Every file is checked against its
  size and sha256 before it is stored. Fonts stream to disk: memory does not
  grow with file size.
- **One bad index or file does not stop the run.** A file that cannot be had or
  whose bytes differ from the index is not stored and is left out of the
  generation; an index that cannot be read is skipped. Both are listed in
  `failures` and the log, and the run still exits 0 because `current` serves the rest. The exception is an index of a source the
  current generation serves: its failure keeps `current` and the run exits 1 (0 with
  `SYNC_KEEP_ON_FAILURE=1`), so a network error cannot take that source out.
- **Takedowns.** Each run reads `removed.json` (a JSON array of sha256) from the
  mirror repository, writes it to `removed.json` on the volume (so a refused switch
  does not delay it), deletes those blobs, leaves them out of the generation and
  stores the list in it. The server answers `410` for them on `/v1/files`,
  `/v1/licences` and `/v1/faces`. A list read from the jsDelivr copy (the repository's raw file did not answer) is merged
  with the list in force, so a stale CDN copy cannot lift a takedown. A mirror with no
  `removed.json` has no removals; one that cannot be read leaves the current generation's list in force and adds
  a warning to the manifest.

- **The index must be format 1.2 or newer.** Format 1.1 has no `samples` table, so every
  `sample` and `var` subset fails with *"the index gives no sample text"* and the
  run refuses to switch `current`. The server reads the extra 1.2 fields through
  its own view; do not pin an older commit to "fix" a failure.
- **A run with nothing to do downloads nothing.** It reports `unchanged: current -> … stays`
  and exits 0 after fetching `sources.json`, the indexes and `removed.json`, and
  hashing every stored file (the whole volume is read once; the time is its read
  speed). `SYNC_VERIFY=size` skips the hashing.
- **A refused switch keeps the old generation.** Too many failed subsets or files
  (`SYNC_MAX_FAILED_PERCENT`), the index of a served source failing, or no index
  readable, write `manifest.failed.json` and leave `current` where it was, so the
  service keeps serving the previous generation.
- **Exit codes.** 0 when `current` holds this run's index, with or without files left
  out. A run that could not switch (a refusal, an index that does not match its pin,
  `sources.json` unreadable, GitHub down) exits 1, so a deploy sees that the new pin is
  not live; `current` keeps the old generation. With `SYNC_KEEP_ON_FAILURE=1` it exits 0
  instead when a complete generation is on the volume (the reason is in the log), so a
  starting pod is not held back. 1 when there is nothing to serve. 2 for bad
  configuration.
- **Concurrent syncs wait.** The sync holds `FONTS_DIR/.sync.lock`; a second one logs
  that it waits and then does the cheap unchanged run.
- **Downloads retry** a 429 or 5xx up to three tries, honouring `Retry-After` (at most
  30 s).
- **Old generations are pruned** after a successful switch, but font files are
  content-addressed and shared, so a re-run usually fetches nothing.

On the craft cluster the first run on an empty volume took about four minutes
(5,399 files, 3.9 GB, then subsets for 3,910 faces); later runs are no-ops.

## Configuration

Server variables:

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `8000` | TCP port the server binds on all interfaces. Keep it above 1024 for the nonroot runtime. |
| `METRICS_PORT` | `9100` | Prometheus metrics, never on the API port. |
| `FONTS_DIR` | required | The volume `sync` fills. Read only at runtime. |
| `ONDEMAND_RATE` | `50` | Per-IP token refill per second on on-demand routes; `0` turns the limit off. |
| `ONDEMAND_BURST` | `200` | Per-IP bucket size. |
| `ONDEMAND_CONCURRENCY` | available parallelism | Subsets computed at once. |
| `ONDEMAND_QUEUE` | 4 × concurrency | Requests that may wait for a slot; beyond it, 503. One client (as `ONDEMAND_RATE` counts them) holds at most half of the slots and queue together; beyond that, 429. |
| `FACE_CACHE` | `500` | Font files the subsetter keeps in memory. |
| `FACE_CACHE_MB` | `256` | Summed size of those font files. |
| `RESPONSE_CACHE_MB` | `256` | On-demand results. |
| `FILES_BR_CACHE_MB` | `64` | Brotli-compressed file downloads. |
| `FILES_CONCURRENCY` | `64` | File downloads sent at once. |
| `FILES_QUEUE` | 16 × `FILES_CONCURRENCY` | Downloads that may wait up to 2 s for a slot; beyond that, 503 with `Retry-After`. |
| `CLIENT_IP_HEADER` | unset | Header carrying the client address, set by the proxy in front (`CF-Connecting-IP` behind Cloudflare). |

## Endpoints

| Method | Path | Response |
| --- | --- | --- |
| `GET` | `/healthz` | `200 ok`. Liveness: it says nothing about whether a generation is loaded. |
| `GET` | `/readyz` | `200 ready`, or `503` while shutting down or before a generation loads. |
| `GET` | `/v1/manifest.json` | Generation name, index pin, face count and limits. |
| `GET` | `/v1/index-pin.json`, `/v1/index-pin.json.sig` | The signed index record of the generation being served and its signature, as published; `404` until `sync --follow` has saved one for this generation. |
| `GET` | `/v1/files/{sha256}` | The font file itself. |
| `GET` | `/v1/licences/{sha256}` | The licence or notice file. |
| `GET` | `/v1/faces/{sha256}/{inst}/sample-{hash}.woff2` | Precomputed sample subset; `hash` is the sample text's hash from `faces.json`. |
| `GET` | `/v1/faces/{sha256}/{inst}/ascii.woff2` | Precomputed printable-ASCII subset. |
| `GET` | `/v1/faces/{sha256}/{inst}/u/{codepoints}.woff2` | Subset built on demand. |

`{inst}` is one of:

- `list` — the instance a font list shows, and the one the static subsets are
  precomputed for;
- `var` — the variable-font instance (`list` on a static face);
- a **named instance key**, exactly as the generation's `faces.json` has it
  (`regular`, `wght-400`-style keys are derived by `precompute::naming`, so read
  the key out of `faces.json` rather than guessing).

`{codepoints}` is canonical: sorted lowercase hex, ranges joined with `,` (for
example `20,41-5a,e9`), at most 256 codepoints. The `.woff2` suffix is part of the
URL for `u/` and `sample-`; without it the route answers 404.

## Running

```sh
docker run --rm -p 8000:8000 \
  -v /path/to/fonts:/data \
  docker.io/storytold/font-preview-service:latest
curl http://localhost:8000/readyz
```

Without a volume holding a generation, `/healthz` answers `ok` and every `/v1`
route answers 503.

## Development

Requires a recent stable Rust toolchain (edition 2024).

```sh
cargo run                 # listens on :8000; needs FONTS_DIR
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

## Fonts

The image still carries these font sets, each with its licence files, though the
server no longer reads them: `sync` fetches the same files from the URLs the index
lists. CI fetches them at pinned upstream commits, so the repository does not
store them.

| Source | Pinned commit | Contents | Licence files |
| --- | --- | --- | --- |
| [google/fonts](https://github.com/google/fonts) | `e7db6ca` | `ofl/`, `apache/`, `ufl/` families | Per-family licence files in each directory |
| [notofonts/noto-fonts](https://github.com/notofonts/noto-fonts) | `ffebf8c` | `unhinted/` fonts | `LICENSE` |
| [notofonts/noto-cjk](https://github.com/notofonts/noto-cjk) | `f8d1575` | `Sans/OTF/` fonts | `LICENSE` |

The sets are large — about 4 GB on disk in the image — which is why the image is
large. Google Fonts families are licensed under the SIL Open Font License, Apache
2.0 and the Ubuntu Font License. Keep the licence files with the fonts when
redistributing; `sync` mirrors them into `licences/` for the same reason.

To change a pin, edit the `*_SHA` variables in the "Fetch font sources (pinned)"
step of `.github/workflows/docker-publish.yml`.

## Following the signed index

`sync` syncs the index commit the deployment pins. `sync --follow` moves to the newest
index on its own, so an index change needs no new pin and no manual sync:

```sh
FONTS_DIR=/data \
INDEX_COMMIT=995ef2000a0159d70da245e22cfa0797a0756ae8 \
INDEX_SHA256=743cfb4c57176befe8190108efcba43f315de33e747b15ec8694c0625a14c24f \
INDEX_ISSUED=<issued of the pin's signed record, optional> \
/font-preview-service sync --follow
```

`craft-font-index` publishes every index change as a signed record (`index-pin.json` and
`index-pin.json.sig`, with the root-signed `index-keys.json` and `.sig` when one was issued;
see its `docs/signing.md`). A follow run:

1. fetches the record from `https://github.com/<INDEX_REPO>/releases/latest/download/` and
   verifies it with craft-font-store, against the keys compiled into the build. A record whose
   signature does not match the file (a release landed between the two requests) is fetched
   once more;
2. refuses a record whose `issued` is below the one the volume serves or below `INDEX_ISSUED`,
   the deployment pin's own record and the floor of a fresh volume (without it, a fresh volume
   takes any record the keys sign). A record at that `issued` is taken as the one already
   served;
3. runs the same sync as above for the record's commit and `sources.json` hash, and switches
   `current`;
4. only then saves the record and its signature (`FONTS_DIR/index-pin.json.saved`).

The server serves them at `/v1/index-pin.json` and `/v1/index-pin.json.sig` as the exact
published bytes, and only while the generation it has loaded was built from that record's
commit. Apps therefore adopt an index only after the mirror holds its files. Before the first
record is saved, after a plain `sync` of another pin and after a rollback of `current`, both
answer `404`.

| Exit | Meaning |
| --- | --- |
| 0 | The mirror serves the newest record: it was already, or it was synced and switched to now. |
| 1 | Following failed: no release or record, a bad signature, an older record, a missing file or a refused sync. `current` and the record being served are as before; the reason is the last log line (`ERROR follow: …`) and stderr. The one exception: when `current` was switched to the new record's generation and only saving the record failed, the line says so (`current now serves …, but its record could not be saved`) and `/v1/index-pin.json` answers `404` until the next run. A scheduled run tries again at its next start. |
| 2 | Bad configuration, including an `INDEX_REPO` that is not the repository whose keys are compiled in. |

`sync --follow --offline-ok` is for the init container. When following fails for any reason (an unreachable release, a refused or rolled-back record, a key list that drops the saved record, a refused sync or switch) and `current` holds a generation built from a verified record at or above `INDEX_ISSUED`, it keeps that generation, logs `WARNING follow: …` with the reason and exits 0, so the pod starts. It exits 1 only when there is no such generation (an empty volume, or one on a plain `sync` of the pin).

`SYNC_KEEP_ON_FAILURE` does not apply. The scheduled run (for example an hourly CronJob) is plain
`sync --follow`, without `--offline-ok`, so every failure to follow exits 1 and keeps alerting.
The service holds no private key and cannot forge a record. Run `sync --follow` on a schedule
instead of plain `sync`: a plain `sync` moves `current` back to the pin. After pinning a new
commit by hand, set `INDEX_ISSUED` to its record's `issued`.

A follow run holds the same lock as `sync` from reading the saved record until the new one is
saved, so two runs never overlap and `current` never moves back to an older record.

## Deployment

The craft cluster runs one replica with `sync` as an init container against a
20Gi `ReadWriteOnce` claim, readiness on `/readyz` and liveness on `/healthz`; see
`apps/production/font-preview-service` in `craft-service-infrastructure`, which
also documents the index pin. Two replicas are not possible while the generation
lives on a `ReadWriteOnce` volume, and the Deployment uses `strategy: Recreate`
for the same reason.

## CI

| Workflow | Runs on | Does |
| --- | --- | --- |
| `docker-publish.yml` | push to `main`, `v*` tags, manual | Fetches fonts, builds both architectures, pushes the multi-arch image to GHCR and Docker Hub. |
| `docker-build.yml` | same-repo pull requests that touch the `Dockerfile` | Builds the image for `linux/amd64` with empty font directories; pushes nothing. |
| `sonar.yml` | push to `main`, same-repo pull requests | Runs the shared SonarCloud scan from [`storytold/craft-common-actions`](https://github.com/storytold/craft-common-actions). |

Required secrets: `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN` (for pulling Docker Hardened base images from `dhi.io` and pushing to Docker Hub), `SONAR_TOKEN` (or org-wide `SONAR_CLOUD_PAT`), plus the built-in `GITHUB_TOKEN` for GHCR.

## Not yet implemented

- Rendering preview images (raster or SVG) of a family.
- Publishing a generation as a versioned artifact: every runtime builds it with
  `sync` instead.
- Dropping the raw font sets from the image now that the server reads the
  generation instead; they are only dead weight at runtime.
