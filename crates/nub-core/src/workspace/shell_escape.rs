//! Shell-argument escaping for appended `nub run` / dlx args, ported faithfully
//! from npm's `@npmcli/promise-spawn` (`lib/escape.js`).
//!
//! npm runs a package script as `sh -c "<body> <arg1> <arg2> …"` (or
//! `cmd /d /s /c …` on Windows), where `<body>` is the unescaped `package.json`
//! script — so the body's own globs / expansions still run — and each appended
//! argument is escaped so it reaches the script as a single literal token. nub
//! used to join the args unquoted, so `nub run s -- 'a b' '$X' 'x;y'` split,
//! expanded, and re-parsed them. Matching npm's escape gives byte-for-byte arg
//! fidelity without quoting the body. This is a compatibility fix, not a
//! security boundary: the args are the user's own argv (see A42).
//!
//! The npm algorithm is stable (identical across the npm in `.repos/node` and
//! npm 11.9.0). Do not "improve" it — divergence is the bug.

use std::ffi::{OsStr, OsString};

/// POSIX `sh -c` single-argument escape. An argument with no shell-special
/// character is returned unchanged (so plain words and `--flags` are untouched);
/// otherwise it is wrapped in single quotes with embedded `'` rendered as
/// `'\''`, then npm's two cosmetic cleanups are applied (they shorten the string
/// without changing how `sh` tokenizes it).
fn sh(input: &str) -> String {
    if input.is_empty() {
        return "''".to_string();
    }

    // No shell-special chars → pass through verbatim. Mirrors npm's
    // /[\t\n\r "#$&'()*;<>?\\`|~]/ test exactly.
    let special = |c: char| {
        matches!(
            c,
            '\t' | '\n'
                | '\r'
                | ' '
                | '"'
                | '#'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | ';'
                | '<'
                | '>'
                | '?'
                | '\\'
                | '`'
                | '|'
                | '~'
        )
    };
    if !input.contains(special) {
        return input.to_string();
    }

    // Wrap in single quotes, escaping embedded single quotes as '\''.
    let quoted = format!("'{}'", input.replace('\'', r"'\''"));
    // npm: .replace(/^(?:'')+(?!$)/, '') then .replace(/\\'''/g, "\\'").
    let cleaned = strip_leading_empty_quote_pairs(&quoted);
    cleaned.replace(r"\'''", r"\'")
}

/// Drop leading `''` pairs (npm's `/^(?:'')+(?!$)/` → ``). The negative
/// lookahead means: never consume the entire string — if the run of pairs is the
/// whole string, leave the last pair in place (so `sh("")`'s `''` survives, and
/// `''''` collapses to `''`).
fn strip_leading_empty_quote_pairs(s: &str) -> String {
    let b = s.as_bytes();
    let mut pairs = 0;
    while 2 * (pairs + 1) <= b.len() && b[2 * pairs] == b'\'' && b[2 * pairs + 1] == b'\'' {
        pairs += 1;
    }
    if pairs == 0 {
        return s.to_string();
    }
    // (?!$): if the pairs reach end-of-string, backtrack one so the match ends
    // before EOS; otherwise strip them all.
    let strip = if 2 * pairs == b.len() {
        pairs - 1
    } else {
        pairs
    };
    s[2 * strip..].to_string()
}

/// Double quotes around an argument, which a Windows program takes off again. Backslash and
/// quote handling per
/// blogs.msdn.microsoft.com/.../everyone-quotes-command-line-arguments-the-wrong-way.
fn double_quoted(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut r = String::from("\"");
    let mut i = 0;
    loop {
        let mut slash_count = 0;
        while i < chars.len() && chars[i] == '\\' {
            i += 1;
            slash_count += 1;
        }
        if i == chars.len() {
            r.push_str(&"\\".repeat(slash_count * 2));
            break;
        }
        if chars[i] == '"' {
            r.push_str(&"\\".repeat(slash_count * 2 + 1));
            r.push('"');
        } else {
            r.push_str(&"\\".repeat(slash_count));
            r.push(chars[i]);
        }
        i += 1;
    }
    r.push('"');
    r
}

/// `cmd.exe` single-argument escape, ported from npm's `escape.cmd`. Quotes
/// whitespace/`"` per the MS command-line rules, then prefixes cmd metacharacters
/// with `^`. `double_escape` repeats the `^` pass — npm does this when the script
/// target is a `.cmd`/`.bat` file, which re-parses its arguments once more.
fn cmd(input: &str, double_escape: bool) -> String {
    if input.is_empty() {
        return "\"\"".to_string();
    }

    let needs_quotes = input.contains([' ', '\t', '\n', '\u{0B}', '"']);
    let mut result = if needs_quotes {
        double_quoted(input)
    } else {
        input.to_string()
    };

    result = caret_escape(&result);
    if double_escape {
        result = caret_escape(&result);
    }
    result
}

