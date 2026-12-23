//! The one way Nub reads a `package.json`: a project's own, a workspace member's, or
//! a package's.
//!
//! Windows PowerShell 5.1 and some Windows editors start the file with a UTF-8 byte
//! order mark. `serde_json` refuses it, and where a reader takes a failed parse for a
//! missing field, the file reads as declaring nothing. npm, pnpm, Yarn, Bun and Node
//! all read past the mark, and those that rewrite the file write it back without one.
//!
//! So no other code opens the file and parses it by itself. An edit starts from
//! [`read`], whose text has no mark, and with that drops it, as the others do.
//! `scripts/package-json-readers.test.mts` fails on a reader that goes past this crate.

use std::path::Path;

use serde::de::DeserializeOwned;

/// The text without a leading byte order mark.
pub fn text(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

/// [`text`], for bytes.
pub fn bytes(raw: &[u8]) -> &[u8] {
    raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)
}

/// The file's text, without a leading byte order mark.
pub fn read(path: impl AsRef<Path>) -> std::io::Result<String> {
    let mut raw = std::fs::read_to_string(path)?;
    let mark = raw.len() - text(&raw).len();
    raw.drain(..mark);
    Ok(raw)
}

/// Parses the content of a `package.json`, however it was come by.
pub fn parse<T: DeserializeOwned>(raw: impl AsRef<[u8]>) -> serde_json::Result<T> {
    serde_json::from_slice(bytes(raw.as_ref()))
}

/// Reads and parses the file. A file that is no JSON gives the parser's message, as
/// [`std::io::ErrorKind::InvalidData`] or `UnexpectedEof`.
pub fn load<T: DeserializeOwned>(path: impl AsRef<Path>) -> std::io::Result<T> {
    Ok(parse(std::fs::read(path)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn a_leading_mark_is_no_part_of_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        for raw in [
            "{\n\t\"name\": \"a\"\n}\n",
            "\u{feff}{\n\t\"name\": \"a\"\n}\n",
        ] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(read(&path).unwrap(), "{\n\t\"name\": \"a\"\n}\n");
            assert_eq!(load::<Value>(&path).unwrap(), json!({ "name": "a" }));
            assert_eq!(parse::<Value>(raw).unwrap(), json!({ "name": "a" }));
        }
    }

    #[test]
    fn only_one_mark_at_the_start_is_dropped() {
        assert_eq!(text("{}\u{feff}"), "{}\u{feff}");
        assert_eq!(
            bytes("\u{feff}\u{feff}{}".as_bytes()),
            "\u{feff}{}".as_bytes()
        );
        assert_eq!(text(""), "");
        assert!(parse::<Value>("\u{feff}\u{feff}{}").is_err());
    }

    #[test]
    fn a_file_that_is_no_json_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.json");
        std::fs::write(&path, "{ \"name\": \"a\", }").unwrap();
        let error = load::<Value>(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("trailing comma at line 1"),
            "{error}"
        );
        let missing = load::<Value>(dir.path().join("none")).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }
}
