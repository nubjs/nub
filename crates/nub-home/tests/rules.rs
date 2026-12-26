//! Each question against what the tools do, on the system the test runs on. One test,
//! because it changes the variables of the whole process.

use nub_home::{NpmrcHome, account_home, bun_home, npm_home, shell_home, user_home};
use std::path::PathBuf;

/// Set `name` to a folder called `name`, or to `unset`.
fn set(name: &str, on: bool, unset: Option<&str>) {
    // SAFETY: the only test of this program.
    unsafe {
        match unset {
            _ if on => std::env::set_var(name, name),
            Some(empty) => std::env::set_var(name, empty),
            None => std::env::remove_var(name),
        }
    }
}

#[test]
fn each_question_asks_the_variables_in_its_own_order() {
    set("HOME", false, None);
    set("USERPROFILE", false, None);
    let account = account_home().expect("the account has a home");
    let folder = |answer: &str| match answer {
        "none" => None,
        "account" => Some(account.clone()),
        variable => Some(PathBuf::from(variable)),
    };

    // Whether `HOME` and `USERPROFILE` are set, and the answers for: user, npm, Bun, shell.
    let (home, profile) = ("HOME", "USERPROFILE");
    let windows = [
        (true, true, [profile, home, profile, home]),
        (true, false, ["account", home, "none", home]),
        (false, true, [profile, profile, profile, profile]),
        (false, false, ["account", "account", "none", "none"]),
    ];
    let elsewhere = [
        (true, true, [home, home, home, home]),
        (false, true, ["account", "account", "none", "none"]),
    ];
    let rows = if cfg!(windows) {
        &windows[..]
    } else {
        &elsewhere[..]
    };
    for (home, profile, expected) in rows {
        for unset in [None, Some("")] {
            set("HOME", *home, unset);
            set("USERPROFILE", *profile, unset);
            let at = format!("HOME: {home}, USERPROFILE: {profile}");
            let answers = [user_home(), npm_home(), bun_home(), shell_home()];
            assert_eq!(answers, expected.map(folder), "{at}");
            for rule in [NpmrcHome::Npm, NpmrcHome::Node, NpmrcHome::Bun] {
                assert_eq!(NpmrcHome::dir_by(|| rule), rule.dir(), "{rule:?}, {at}");
            }
            if cfg!(windows) {
                assert_eq!(account_home(), folder("account"), "{at}");
            }
        }
    }
}
