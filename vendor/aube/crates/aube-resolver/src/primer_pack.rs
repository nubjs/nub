//! How a [`Seed`] is stored in the binary. `build.rs` packs with this file
//! and `primer.rs` unpacks with it, so the two cannot drift.
//!
//! An SHA-512 per version is most of a seed and does not compress, so
//! everything around it is laid out to compress to very little:
//!
//! - A package's versions are stored field by field, not version by version.
//!   A field rarely changes from one version to the next, so its values are
//!   runs: a length and one text. A map is one such column per key.
//! - A package's own version inside a text is a placeholder. The packages of
//!   one repository depend on each other at the version they share, and those
//!   ranges become one run.
//! - What is random stays out of the compressed frame ([`Packed::fixed`]):
//!   the digests, and the low bits of the publish times.
//! - One zstd dictionary, trained on the packed seeds, serves every frame.
//!   Most frames hold a few hundred bytes, too few to compress alone.
//!
//! Texts end in a NUL and [`OWN_VERSION`] and [`EMPTY`] have a meaning of
//! their own, so a seed whose texts contain those bytes, or whose publish
//! times are not in the registry's format and order, does not come back as it
//! was. `build.rs` unpacks every seed it packs and leaves such a package out.

use super::primer_schema::{
    PrimerBundledDependencies, PrimerDist, PrimerIntegrity, PrimerPackument, PrimerPeerDepMeta,
    PrimerVersion, PrimerVersionMetadata, Seed,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Stands for the version a text belongs to.
const OWN_VERSION: &str = "\u{1}";
/// An empty text, where an absent one is stored as no bytes.
const EMPTY: &str = "\u{2}";
/// Bytes of a publish time stored outside the frame: under five hours, below
/// which the time between two versions is noise.
const TIME_LOW_LEN: usize = 3;
/// Every frame starts with these, so they are stored nowhere.
const FRAME_MAGIC: [u8; 4] = zstd::zstd_safe::MAGICNUMBER.to_le_bytes();
/// Names in the index between two that are stored whole.
const NAMES_PER_BLOCK: usize = 16;

pub(super) struct Packed {
    /// Compressed with the shared dictionary.
    pub(super) body: Vec<u8>,
    /// Stored as it is: a digest for each version that has one, then the low
    /// bytes of each publish time.
    pub(super) fixed: Vec<u8>,
}

/// The fields of [`PrimerVersionMetadata`] that are stored as columns, in
/// stored order. `pack` and `unpack` both read this list, and `pack` does not
/// compile when a field is missing from it.
macro_rules! metadata_columns {
    ($with:ident) => {
        $with!(
            dependencies,
            peer_dependencies,
            peer_dependencies_meta,
            optional_dependencies,
            bundled_dependencies,
            os,
            cpu,
            libc,
            engines,
            license,
            funding_url,
            bin,
            has_install_script,
            deprecated,
            trusted_publisher
        )
    };
}

pub(super) fn pack(seed: &Seed) -> Packed {
    let Seed {
        sparse,
        dropped_tops,
        packument,
    } = seed;
    let PrimerPackument {
        name: _,
        modified,
        dist_tags,
        versions,
    } = packument;
    let own: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
    let mut body = Vec::new();
    let mut fixed = Vec::new();

    put_number(&mut body, u64::from(*sparse));
    put_text(&mut body, modified.as_deref().unwrap_or_default());
    put_versions(&mut body, &own);
    let dropped_tops: Vec<&str> = dropped_tops.iter().map(String::as_str).collect();
    put_versions(&mut body, &dropped_tops);
    put_number(&mut body, dist_tags.len() as u64);
    for (tag, version) in dist_tags {
        put_text(&mut body, tag);
        // Counted from the newest, where most tags point; 0 is a version
        // that is not here.
        let from_newest = own.iter().rev().position(|v| v == version);
        put_number(&mut body, from_newest.map_or(0, |i| i as u64 + 1));
    }

    macro_rules! put_columns {
        ($($field:ident),*) => {
            let PrimerVersionMetadata { $($field: _,)* dist: _ } = PrimerVersionMetadata::default();
            $(Column::put(&mut body, &own, versions.iter().map(|v| &v.metadata.$field).collect());)*
        };
    }
    metadata_columns!(put_columns);

    let dist: Vec<Option<&PrimerDist>> =
        versions.iter().map(|v| v.metadata.dist.as_ref()).collect();
    put_cells(&mut body, &own, |i| {
        dist[i].and_then(|d| d.tarball.as_deref())
    });
    put_cells(&mut body, &own, |i| {
        dist[i].is_some_and(|d| d.provenance).then_some("")
    });
    // No text is the common case, a digest among the fixed bytes.
    put_cells(&mut body, &own, |i| match dist[i].map(|d| &d.integrity) {
        Some(Some(PrimerIntegrity::Sha512(digest))) => {
            fixed.extend_from_slice(digest);
            None
        }
        Some(Some(PrimerIntegrity::Other(sri))) => Some(sri),
        Some(None) => Some("-"),
        None => Some(""),
    });

    let mut previous = 0;
    for version in versions {
        let time = version.published_at.as_deref().and_then(time_to_number);
        let since = time.unwrap_or(previous).saturating_sub(previous);
        previous += since;
        let (high, low) = (since >> (8 * TIME_LOW_LEN), since.to_le_bytes());
        put_number(&mut body, time.map_or(0, |_| high + 1));
        fixed.extend_from_slice(&low[..TIME_LOW_LEN]);
    }
    Packed { body, fixed }
}

pub(super) fn unpack(name: &str, body: &[u8], fixed: &[u8]) -> Option<Seed> {
    let input = &mut Input(body);
    let sparse = input.number()? != 0;
    let modified = Some(input.text()?).filter(|m| !m.is_empty());
    let own = input.versions()?;
    let dropped_tops = input.versions()?;
    let mut dist_tags = BTreeMap::new();
    for _ in 0..input.number()? {
        let tag = input.text()?;
        let version = own.len().checked_sub(input.count()?)?;
        dist_tags.insert(tag.to_owned(), own.get(version)?.clone());
    }

    let mut metadata = vec![PrimerVersionMetadata::default(); own.len()];
    macro_rules! take_columns {
        ($($field:ident),*) => {
            $(Column::take(input, &own, metadata.iter_mut().map(|m| &mut m.$field).collect())?;)*
        };
    }
    metadata_columns!(take_columns);

    let mut tarballs = vec![None; own.len()];
    input.cells(&own, |i, text| tarballs[i] = text.map(Cow::into_owned))?;
    let mut provenance = vec![false; own.len()];
    input.cells(&own, |i, text| provenance[i] = text.is_some())?;
    let mut integrity = vec![None; own.len()];
    input.cells(&own, |i, text| integrity[i] = text.map(Cow::into_owned))?;
    let low_bytes = fixed.len().checked_sub(own.len() * TIME_LOW_LEN)?;
    let (digests, low_bytes) = fixed.split_at(low_bytes);
    let mut digests = digests.as_chunks().0.iter();

    let mut time = 0;
    let mut versions = Vec::with_capacity(own.len());
    let columns = metadata.into_iter().zip(tarballs).zip(provenance);
    for (i, ((mut metadata, tarball), provenance)) in columns.enumerate() {
        metadata.dist = match integrity[i].take().as_deref() {
            Some("") => None,
            stated => Some(PrimerDist {
                tarball,
                integrity: match stated {
                    None => Some(PrimerIntegrity::Sha512(*digests.next()?)),
                    Some("-") => None,
                    Some(sri) => Some(PrimerIntegrity::Other(sri.to_owned())),
                },
                provenance,
            }),
        };
        let mut published_at = None;
        if let Some(high) = input.number()?.checked_sub(1) {
            let mut since = [0; 8];
            let low = low_bytes.get(i * TIME_LOW_LEN..)?.get(..TIME_LOW_LEN)?;
            since[..TIME_LOW_LEN].copy_from_slice(low);
            time += (high << (8 * TIME_LOW_LEN)) + u64::from_le_bytes(since);
            published_at = Some(number_to_time(time));
        }
        versions.push(PrimerVersion {
            version: own[i].clone(),
            published_at,
            metadata,
        });
    }
    Some(Seed {
        sparse,
        dropped_tops,
        packument: PrimerPackument {
            name: name.to_owned(),
            modified: modified.map(str::to_owned),
            dist_tags,
            versions,
        },
    })
}

/// One field of every version. `own` holds the versions themselves.
trait Column: Sized {
    fn put(out: &mut Vec<u8>, own: &[&str], values: Vec<&Self>);
    fn take(input: &mut Input<'_>, own: &[String], values: Vec<&mut Self>) -> Option<()>;
}

/// A value stored as one text, or as none when it is absent.
trait Cell: Sized {
    fn to_text(&self) -> Option<Cow<'_, str>>;
    fn from_text(text: Cow<'_, str>) -> Self;
}

impl<T: Cell> Column for T {
    fn put(out: &mut Vec<u8>, own: &[&str], values: Vec<&Self>) {
        let texts: Vec<_> = values.into_iter().map(Cell::to_text).collect();
        put_cells(out, own, |i| texts[i].as_deref());
    }

    fn take(input: &mut Input<'_>, own: &[String], mut values: Vec<&mut Self>) -> Option<()> {
        input.cells(own, |i, text| {
            if let Some(text) = text {
                *values[i] = T::from_text(text);
            }
        })
    }
}

impl<V: Cell> Column for BTreeMap<String, V> {
    fn put(out: &mut Vec<u8>, own: &[&str], values: Vec<&Self>) {
        let keys: BTreeSet<&String> = values.iter().flat_map(|map| map.keys()).collect();
        put_number(out, keys.len() as u64);
        for key in &keys {
            put_text(out, key);
        }
        for key in keys {
            let texts: Vec<_> = values
                .iter()
                .map(|map| map.get(key).and_then(Cell::to_text))
                .collect();
            put_cells(out, own, |i| texts[i].as_deref());
        }
    }

    fn take(input: &mut Input<'_>, own: &[String], mut values: Vec<&mut Self>) -> Option<()> {
        let mut keys = Vec::new();
        for _ in 0..input.number()? {
            keys.push(input.text()?);
        }
        for key in keys {
            input.cells(own, |i, text| {
                if let Some(text) = text {
                    values[i].insert(key.to_owned(), V::from_text(text));
                }
            })?;
        }
        Some(())
    }
}

impl Cell for String {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        Some(self.into())
    }
    fn from_text(text: Cow<'_, str>) -> Self {
        text.into_owned()
    }
}

impl Cell for Option<String> {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        self.as_deref().map(Cow::from)
    }
    fn from_text(text: Cow<'_, str>) -> Self {
        Some(text.into_owned())
    }
}

impl Cell for bool {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        self.then_some("".into())
    }
    fn from_text(_: Cow<'_, str>) -> Self {
        true
    }
}

