//! Opens a web page in the default browser.

use std::process::Command;

/// Open `url`, which a registry or a package chose.
pub(super) fn open(url: &str) -> std::io::Result<()> {
    if !is_web_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to open {url:?}, which is no plain http(s) address"),
        ));
    }
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        // Not `cmd /c start`: `cmd` parses the address too, and `&` separates commands there.
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command.arg(url).status()?;
    Ok(())
}

/// Whether `url` is an `http(s)` address of the characters RFC 3986 allows in one.
pub(super) fn is_web_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 2048
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.~:/?#[]@!$&'()*+,;=%".contains(c))
}
