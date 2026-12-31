//! What a Node for Linux takes from `libatomic.so.1`, and where it looks for that library.
//!
//! nodejs.org's glibc builds link it since 25.0.0. Compilers ship it, base images don't. So
//! the launcher brings a small one ([`FUNCTIONS`]) for a machine that has none, and puts it
//! beside the Node it unpacked. That Node has to look there, and an environment variable
//! can't say so: every program that the app starts would inherit it, and a child with an
//! `env` of its own would go without.

use nub_core::compile::LIBATOMIC_FUNCTIONS as FUNCTIONS;
use serde::{Deserialize, Serialize};

use super::inject::{u16le, u32le, u64le};

const LIBRARY: &[u8] = b"libatomic.so.1";
/// The loader reads it as the folder of the program it starts.
const OWN_FOLDER: &[u8] = b"$ORIGIN\0";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Libatomic {
    /// This Node doesn't link it.
    #[default]
    Unused,
    /// The launcher's own is enough, and this Node looks for it in its own folder.
    Brought,
    /// Only the system's will do.
    Needed,
}

pub fn is_linked_by(file: &[u8]) -> bool {
    Image::read(file).is_some_and(|image| image.links_libatomic())
}

/// Lets `node` find the launcher's library, if a launcher may start it and that library has
/// every function `node` takes from it. Anything else leaves `node` as it is.
pub fn prepare(node: &mut [u8], may_unpack: bool) -> Libatomic {
    let Some(image) = Image::read(node).filter(Image::links_libatomic) else {
        return Libatomic::Unused;
    };
    let has_all = image.functions().is_some_and(|names| {
        names
            .iter()
            .all(|name| FUNCTIONS.iter().any(|own| own.as_bytes() == *name))
    });
    let Some(changes) = image.search_own_folder().filter(|_| may_unpack && has_all) else {
        return Libatomic::Needed;
    };
    for (at, bytes) in changes {
        node[at..at + bytes.len()].copy_from_slice(&bytes);
    }
    Libatomic::Brought
}

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const DT_NULL: usize = 0;
const DT_NEEDED: usize = 1;
const DT_STRTAB: usize = 5;
const DT_SYMTAB: usize = 6;
const DT_RPATH: usize = 15;
const DT_RUNPATH: usize = 29;
const DT_GNU_HASH: usize = 0x6fff_fef5;

/// An ELF program, read the way the system's loader reads it.
struct Image<'a> {
    bytes: &'a [u8],
    segments: Vec<Segment>,
    /// The tag and the value of each entry of the dynamic section, up to the one that ends it.
    dynamic: Vec<(usize, usize)>,
    /// Where these entries are, and where the room for them ends.
    dynamic_at: (usize, usize),
}

/// A part of the file that is loaded.
struct Segment {
    /// Where its program header is.
    header: usize,
    offset: usize,
    address: usize,
    file_size: usize,
    memory_size: usize,
    alignment: usize,
}