impl Cell for Vec<String> {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        (!self.is_empty()).then(|| self.join("\n").into())
    }
    fn from_text(text: Cow<'_, str>) -> Self {
        text.split('\n').map(str::to_owned).collect()
    }
}

impl Cell for PrimerPeerDepMeta {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        Some(if self.optional { "" } else { "required" }.into())
    }
    fn from_text(text: Cow<'_, str>) -> Self {
        Self {
            optional: text.is_empty(),
        }
    }
}

impl Cell for Option<PrimerBundledDependencies> {
    fn to_text(&self) -> Option<Cow<'_, str>> {
        self.as_ref().map(|bundled| match bundled {
            PrimerBundledDependencies::List(names) => names.join("\n").into(),
            PrimerBundledDependencies::All(all) => if *all { "true" } else { "false" }.into(),
        })
    }
    fn from_text(text: Cow<'_, str>) -> Self {
        Some(match &*text {
            "true" => PrimerBundledDependencies::All(true),
            "false" => PrimerBundledDependencies::All(false),
            "" => PrimerBundledDependencies::List(Vec::new()),
            names => {
                PrimerBundledDependencies::List(names.split('\n').map(str::to_owned).collect())
            }
        })
    }
}

/// 7 bits a byte, lowest first.
fn put_number(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.push(0);
}

