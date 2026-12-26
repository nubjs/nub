//! The npm packages people download most, to tell a mistyped name by.

use std::sync::OnceLock;

/// Written by `build.rs`. Empty when the build had no list.
static NAMES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/popular-names.bin"));

/// The 100,000 npm packages with the most downloads, one name per line and the
/// most downloaded first. `None` in a build that had no list to embed.
pub fn popular_package_names() -> Option<&'static str> {
    static DECODED: OnceLock<Option<String>> = OnceLock::new();
    DECODED
        .get_or_init(|| {
            if NAMES.is_empty() {
                return None;
            }
            String::from_utf8(zstd::stream::decode_all(NAMES).ok()?).ok()
        })
        .as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embedded_list_is_read_back_whole() {
        assert_eq!(
            popular_package_names().map(|names| names.lines().filter(|n| !n.is_empty()).count()),
            (!NAMES.is_empty()).then_some(100_000)
        );
    }
}