impl<'a> Image<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        // 64-bit and little-endian, as every Linux that Node supports on x64 and arm64.
        if !bytes.starts_with(b"\x7fELF\x02\x01") {
            return None;
        }
        let headers = word(bytes, 32)?;
        let count = usize::from(u16le(bytes, 56)?);
        let mut segments = Vec::new();
        let mut dynamic_at = None;
        for header in (0..count).map(|index| headers + index * 56) {
            let (offset, file_size) = (word(bytes, header + 8)?, word(bytes, header + 32)?);
            match u32le(bytes, header)? {
                PT_LOAD => segments.push(Segment {
                    header,
                    offset,
                    address: word(bytes, header + 16)?,
                    file_size,
                    memory_size: word(bytes, header + 40)?,
                    alignment: word(bytes, header + 48)?.max(1),
                }),
                PT_DYNAMIC => dynamic_at = Some((offset, offset + file_size)),
                _ => {}
            }
        }
        let dynamic_at = dynamic_at?;
        let mut dynamic = Vec::new();
        for at in (dynamic_at.0..dynamic_at.1).step_by(16) {
            match word(bytes, at)? {
                DT_NULL => break,
                tag => dynamic.push((tag, word(bytes, at + 8)?)),
            }
        }
        Some(Self {
            bytes,
            segments,
            dynamic,
            dynamic_at,
        })
    }

    fn value(&self, tag: usize) -> Option<usize> {
        let (_, value) = self.dynamic.iter().find(|(found, _)| *found == tag)?;
        Some(*value)
    }

    /// Where in the file the table is whose address is under `tag`.
    fn table(&self, tag: usize) -> Option<usize> {
        let address = self.value(tag)?;
        let segment = self.segments.iter().find(|segment| {
            (segment.address..segment.address + segment.file_size).contains(&address)
        })?;
        Some(address - segment.address + segment.offset)
    }

    fn name(&self, at: usize) -> Option<&'a [u8]> {
        let name = self.bytes.get(self.table(DT_STRTAB)? + at..)?;
        name.split(|byte| *byte == 0).next()
    }

    fn links_libatomic(&self) -> bool {
        self.dynamic
            .iter()
            .any(|(tag, value)| *tag == DT_NEEDED && self.name(*value) == Some(LIBRARY))
    }

    /// The functions it takes from the library, which are the only ones with such names.
    fn functions(&self) -> Option<Vec<&'a [u8]>> {
        let symbols = self.table(DT_SYMTAB)?;
        // The hash table begins with the first symbol that the program has itself.
        let first_own = u32le(self.bytes, self.table(DT_GNU_HASH)? + 4)? as usize;
        let mut names = Vec::new();
        for index in 1..first_own {
            let name = self.name(u32le(self.bytes, symbols + 24 * index)? as usize)?;
            if name.starts_with(b"__atomic_") || name.starts_with(b"atomic_") {
                names.push(name);
            }
        }
        // It links the library for something. None found means that this misread the file.
        (!names.is_empty()).then_some(names)
    }

    /// What to write where, so that the loader also looks for libraries in the program's own
    /// folder. The file keeps its length: the entry goes into the room that linkers leave in
    /// the dynamic section, and its text behind a segment that ends within a page.
    fn search_own_folder(&self) -> Option<Vec<(usize, Vec<u8>)>> {
        if self.value(DT_RUNPATH).or(self.value(DT_RPATH)).is_some() {
            return None;
        }
        let is_free = |from: usize, length: usize| {
            let found = self.bytes.get(from..from + length);
            found.is_some_and(|found| found.iter().all(|byte| *byte == 0))
        };
        let entry = self.dynamic_at.0 + 16 * self.dynamic.len();
        if entry + 32 > self.dynamic_at.1 || !is_free(entry, 32) {
            return None;
        }
        let length = OWN_FOLDER.len();
        let names = self.value(DT_STRTAB)?;
        let segment = self.segments.windows(2).find_map(|pair| {
            let (segment, next) = (&pair[0], &pair[1]);
            let end = segment.address + segment.file_size;
            let next_page = next.address / next.alignment * next.alignment;
            let fits = segment.memory_size == segment.file_size
                && segment.offset + segment.file_size + length <= next.offset
                && end + length <= next_page
                && end >= names
                && is_free(segment.offset + segment.file_size, length);
            fits.then_some(segment)
        })?;
        let new_size = number(segment.file_size + length);
        let text_at = segment.address + segment.file_size - names;
        Some(vec![
            (segment.offset + segment.file_size, OWN_FOLDER.to_vec()),
            (segment.header + 32, new_size.clone()),
            (segment.header + 40, new_size),
            (entry, [number(DT_RUNPATH), number(text_at)].concat()),
        ])
    }
}

/// None for what no real file has, so that a damaged one can't make a sum overflow.
fn word(bytes: &[u8], at: usize) -> Option<usize> {
    let value = usize::try_from(u64le(bytes, at)?).ok()?;
    (value < 1 << 48).then_some(value)
}

fn number(value: usize) -> Vec<u8> {
    (value as u64).to_le_bytes().to_vec()
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_program_links_nothing() {
        let mut file = b"\x7fELF\x02\x01".to_vec();
        file.resize(4096, 0xff);
        assert!(!is_linked_by(&file));
    }

    /// On a machine whose own Node links the library, so with Node 25 or later.
    #[test]
    fn a_node_that_takes_one_function_finds_the_librarys_folder() {
        let node = super::super::which_first(&["node"]).unwrap();
        let version = |node: &std::path::Path| {
            let output = std::process::Command::new(node).arg("--version").output();
            String::from_utf8(output.unwrap().stdout).unwrap()
        };
        let original = std::fs::read(std::fs::canonicalize(&node).unwrap()).unwrap();
        let mut bytes = original.clone();
        let found = prepare(&mut bytes, true);
        if found == Libatomic::Unused {
            assert!(bytes == original);
            return;
        }
        assert_eq!(found, Libatomic::Brought);
        let image = Image::read(&bytes).unwrap();
        assert_eq!(
            image.name(image.value(DT_RUNPATH).unwrap()),
            Some(&OWN_FOLDER[..7])
        );
        assert_eq!(bytes.len(), original.len());
        let dir = tempfile::tempdir().unwrap();
        let (written, changed) = (dir.path().join("written"), dir.path().join("node"));
        std::fs::write(&written, &bytes).unwrap();
        std::fs::set_permissions(
            &written,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        nub_core::test_support::copy_executable(&written, &changed);
        assert_eq!(version(&changed), version(&node));

        assert!(is_linked_by(&original));
        // One that no launcher starts stays as it is, and one that takes another function.
        let mut other = original.clone();
        let name = FUNCTIONS[0].as_bytes();
        for at in memchr::memmem::find_iter(&original, name) {
            other[at + name.len() - 1] = b'X';
        }
        for (node, may_unpack) in [(original, false), (other, true)] {
            let mut after = node.clone();
            assert_eq!(prepare(&mut after, may_unpack), Libatomic::Needed);
            assert!(after == node);
        }
    }
}