/// One text per version, as runs: how many, the length of each but the last,
/// then the text of each. A column without any text is a single 0.
fn put_cells<'a>(out: &mut Vec<u8>, own: &[&str], mut text: impl FnMut(usize) -> Option<&'a str>) {
    let mut runs: Vec<(u64, String)> = Vec::new();
    for (i, own) in own.iter().enumerate() {
        let text = match text(i) {
            None => String::new(),
            Some("") => EMPTY.to_owned(),
            Some(text) => text.replace(own, OWN_VERSION),
        };
        match runs.last_mut() {
            Some((length, last)) if *last == text => *length += 1,
            _ => runs.push((1, text)),
        }
    }
    if let [(_, text)] = &runs[..]
        && text.is_empty()
    {
        runs.clear();
    }
    put_number(out, runs.len() as u64);
    for (length, _) in runs.iter().rev().skip(1).rev() {
        put_number(out, *length);
    }
    for (_, text) in &runs {
        put_text(out, text);
    }
}

/// Each version against the one before: the first of `major`, `minor` and
/// `patch` that differs and by how much, then the numbers after it. The three
/// kinds of data (numbers, differences, prerelease and build texts) are kept
/// apart, which compresses better than taking turns.
fn put_versions(out: &mut Vec<u8>, versions: &[&str]) {
    put_number(out, versions.len() as u64);
    let mut previous = [0; 3];
    let (mut differences, mut numbers, mut texts) = (Vec::new(), Vec::new(), Vec::new());
    for version in versions {
        let (core, rest) = split_version(version).unwrap_or_default();
        let at = (0..2).find(|&i| core[i] != previous[i]).unwrap_or(2);
        let difference = core[at].wrapping_sub(previous[at]) as i64;
        let zigzag = ((difference << 1) ^ (difference >> 63)) as u64;
        put_number(
            &mut differences,
            zigzag << 3 | (at as u64) << 1 | u64::from(!rest.is_empty()),
        );
        for number in &core[at + 1..] {
            put_number(&mut numbers, *number);
        }
        if !rest.is_empty() {
            put_text(&mut texts, rest);
        }
        previous = core;
    }
    out.append(&mut differences);
    out.append(&mut numbers);
    out.append(&mut texts);
}