/// Prefix cmd.exe metacharacters with `^` (npm's `/[ !%^&()<>|"]/g → "^$&"`).
fn caret_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            ' ' | '!' | '%' | '^' | '&' | '(' | ')' | '<' | '>' | '|' | '"'
        ) {
            out.push('^');
        }
        out.push(c);
    }
    out
}

/// Splice the user's forwarded args onto an unescaped script `body`, escaping
/// each arg for the shell exactly as npm's `@npmcli/promise-spawn` does. The
/// result is both the string `nub run` executes and the command it echoes in the
/// `$ <cmd>` preamble, so the displayed command always matches the effective one
/// (issue #146). With no args the body is returned unchanged.
///
/// `is_cmd` says that the shell is Windows' `cmd`, and `path` is the script's `PATH`.
pub fn splice_args(body: &str, args: &[OsString], is_cmd: bool, path: &OsStr) -> OsString {
    let mut full = OsString::from(body);
    if args.is_empty() {
        return full;
    }
    let double_escape = is_cmd && starts_batch_file(body, path);
    for arg in args {
        full.push(" ");
        #[cfg(unix)]
        if !is_cmd && arg.to_str().is_none() {
            full.push(sh_bytes(arg));
            continue;
        }
        let arg = arg.to_string_lossy();
        full.push(if is_cmd {
            cmd(&arg, double_escape)
        } else {
            sh(&arg)
        });
    }
    full
}

/// [`sh`] for an argument that isn't UTF-8, which the shell hands on byte for byte.
#[cfg(unix)]
fn sh_bytes(arg: &OsStr) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let mut quoted = vec![b'\''];
    for &byte in arg.as_bytes() {
        match byte {
            b'\'' => quoted.extend(br"'\''"),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'\'');
    OsString::from_vec(quoted)
}

/// A command for somebody to copy into their own shell: `program`, and each of `args` as
/// one word, so that the `>` of a version range isn't read as a redirect.
pub fn command_to_copy(program: &str, args: &[impl AsRef<str>]) -> String {
    let words = args
        .iter()
        .map(|arg| word_to_copy(arg.as_ref(), cfg!(windows)));
    std::iter::once(program.to_string())
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ")
}

/// On Windows the shell is `cmd`, PowerShell or Git Bash, and double quotes are all that
/// the three read the same way. Without them Git Bash takes a path's backslashes out.
fn word_to_copy(arg: &str, windows: bool) -> String {
    if !windows {
        return sh(arg);
    }
    let special = |c: char| c.is_whitespace() || "&|<>^(){};,'`$\"#*?~\\".contains(c);
    if arg.is_empty() || arg.contains(special) {
        double_quoted(arg)
    } else {
        arg.to_string()
    }
}

