//! The library that Node's Linux builds link since 25.0.0. Base images don't have it.

use nub_core::compile::Manifest;
use nub_core::node::startup;

pub const NAME: &str = "libatomic.so.1";
/// Built from `libatomic.c`, and empty in a launcher for another system.
const LIBRARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libatomic.so.1"));

/// The library to put beside the program's Node, which looks for it there first. So it may
/// only be there where the machine has none: this one has no more than Node needs, and a
/// native addon can need more.
pub fn for_node(m: &Manifest) -> Option<&'static [u8]> {
    (m.node_brings_libatomic && !startup::system_has_libatomic()).then_some(LIBRARY)
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use std::ffi::{CString, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    type CompareExchange =
        unsafe extern "C" fn(usize, *mut u8, *mut u8, *const u8, c_int, c_int) -> bool;

    fn function(name: &str) -> *mut c_void {
        // Each test in its thread loads a file of its own.
        let test = std::thread::current().id();
        let file =
            std::env::temp_dir().join(format!("nub-libatomic-{}-{test:?}", std::process::id()));
        std::fs::write(&file, LIBRARY).unwrap();
        let path = CString::new(file.as_os_str().as_bytes()).unwrap();
        let name = CString::new(name).unwrap();
        // SAFETY: both are NUL-terminated, and the library runs no code when it is loaded.
        let found = unsafe {
            let library = libc::dlopen(path.as_ptr(), libc::RTLD_NOW);
            assert!(!library.is_null());
            libc::dlvsym(library, name.as_ptr(), c"LIBATOMIC_1.0".as_ptr())
        };
        std::fs::remove_file(file).unwrap();
        found
    }

    #[test]
    fn it_has_the_functions_the_build_counts_on() {
        for name in nub_core::compile::LIBATOMIC_FUNCTIONS {
            assert!(!function(name).is_null(), "{name}");
        }
        assert!(function("__atomic_load").is_null(), "and no other");
    }

    /// Eight threads count up in one object of each size, with an instruction or without.
    #[test]
    fn it_exchanges_objects_of_any_size_at_any_address() {
        // SAFETY: that is the function's type.
        let exchange: CompareExchange =
            unsafe { std::mem::transmute(function("__atomic_compare_exchange")) };
        const ORDER: c_int = 5;
        const EACH: u16 = 2_000;
        for (size, at) in [(2, 0), (4, 0), (8, 0), (8, 3), (16, 0), (24, 1)] {
            let mut shared = [u128::MAX; 4];
            let object = shared.as_mut_ptr().cast::<u8>().wrapping_add(at) as usize;
            // SAFETY: at most 25 of the 64 bytes. The threads reach them only by the function.
            unsafe { std::ptr::write_bytes(object as *mut u8, 0, size) };
            std::thread::scope(|threads| {
                for _ in 0..8 {
                    threads.spawn(|| {
                        let mut seen = [0u8; 32];
                        for _ in 0..EACH {
                            loop {
                                let mut next = seen;
                                let count = u16::from_le_bytes([seen[0], seen[1]]) + 1;
                                next[..2].copy_from_slice(&count.to_le_bytes());
                                next[2..size].fill(count as u8);
                                // SAFETY: each has `size` bytes.
                                if unsafe {
                                    exchange(
                                        size,
                                        object as *mut u8,
                                        seen.as_mut_ptr(),
                                        next.as_ptr(),
                                        ORDER,
                                        ORDER,
                                    )
                                } {
                                    break;
                                }
                                let count = seen[0];
                                assert!(seen[2..size].iter().all(|byte| *byte == count));
                            }
                        }
                    });
                }
            });
            let bytes: Vec<u8> = shared.iter().flat_map(|part| part.to_le_bytes()).collect();
            let count = 8 * EACH;
            assert_eq!(
                bytes[at..at + 2],
                count.to_le_bytes(),
                "size {size} at {at}"
            );
            assert!(
                bytes[at + 2..at + size]
                    .iter()
                    .all(|byte| *byte == count as u8)
            );
            assert_ne!(bytes[at + size], 0, "nothing behind it");
        }
    }
}