/// `1.2.3-beta.4` as `[1, 2, 3]` and `-beta.4`.
fn split_version(version: &str) -> Option<([u64; 3], &str)> {
    let mut parts = version.splitn(3, '.');
    let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next()?);
    let end = patch
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(patch.len());
    let (patch, rest) = patch.split_at(end);
    Some((
        [
            major.parse().ok()?,
            minor.parse().ok()?,
            patch.parse().ok()?,
        ],
        rest,
    ))
}

/// The year the registry started, so that a first publish time is small.
const FIRST_YEAR: u64 = 2009;
/// How many values the parts of a time after the year have, and the first.
const TIME_PARTS: [(u64, u64); 6] = [(12, 1), (31, 1), (24, 0), (60, 0), (60, 0), (1001, 0)];
/// A few of the oldest times have no milliseconds.
const NO_MILLISECONDS: u64 = 1000;

/// `2024-12-06T12:32:46.280Z`, the format the registry writes, as a number
/// that grows with the time and has a value for every such text. Not an
/// epoch: every month has 31 days here, which needs no calendar.
fn time_to_number(time: &str) -> Option<u64> {
    let mut parts = time
        .strip_suffix('Z')?
        .split(['-', 'T', ':', '.'])
        .map(|part| part.parse::<u64>().ok());
    let mut number = parts.next()??.checked_sub(FIRST_YEAR)?;
    for (values, first) in TIME_PARTS {
        let part = parts.next().unwrap_or(Some(NO_MILLISECONDS))?;
        number = number.checked_mul(values)? + part.checked_sub(first)?;
    }
    Some(number)
}

fn number_to_time(mut number: u64) -> String {
    let mut parts = [0; 6];
    for (part, (values, first)) in parts.iter_mut().zip(TIME_PARTS).rev() {
        *part = number % values + first;
        number /= values;
    }
    let year = number + FIRST_YEAR;
    let [month, day, hour, minute, second, milli] = parts;
    let to_second = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    match milli {
        NO_MILLISECONDS => to_second + "Z",
        _ => format!("{to_second}.{milli:03}Z"),
    }
}