/// Does a script body start a `.cmd` or `.bat` file, as every program in
/// `node_modules/.bin` is? The first word decides, looked up on `path` as npm
/// does it.
fn starts_batch_file(body: &str, path: &OsStr) -> bool {
    let program = match body.trim_start().strip_prefix('"') {
        Some(quoted) => quoted.split('"').next(),
        None => body.split_whitespace().next(),
    }
    .unwrap_or_default();
    crate::find_on_path_in(Some(path), &[program])
        .unwrap_or_else(|| program.into())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── POSIX sh (the verified-against-npm path) ──────────────────────────

    #[test]
    fn sh_passes_plain_words_and_flags_through() {
        // No special chars → byte-identical to the input, so the common case
        // (script names, --flags, simple values) is unchanged from a raw join.
        for s in ["build", "--watch", "src/index.ts", "key=value", "a-b_c.d"] {
            assert_eq!(sh(s), s, "{s:?} should pass through unquoted");
        }
    }

    #[test]
    fn sh_quotes_metacharacters_literally() {
        // The args from the A42 empirical comparison against npm 11.9.0.
        assert_eq!(sh("hello world"), "'hello world'");
        assert_eq!(sh("a*b"), "'a*b'");
        assert_eq!(sh("$HOME"), "'$HOME'");
        assert_eq!(sh("x;y"), "'x;y'");
    }

    #[test]
    fn sh_escapes_embedded_single_quotes() {
        // The classic POSIX close-escape-reopen, matching npm byte-for-byte.
        assert_eq!(sh("it's"), r"'it'\''s'");
        // Leading quote triggers npm's leading-''-pair cleanup.
        assert_eq!(sh("'foo"), r"\''foo'");
    }

    #[test]
    fn sh_empty_string_is_a_quoted_empty() {
        assert_eq!(sh(""), "''");
    }

    // ── Windows cmd (algorithm verified by unit test; runtime is Windows-CI) ──

    #[test]
    fn cmd_passes_plain_words_through() {
        assert_eq!(cmd("build", false), "build");
        assert_eq!(cmd("src\\index.ts", false), "src\\index.ts");
    }

    #[test]
    fn cmd_quotes_and_carets_metacharacters() {
        // Space forces quoting; the quotes themselves are caret-escaped.
        assert_eq!(cmd("hello world", false), "^\"hello^ world^\"");
        // A bare metachar with no whitespace/quote is caret-escaped, not quoted.
        assert_eq!(cmd("a&b", false), "a^&b");
    }

    #[test]
    fn cmd_double_escape_repeats_the_caret_pass() {
        // .cmd/.bat targets re-parse args, so npm carets twice.
        assert_eq!(cmd("a&b", true), "a^^^&b");
    }

    #[test]
    fn cmd_empty_string_is_quoted_empty() {
        assert_eq!(cmd("", false), "\"\"");
    }

    #[test]
    fn a_word_to_copy_is_quoted_for_the_shells_of_the_system() {
        for (arg, unix, windows) in [
            (
                "@nubjs/nub@latest",
                "@nubjs/nub@latest",
                "@nubjs/nub@latest",
            ),
            ("ms@>=2", "'ms@>=2'", r#""ms@>=2""#),
            ("^1 || ^2", "'^1 || ^2'", r#""^1 || ^2""#),
            (r"C:\my app\", r"'C:\my app\'", r#""C:\my app\\""#),
            (r"C:\mise.toml", r"'C:\mise.toml'", r#""C:\mise.toml""#),
            ("", "''", "\"\""),
        ] {
            assert_eq!(word_to_copy(arg, false), unix);
            assert_eq!(word_to_copy(arg, true), windows);
        }
        assert_eq!(command_to_copy("nub", &["add", "ms"]), "nub add ms");
    }

    #[test]
    fn a_batch_file_is_told_by_its_name_or_its_file_on_the_path() {
        let starts = |body: &str| starts_batch_file(body, OsStr::new(""));
        assert!(starts("foo.cmd --flag"));
        assert!(starts("build.BAT"));
        assert!(starts(r#""C:\my tools\foo.cmd" --flag"#));
        assert!(!starts("node script.js"));

        #[cfg(windows)]
        {
            let dir = std::env::temp_dir().join(format!("nub-batch-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("eslint.cmd"), "").unwrap();
            assert!(starts_batch_file("eslint .", dir.as_os_str()));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // ── splice_args (the body+args display/exec string) ───────────────────

    #[test]
    fn splice_args_matches_the_executed_command() {
        // No args → the body is returned verbatim (the common `nub run build` case).
        let splice = |body: &str, args: &[&str], is_cmd| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            splice_args(body, &args, is_cmd, OsStr::new(""))
        };
        assert_eq!(splice("jest --ci", &[], false), "jest --ci");
        // A plain flag appends unquoted; a metachar arg is sh-quoted as one token,
        // so the displayed preamble equals what `sh -c` actually runs (#146).
        assert_eq!(
            splice("jest", &["-u", "two words"], false),
            "jest -u 'two words'",
        );
        // A cmd.exe shell selects caret/quote escaping instead.
        assert_eq!(splice("jest", &["a b"], true), "jest ^\"a^ b^\"");
        assert_eq!(splice("jest.cmd", &["a&b"], true), "jest.cmd a^^^&b");
    }

    #[cfg(unix)]
    #[test]
    fn an_argument_that_is_not_utf8_reaches_the_shell_byte_for_byte() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let arg = OsString::from_vec(b"it's\xff $x".to_vec());
        let line = splice_args("echo", &[arg], false, OsStr::new(""));
        assert_eq!(line.as_bytes(), b"echo 'it'\\''s\xff $x'");
        // `cmd` has no such quotes, so an argument it can only get as text is escaped as text.
        let arg = OsString::from_vec(b"a\xff&b".to_vec());
        let line = splice_args("echo", &[arg], true, OsStr::new(""));
        assert_eq!(line, "echo a\u{fffd}^&b");
    }
}
