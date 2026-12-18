//! The mirror's `removed.json`: the sha256 of every file taken down (a licence withdrawn, a
//! takedown). `sync` deletes those blobs and leaves them out of the generation it builds, which
//! carries the list; the server answers `410` for them.

use std::collections::BTreeSet;

/// The file inside a generation directory.
pub const FILE: &str = "removed.json";
pub const DEFAULT_REPO: &str = "storytold/craft-font-mirror";
pub const DEFAULT_REF: &str = "main";
const MAX_BYTES: u64 = 8 << 20;

/// The raw and jsDelivr URLs of `removed.json` in `repo` at `git_ref`.
pub fn urls(repo: &str, git_ref: &str) -> Vec<String> {
    vec![
        format!("https://raw.githubusercontent.com/{repo}/{git_ref}/removed.json"),
        format!("https://cdn.jsdelivr.net/gh/{repo}@{git_ref}/removed.json"),
    ]
}

/// Parses the list: a JSON array of sha256 strings. One entry that is not 64 lowercase hex digits
/// refuses the whole file, since a damaged list should not be half applied.
pub fn parse(bytes: &[u8]) -> Result<BTreeSet<String>, String> {
    let list: Vec<String> = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    for sha in &list {
        if !crate::sync::is_hex(sha, 64) {
            return Err(format!("`{sha}` is not a sha256"));
        }
    }
    Ok(list.into_iter().collect())
}

/// The list and whether it came from the first URL, the authoritative one (the repository's raw
/// file). A later URL is a CDN copy that may be hours old, so the caller must not let it shorten
/// a list.
pub struct Found {
    pub list: BTreeSet<String>,
    pub authoritative: bool,
}

/// What `removed.json` looks like on the mirror, or why it can't be had. `Ok(None)` is a mirror
/// that has no such file (every URL answered 404), which means nothing was taken down yet.
pub fn fetch(fetch: &dyn crate::sync::Fetch, urls: &[String]) -> Result<Option<Found>, String> {
    let mut absent = true;
    let mut last = "no URL to try".to_string();
    for (i, url) in urls.iter().enumerate() {
        match fetch.get(url, MAX_BYTES).and_then(|b| parse(&b)) {
            Ok(list) => {
                return Ok(Some(Found {
                    list,
                    authoritative: i == 0,
                }));
            }
            Err(e) => {
                absent &= e.ends_with("HTTP 404");
                last = format!("{url}: {e}");
            }
        }
    }
    if absent && !urls.is_empty() {
        return Ok(None);
    }
    Err(last)
}

/// The list as the generation stores it: sorted, one array.
pub fn to_json(list: &BTreeSet<String>) -> Vec<u8> {
    serde_json::to_vec(list).unwrap_or_else(|_| b"[]".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_with_one_bad_entry_is_refused_whole() {
        let good = "a".repeat(64);
        let ok = format!("[\"{good}\"]");
        assert_eq!(parse(ok.as_bytes()).unwrap().len(), 1);
        assert!(parse(format!("[\"{good}\", \"ABC\"]").as_bytes()).is_err());
        assert!(parse(b"{}").is_err());
    }
}