/// What is left to read. `None` from any of these means the bytes are not
/// what `pack` wrote.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn number(&mut self) -> Option<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = self.0.split_first()?;
            self.0 = rest;
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(number);
            }
        }
        None
    }

    fn count(&mut self) -> Option<usize> {
        self.number()?.try_into().ok()
    }

    fn text(&mut self) -> Option<&'a str> {
        let end = self.0.iter().position(|byte| *byte == 0)?;
        let (text, rest) = self.0.split_at(end);
        self.0 = &rest[1..];
        std::str::from_utf8(text).ok()
    }

    /// Reads what `put_cells` wrote and calls `cell` with every version.
    fn cells(
        &mut self,
        own: &[String],
        mut cell: impl FnMut(usize, Option<Cow<'a, str>>),
    ) -> Option<()> {
        let runs = self.count()?;
        if runs == 0 {
            return Some(());
        }
        let mut ends = Vec::with_capacity(runs.min(own.len()));
        let mut end = 0;
        for _ in 1..runs {
            end += self.count()?;
            ends.push(end);
        }
        ends.push(own.len());
        let mut start = 0;
        for end in ends {
            let text = self.text()?;
            for (i, own) in own.iter().enumerate().take(end).skip(start) {
                cell(
                    i,
                    match text {
                        "" => None,
                        EMPTY => Some("".into()),
                        text if text.contains(OWN_VERSION) => {
                            Some(text.replace(OWN_VERSION, own).into())
                        }
                        text => Some(text.into()),
                    },
                );
            }
            start = end;
        }
        Some(())
    }

    fn versions(&mut self) -> Option<Vec<String>> {
        let mut differences = Vec::new();
        for _ in 0..self.number()? {
            differences.push(self.number()?);
        }
        let mut core = [0u64; 3];
        let mut versions = Vec::with_capacity(differences.len());
        for difference in &differences {
            let at = (difference >> 1 & 3) as usize;
            let zigzag = difference >> 3;
            let number = core.get_mut(at)?;
            *number = number.wrapping_add((zigzag >> 1) ^ (zigzag & 1).wrapping_neg());
            for number in &mut core[at + 1..] {
                *number = self.number()?;
            }
            versions.push(format!("{}.{}.{}", core[0], core[1], core[2]));
        }
        for (version, difference) in versions.iter_mut().zip(differences) {
            if difference & 1 == 1 {
                version.push_str(self.text()?);
            }
        }
        Some(versions)
    }
}

/// A package in the blob: the length of its frame, the frame without its
/// magic number, the fixed bytes.
pub(super) fn put_entry(
    blob: &mut Vec<u8>,
    packed: &Packed,
    compressor: &mut zstd::bulk::Compressor<'_>,
) -> std::io::Result<()> {
    let frame = compressor.compress(&packed.body)?;
    let frame = frame
        .strip_prefix(&FRAME_MAGIC)
        .expect("zstd frames start with the magic number");
    put_number(blob, frame.len() as u64);
    blob.extend_from_slice(frame);
    blob.extend_from_slice(&packed.fixed);
    Ok(())
}

pub(super) fn unpack_entry(
    name: &str,
    entry: &[u8],
    decompressor: &mut zstd::bulk::Decompressor<'_>,
) -> Option<Seed> {
    let mut input = Input(entry);
    let length = input.count()?;
    let (frame, fixed) = input.0.split_at_checked(length)?;
    let frame = [&FRAME_MAGIC[..], frame].concat();
    let length = zstd::zstd_safe::get_frame_content_size(&frame).ok()??;
    let body = decompressor
        .decompress(&frame, length.try_into().ok()?)
        .ok()?;
    unpack(name, &body, fixed)
}

/// The names in the primer, sorted, each without the start it shares with the
/// one before, and the length of its entry in the blob. The first of every
/// block is whole, so a lookup searches the blocks and then reads one.
#[derive(Default)]
pub(super) struct NameIndex {
    pub(super) names: Vec<u8>,
    /// Where each block starts in `names` and in the blob.
    pub(super) blocks: Vec<(u32, u32)>,
}

