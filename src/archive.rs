//! Files unpacked from a release archive (index format 1.3).
//!
//! The archive is untrusted: the caller checks its sha256 first, and this module reads only the
//! members it is asked for, each at most the size the index gives.

use craft_zip::{Archive, Limits};
use std::collections::HashMap;

/// The largest archive the sync downloads. It is read into memory once to unpack, one archive at a
/// time.
pub const MAX_ARCHIVE_BYTES: u64 = 256 << 20;
const MAX_ENTRIES: u64 = 100_000;

/// Reads each of `wanted` (a member's path and the most bytes it may have) from the zip `bytes`
/// and passes `each` its position and bytes, or why it can't be read. `Err` means the archive
/// itself is refused: unreadable, with two entries of one name, or with entries that share their
/// bytes. A member is refused when it is missing, a folder or a link, or has a path reaching
/// outside the archive (such an entry has no name here, so it is missing), or is larger than its
/// limit.
pub fn unpack(
    bytes: &[u8],
    wanted: &[(&str, u64)],
    each: &mut dyn FnMut(usize, Result<Vec<u8>, String>),
) -> Result<(), String> {
    let text = |e: craft_zip::Error| e.to_string();
    let total = wanted
        .iter()
        .fold(0u64, |sum, (_, max)| sum.saturating_add(*max));
    let mut zip = Archive::open(
        bytes,
        Limits {
            max_entries: MAX_ENTRIES,
            max_total_bytes: total,
        },
    )
    .map_err(text)?;
    if zip.has_duplicate_names() || zip.has_overlapping_files().map_err(text)? {
        return Err(
            "the archive has two entries of one name, or entries that share their bytes".into(),
        );
    }
    let mut index = HashMap::new();
    for i in 0..zip.len() {
        if let Some(name) = zip.entry_name(i).map_err(text)? {
            index.insert(name, i);
        }
    }
    for (n, (member, max)) in wanted.iter().enumerate() {
        let got = match index.get(*member) {
            None => Err(format!("the archive has no {member}")),
            Some(&i) => read(&mut zip, i, member, *max),
        };
        each(n, got);
    }
    Ok(())
}

fn read(zip: &mut Archive<'_>, i: usize, member: &str, max: u64) -> Result<Vec<u8>, String> {
    let text = |e: craft_zip::Error| e.to_string();
    if zip.entry_is_symlink(i).map_err(text)? != Some(false)
        || zip.entry_is_dir(i).map_err(text)? != Some(false)
    {
        return Err(format!("{member} in the archive is a link or a folder"));
    }
    zip.read_index(i, max)
        .map_err(text)?
        .ok_or_else(|| format!("the archive has no {member}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: u32 = 0o100_644;
    const LINK: u32 = 0o120_777;

    /// A zip of stored entries, written by hand so a test can name anything: repeated names, paths
    /// out of the archive, links.
    fn zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, mode) in entries {
            let offset = out.len() as u32;
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let fields = |v: &mut Vec<u8>| {
                v.extend(0u16.to_le_bytes()); // flags
                v.extend(0u16.to_le_bytes()); // stored
                v.extend(0u16.to_le_bytes()); // time
                v.extend(0x21u16.to_le_bytes()); // 1980-01-01
                v.extend(crc.sum().to_le_bytes());
                v.extend((data.len() as u32).to_le_bytes());
                v.extend((data.len() as u32).to_le_bytes());
                v.extend((name.len() as u16).to_le_bytes());
            };
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend(20u16.to_le_bytes());
            fields(&mut out);
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());
            out.extend(*data);
            central.extend(0x0201_4b50u32.to_le_bytes());
            central.extend(((3u16 << 8) | 20).to_le_bytes());
            central.extend(20u16.to_le_bytes());
            fields(&mut central);
            central.extend(0u16.to_le_bytes()); // extra
            central.extend(0u16.to_le_bytes()); // comment
            central.extend(0u16.to_le_bytes()); // disk
            central.extend(0u16.to_le_bytes()); // internal attributes
            central.extend((mode << 16).to_le_bytes());
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let at = out.len() as u32;
        out.extend(&central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(at.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    fn read_all(bytes: &[u8], wanted: &[(&str, u64)]) -> Vec<Result<Vec<u8>, String>> {
        let mut out = Vec::new();
        unpack(bytes, wanted, &mut |_, r| out.push(r)).unwrap();
        out
    }

    #[test]
    fn only_wanted_file_members_come_out() {
        let bytes = zip(&[
            ("dir/", b"", 0o040_755),
            ("dir/a.ttf", b"aaaa", FILE),
            ("dir/b.ttf", b"bbbbbb", FILE),
            ("link.ttf", b"dir/a.ttf", LINK),
        ]);
        let got = read_all(
            &bytes,
            &[
                ("dir/b.ttf", 6),
                ("dir/", 6),
                ("dir/missing.ttf", 6),
                ("dir/a.ttf", 3),
                ("link.ttf", 20),
            ],
        );
        assert_eq!(got[0].as_deref(), Ok(&b"bbbbbb"[..]));
        assert!(got[1].is_err(), "a folder");
        assert!(got[2].is_err(), "a missing member");
        assert!(got[3].is_err(), "a member over its limit");
        assert!(got[4].is_err(), "a link");
    }

    #[test]
    fn a_path_outside_the_archive_is_not_a_member() {
        let bytes = zip(&[("../evil.ttf", b"x", FILE), ("/abs.ttf", b"y", FILE)]);
        let got = read_all(&bytes, &[("../evil.ttf", 1), ("/abs.ttf", 1)]);
        assert!(got.iter().all(Result::is_err), "{got:?}");
    }

    #[test]
    fn a_damaged_archive_or_one_with_repeated_names_is_refused() {
        assert!(unpack(b"not a zip", &[("a", 1)], &mut |_, _| {}).is_err());
        let twice = zip(&[("a.ttf", b"1", FILE), ("a.ttf", b"2", FILE)]);
        assert!(unpack(&twice, &[("a.ttf", 1)], &mut |_, _| {}).is_err());
    }
}