impl NameIndex {
    pub(super) fn new<'a>(entries: impl IntoIterator<Item = (&'a str, usize)>) -> Self {
        let mut index = Self::default();
        let mut previous = "";
        let mut offset = 0;
        for (i, (name, length)) in entries.into_iter().enumerate() {
            if i % NAMES_PER_BLOCK == 0 {
                let start = index.names.len().try_into().expect("names under 4 GiB");
                index.blocks.push((start, offset));
                previous = "";
            }
            let shared = name
                .bytes()
                .zip(previous.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            put_number(&mut index.names, shared as u64);
            index.names.extend_from_slice(&name.as_bytes()[shared..]);
            index.names.push(0);
            put_number(&mut index.names, length as u64);
            offset += u32::try_from(length).expect("a blob under 4 GiB");
            previous = name;
        }
        index
    }
}

/// Calls `visit` with the names of the block that starts at `start` and where
/// their entries are, until it returns `false` or the block ends.
fn read_block(
    names: &[u8],
    (start, mut offset): (u32, u32),
    mut visit: impl FnMut(&[u8], Range<usize>) -> bool,
) -> Option<()> {
    let mut input = Input(names.get(start as usize..)?);
    let mut name = Vec::new();
    for _ in 0..NAMES_PER_BLOCK {
        if input.0.is_empty() {
            break;
        }
        name.truncate(input.count()?);
        // Not `text`: the shared start can end inside a character.
        let end = input.0.iter().position(|byte| *byte == 0)?;
        name.extend_from_slice(&input.0[..end]);
        input.0 = &input.0[end + 1..];
        let length = u32::try_from(input.number()?).ok()?;
        let entry = offset as usize..(offset + length) as usize;
        if !visit(&name, entry) {
            break;
        }
        offset += length;
    }
    Some(())
}

pub(super) fn find(names: &[u8], blocks: &[(u32, u32)], name: &str) -> Option<Range<usize>> {
    let name = name.as_bytes();
    let after = blocks.partition_point(|(start, _)| {
        // A block starts with a 0, nothing shared, and then the whole name.
        let first = names.get(*start as usize + 1..).unwrap_or_default();
        first.split(|byte| *byte == 0).next().unwrap_or_default() <= name
    });
    let block = *blocks.get(after.checked_sub(1)?)?;
    let mut found = None;
    read_block(names, block, |other, entry| {
        if other == name {
            found = Some(entry);
        }
        other < name
    })?;
    found
}

#[cfg(test)]
pub(super) fn all_names(names: &[u8], blocks: &[(u32, u32)]) -> Vec<String> {
    let mut all = Vec::new();
    for block in blocks {
        read_block(names, *block, |name, _| {
            all.push(String::from_utf8(name.to_vec()).expect("a name is UTF-8"));
            true
        });
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(json: serde_json::Value) -> Seed {
        serde_json::from_value(json).unwrap()
    }

    fn round_trip(seed: &Seed) -> Option<Seed> {
        let packed = pack(seed);
        let dictionary = zstd::dict::DecoderDictionary::copy(b"");
        let mut compressor = zstd::bulk::Compressor::new(1).unwrap();
        let mut decompressor =
            zstd::bulk::Decompressor::with_prepared_dictionary(&dictionary).unwrap();
        let mut entry = Vec::new();
        put_entry(&mut entry, &packed, &mut compressor).unwrap();
        unpack_entry(&seed.packument.name, &entry, &mut decompressor)
    }

    /// Every field in every shape the generator writes, next to versions that
    /// leave it out, so that a column has gaps.
    fn full() -> serde_json::Value {
        let digest = format!("sha512-{}==", "Ab0/".repeat(21) + "AQ");
        serde_json::json!({ "sp": true, "dr": ["1.1.4", "1.2.0-beta.3", "10.0.1"], "p": {
            "n": "@acme/pkg", "m": "2024-01-01T00:00:00.000Z",
            "d": { "latest": "2.0.0", "next": "3.0.0-rc.1", "old": "0.9.10" },
            "v": [
                { "v": "0.9.10", "t": "2010-12-31T23:59:59Z", "m": { "dt": { "i": "sha1-legacy" } } },
                { "v": "1.0.0", "t": "2011-01-01T00:00:00.000Z", "m": {
                    "d": { "@acme/a": "^1.0.0", "@acme/b": "", "react": ">=17 || ^18" },
                    "p": { "react": "*" }, "pm": { "react": { "optional": true }, "vue": { "optional": false } },
                    "o": { "@acme/a": "1.0.0" }, "b": ["react", "@acme/a"],
                    "os": ["darwin", "!win32"], "cpu": ["x64"], "libc": ["glibc"],
                    "e": { "node": ">=18" }, "l": "MIT", "f": "https://example.com/1.0.0",
                    "bin": { "pkg": "cli.js" }, "h": true, "x": "use 1.0.0\ninstead", "u": true,
                    "dt": { "t": "https://example.com/pkg.tgz", "i": digest, "a": true },
                } },
                { "v": "1.0.1+build.5", "m": { "b": true, "dt": {} } },
                { "v": "2.0.0", "t": "2024-02-29T01:02:03.004Z", "m": {
                    "d": { "@acme/a": "^2.0.0", "@acme/b": "", "react": ">=17 || ^18" }, "b": [],
                    "dt": { "i": digest },
                } },
                { "v": "3.0.0-rc.1", "t": "2026-12-22T00:00:00.000Z", "m": { "b": false, "l": "", "dt": { "i": digest } } },
            ],
        } })
    }

    #[test]
    fn a_seed_comes_back_as_it_went_in() {
        let seed = seed(full());
        assert_eq!(round_trip(&seed), Some(seed));
    }

    #[test]
    fn a_seed_without_versions_comes_back_as_it_went_in() {
        let seed = seed(serde_json::json!({ "p": { "n": "empty" } }));
        assert_eq!(round_trip(&seed), Some(seed));
    }

    /// What this format has no room for has to show, because `build.rs` keeps
    /// a package only when it comes back the same.
    #[test]
    fn a_seed_that_does_not_fit_comes_back_different() {
        for (at, value) in [
            ("/p/v/1/v", "1.0"),
            ("/p/v/1/v", "01.0.0"),
            ("/dr/0", "1.1.x"),
            ("/p/v/1/t", "2010-12-31"),
            ("/p/v/1/t", "2000-01-01T00:00:00.000Z"),
            ("/p/v/3/t", "2010-01-01T00:00:00.000Z"),
            ("/p/v/1/m/x", "a\0b"),
            ("/p/v/1/m/x", OWN_VERSION),
            ("/p/v/1/m/x", EMPTY),
            ("/p/v/1/m/os/0", "a\nb"),
            ("/p/d/latest", "9.9.9"),
        ] {
            let mut json = full();
            *json.pointer_mut(at).unwrap() = value.into();
            let seed = seed(json);
            assert_ne!(round_trip(&seed), Some(seed), "{at} = {value:?}");
        }
    }

    #[test]
    fn bytes_that_are_no_seed_are_none() {
        let Packed { body, fixed } = pack(&seed(full()));
        for end in 0..body.len() {
            assert_eq!(unpack("@acme/pkg", &body[..end], &fixed), None, "{end}");
        }
        assert_eq!(unpack("@acme/pkg", &body, &fixed[1..]), None);
        assert_eq!(unpack("@acme/pkg", &body, &[]), None);
    }

    /// More names than one block holds, two of which share half a character.
    #[test]
    fn a_name_is_found_where_its_entry_is() {
        let mut names: Vec<String> = (0..50).map(|i| format!("@acme/p{i:02}")).collect();
        names.extend([
            "é".into(),
            "è".into(),
            "a".into(),
            "react".into(),
            "react-dom".into(),
        ]);
        names.sort();
        let index = NameIndex::new(names.iter().enumerate().map(|(i, name)| (&name[..], i)));
        assert_eq!(all_names(&index.names, &index.blocks), names);
        let mut start = 0;
        for (length, name) in names.iter().enumerate() {
            let entry = find(&index.names, &index.blocks, name);
            assert_eq!(entry, Some(start..start + length), "{name}");
            start += length;
        }
        for absent in ["", "@acme", "@acme/p0", "@acme/p000", "react-", "zzz", "ê"] {
            assert_eq!(find(&index.names, &index.blocks, absent), None, "{absent}");
        }
        assert_eq!(find(&[], &[], "react"), None);
    }
}
