//! Which of the parent's variables a jailed script gets.
//!
//! A script that misses one it needs fails, and a script without the jail gets
//! them all, so the lists are generous. They stay allowlists because a secret can
//! have any name. What isn't let in either can hold a secret or names a folder
//! that the jail replaces with a temporary one: `HOME`, `TMPDIR`, `XDG_CACHE_HOME`.
//!
//! Names are compared in any case: Windows' own spelling varies (`Path`, `PATH`),
//! and the proxies' and npm's do everywhere.

use super::{JAIL_LIMITS_ACCESS, ScriptJail};
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// What the system, its shells and its libraries go by.
const SYSTEM: &[&str] = &[
    "COLORTERM",
    "INIT_CWD",
    "LANG",
    "LANGUAGE",
    "LD_LIBRARY_PATH",
    "LOGNAME",
    "OSTYPE",
    "SHELL",
    "TERM",
    "TERM_PROGRAM",
    "TZ",
    "TZDIR",
    "USER",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    // Windows. Node 24 and later don't start without `SystemRoot`, and node-gyp
    // doesn't find Visual Studio without `SystemDrive` or `ProgramData`. The
    // profile's folders are the real ones: nothing there replaces them, and Python,
    // node-gyp and the browsers' installers look in them.
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMPUTERNAME",
    "ComSpec",
    "CommonProgramFiles",
    "CommonProgramFiles(Arm)",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "DriverData",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "LOGONSERVER",
    "MSYSTEM",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_ARCHITEW6432",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PSModulePath",
    "PUBLIC",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(Arm)",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "SESSIONNAME",
    "SystemDrive",
    "SystemRoot",
    "USERDOMAIN",
    "USERDOMAIN_ROAMINGPROFILE",
    "USERNAME",
    "USERPROFILE",
    "windir",
];

/// Where Node, curl, Git, Python and their like find the certificates to trust.
const CERTIFICATES: &[&str] = &[
    "AWS_CA_BUNDLE",
    "CARGO_HTTP_CAINFO",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "NIX_SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "PIP_CERT",
    "REQUESTS_CA_BUNDLE",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
];

/// Node, compilers and build tools, and what a version manager needs to find the
/// ones it installed in the real home folder.
const TOOLS: &[&str] = &[
    "ANDROID_HOME",
    "ANDROID_NDK_HOME",
    "ANDROID_NDK_ROOT",
    "ANDROID_SDK_ROOT",
    "AR",
    "ARCHFLAGS",
    "ARM_VERSION",
    "AS",
    "ASDF_DATA_DIR",
    "ASDF_DIR",
    "CC",
    "CC_host",
    "CC_target",
    "CFLAGS",
    "CFLAGS_host",
    "CFLAGS_target",
    "CI",
    "CONDA_PREFIX",
    "CPATH",
    "CPLUS_INCLUDE_PATH",
    "CPP",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "CXXFLAGS_host",
    "CXXFLAGS_target",
    "CXX_host",
    "CXX_target",
    "C_INCLUDE_PATH",
    "DEBUG",
    "DEVELOPER_DIR",
    "DOTNET_ROOT",
    "GOROOT",
    "JAVA_HOME",
    "JOBS",
    "LD",
    "LDFLAGS",
    "LDFLAGS_host",
    "LDFLAGS_target",
    "LIBC",
    "LIBRARY_PATH",
    "LINK",
    "LINK_host",
    "LINK_target",
    "MACOSX_DEPLOYMENT_TARGET",
    "MAKE",
    "MAKEFLAGS",
    "MISE_DATA_DIR",
    "NM",
    "NODEJS_ORG_MIRROR",
    "NODE_DEBUG",
    "NODE_ENV",
    "NODE_EXECUTABLE",
    "NODE_GYP_FORCE_PYTHON",
    "NODE_OPTIONS",
    "NODE_PATH",
    "OPENSSL_CONF",
    "OPENSSL_DIR",
    "OPENSSL_INCLUDE_DIR",
    "OPENSSL_LIB_DIR",
    "OPENSSL_MODULES",
    "OPENSSL_ROOT_DIR",
    "PYENV_ROOT",
    "PYENV_VERSION",
    "PYTHON",
    "PYTHONHOME",
    "PYTHONPATH",
    "RANLIB",
    "RUSTFLAGS",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "SDKROOT",
    "SOURCE_DATE_EPOCH",
    "STRIP",
    "VCPKG_INSTALLATION_ROOT",
    "VCPKG_ROOT",
    "VIRTUAL_ENV",
    "VOLTA_HOME",
    // The Developer Command Prompt of Visual Studio, with the prefixes below. Whole,
    // because node-gyp takes a part of it for all of it.
    "DevEnvDir",
    "EXTERNAL_INCLUDE",
    "ExtensionSdkDir",
    "Framework40Version",
    "INCLUDE",
    "LIB",
    "LIBPATH",
    "NETFXSDKDir",
    "Platform",
    "PreferredToolArchitecture",
    "UCRTVersion",
    "UniversalCRTSdkDir",
    "VCIDEInstallDir",
    "VCINSTALLDIR",
    "VSINSTALLDIR",
    "VisualStudioVersion",
];

const TOOL_PREFIXES: &[&str] = &[
    "CMAKE_",
    "GYP_",
    "LC_",
    "NIX_BINTOOLS",
    "NIX_CC",
    "NIX_CFLAGS",
    "NIX_LD",
    "PKG_CONFIG",
    "FrameworkDir",
    "FrameworkVersion",
    "VCTools",
    "VSCMD_",
    "WindowsLibPath",
    "WindowsSDK",
];

/// The settings of packages whose install script downloads or builds something,
/// spelled as a variable of their own instead of `npm_config_*`.
const PACKAGE_PREFIXES: &[&str] = &[
    "CYPRESS_DOWNLOAD_",
    "CYPRESS_INSTALL_",
    "ELECTRON_",
    "ESBUILD_",
    "LIBSASS_",
    "NAPI_RS_",
    "PLAYWRIGHT_",
    "PRISMA_ENGINES_",
    "PUPPETEER_",
    "RE2_DOWNLOAD_",
    "SASS_",
    "SENTRYCLI_",
    "SHARP_",
];

/// What the jail sets itself. The parent's value never replaces it.
const OWN: &[&str] = &[
    "PATH",
    "HOME",
    "npm_lifecycle_event",
    "npm_package_name",
    "npm_package_version",
];

/// Set by the jail as well, but a grant brings the parent's back.
const TEMPORARY: &[&str] = &["TMPDIR", "TMP", "TEMP"];

fn is_one_of(names: &[&str], name: &str) -> bool {
    names.iter().any(|known| known.eq_ignore_ascii_case(name))
}

fn starts_with_one_of(prefixes: &[&str], name: &str) -> bool {
    prefixes.iter().any(|prefix| {
        name.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// A variable that only switches something on or off holds no secret, whatever its
/// name: `CI=true`, `SHARP_IGNORE_GLOBAL_LIBVIPS=1`, `CYPRESS_INSTALL_BINARY=0`.
fn is_switch(value: &OsStr) -> bool {
    const SWITCHES: &[&str] = &["", "0", "1", "false", "true", "no", "yes", "off", "on"];
    value
        .to_str()
        .is_some_and(|value| is_one_of(SWITCHES, value))
}

/// `HTTPS_PROXY`, `no_proxy`, `npm_config_https_proxy`, `NODE_USE_ENV_PROXY`.
fn is_proxy_setting(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with("_proxy") || name == "npm_config_noproxy"
}

fn names_a_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "auth", "password", "credential", "secret"]
        .iter()
        .any(|word| name.contains(word))
        // npm's `key` is a client certificate's private one, its `otp` a one-time code.
        || name.ends_with("key")
        || name.ends_with("otp")
}

/// `npm_config_cache`, `electron_config_cache`, `PUPPETEER_CACHE_DIR`.
fn is_cache_folder(name: &str, value: &OsStr) -> bool {
    (starts_with_one_of(&["npm_config_"], name) || starts_with_one_of(PACKAGE_PREFIXES, name))
        && name.to_ascii_lowercase().contains("cache")
        && Path::new(value).is_absolute()
}

fn is_granted(name: &str, grants: &[String]) -> bool {
    grants.iter().any(|grant| super::same_name(grant, name))
}

fn passes(name: &str, value: &OsStr) -> bool {
    let is_npms = starts_with_one_of(&["npm_"], name);
    if !is_npms && is_switch(value) {
        return true;
    }
    if names_a_secret(name) {
        return false;
    }
    is_one_of(SYSTEM, name)
        || is_one_of(CERTIFICATES, name)
        || is_one_of(TOOLS, name)
        || starts_with_one_of(TOOL_PREFIXES, name)
        || starts_with_one_of(&["npm_config_"], name)
        || is_proxy_setting(name)
        || starts_with_one_of(PACKAGE_PREFIXES, name)
}

/// The name that a jailed script gets the parent's variable under, or `None` when
/// it doesn't get it. `grants` are the names that the user lets one package have.
///
/// On Windows, where one name has any spelling, npm's go lowercase and the others in
/// capitals. A name keeps the first spelling it is set under, and npm's are set again
/// afterwards. As for the others, busybox capitalizes an environment in which
/// `ComSpec` or `ProgramData` isn't, and the script would then hand its children
/// both spellings (see `busybox_prologue`).
pub(crate) fn inherited_name(name: &str, value: &OsStr, grants: &[String]) -> Option<String> {
    if OWN.iter().any(|own| super::same_name(own, name)) {
        return None;
    }
    if is_granted(name, grants) {
        return Some(name.to_string());
    }
    if TEMPORARY.iter().any(|own| super::same_name(own, name)) || !passes(name, value) {
        return None;
    }
    Some(match cfg!(windows) {
        true if starts_with_one_of(&["npm_"], name) => name.to_ascii_lowercase(),
        true => name.to_ascii_uppercase(),
        false => name.to_string(),
    })
}

/// Takes from a script the settings that don't go with what `jail` lets it do, unless the
/// user granted them by name.
///
/// Without the network: the proxies, and the login in an address such as the registry's.
/// Either can hold a password, and nothing in that script has a use for it. With the
/// network: a cache folder that it can't write to, where a download fails. It downloads
/// to the temporary home folder instead. Without the network it can still read the cache.
pub(crate) fn fit_to_jail(cmd: &mut std::process::Command, jail: &ScriptJail) {
    let may_write = |path: &OsStr| {
        !JAIL_LIMITS_ACCESS
            || jail
                .write_paths
                .iter()
                .any(|dir| Path::new(path).starts_with(dir))
    };
    let set: Vec<(OsString, OsString)> = cmd
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
        .collect();
    for (name, value) in set {
        let Some(text) = name.to_str().filter(|name| !is_granted(name, &jail.env)) else {
            continue;
        };
        if jail.reaches_network() {
            if is_cache_folder(text, &value) && !may_write(&value) {
                cmd.env_remove(name);
            }
        } else if is_proxy_setting(text) {
            cmd.env_remove(name);
        } else if let Some(std::borrow::Cow::Owned(address)) =
            value.to_str().map(aube_util::url::without_login)
        {
            cmd.env(name, address);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str, value: &str) -> Option<String> {
        inherited_name(name, OsStr::new(value), &[])
    }

    #[test]
    fn what_a_program_needs_goes_through() {
        for variable in [
            "SystemRoot",
            "SYSTEMDRIVE",
            "ProgramFiles(x86)",
            "LOCALAPPDATA",
            "USER",
            "LC_CTYPE",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "PYTHON",
            "CXXFLAGS",
            "WindowsSdkVerBinPath",
            "npm_config_arch",
            "NPM_CONFIG_BUILD_FROM_SOURCE",
            "npm_config_@acme:registry",
            "https_proxy",
            "NO_PROXY",
            "PUPPETEER_EXECUTABLE_PATH",
            "ELECTRON_MIRROR",
        ] {
            assert!(name(variable, "/some/value").is_some(), "{variable}");
        }
    }

    #[test]
    fn what_can_hold_a_secret_stays_out() {
        for variable in [
            "NPM_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "DATABASE_URL",
            "SSH_AUTH_SOCK",
            "GITHUB_ENV",
            "NIX_CONFIG",
            "CYPRESS_RECORD_KEY",
            "PLAYWRIGHT_SERVICE_ACCESS_TOKEN",
            "ELECTRON_SIGNING_KEY",
            "npm_config__authToken",
            "npm_config_//registry.example.com/:_password",
            "NPM_CONFIG_KEY",
            "npm_config_//registry.example.com/:key",
            "npm_config_otp",
        ] {
            assert_eq!(name(variable, "hunter2"), None, "{variable}");
        }
    }

    #[test]
    fn a_switch_goes_through_whatever_its_name() {
        for value in ["1", "0", "true", "False", ""] {
            assert!(name("ACME_SKIP_AUTH_CHECK", value).is_some(), "{value:?}");
        }
        assert_eq!(name("ACME_SKIP_AUTH_CHECK", "1234"), None);
    }

    #[test]
    fn the_jails_own_variables_stay() {
        for variable in ["PATH", "HOME", "TMPDIR", "TEMP", "npm_package_name"] {
            assert_eq!(name(variable, ""), None, "{variable}");
        }
        assert_eq!(name("npm_package_config_debug", "true"), None);
        for variable in ["XDG_CACHE_HOME", "CARGO_HOME"] {
            assert_eq!(name(variable, "/home/me/x"), None, "{variable}");
        }
    }

    #[test]
    fn a_grant_goes_by_the_systems_idea_of_a_name() {
        let granted = |name| inherited_name(name, OsStr::new("x"), &["Acme_Url".to_string()]);
        assert_eq!(granted("Acme_Url").as_deref(), Some("Acme_Url"));
        assert_eq!(granted("ACME_URL").is_some(), cfg!(windows));
        let home = |grant: &str| inherited_name(grant, OsStr::new("x"), &[grant.to_string()]);
        assert_eq!(home("HOME"), None);
        assert_eq!(home("TMPDIR").as_deref(), Some("TMPDIR"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_names_get_one_spelling() {
        assert_eq!(name("Path", "x"), None);
        assert_eq!(name("Temp", "x"), None);
        assert_eq!(name("ComSpec", "x").as_deref(), Some("COMSPEC"));
        assert_eq!(
            name("NPM_CONFIG_USER_AGENT", "x").as_deref(),
            Some("npm_config_user_agent")
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn settings_go_with_what_the_jail_allows() {
        let left = |network: bool| {
            let mut cmd = std::process::Command::new("node");
            cmd.env_clear().envs([
                ("ALL_PROXY", "http://granted.example.com"),
                ("HTTPS_PROXY", "http://me:pw@proxy.example.com:8080"),
                ("NODE_USE_ENV_PROXY", "1"),
                ("PUPPETEER_CACHE_DIR", "/writable/puppeteer"),
                ("electron_config_cache", "/home/me/electron"),
                ("no_proxy", "localhost"),
                ("npm_config_cache", "/home/me/.npm"),
                ("npm_config_proxy", "http://proxy.example.com"),
                ("npm_config_registry", "https://me:pw@npm.example.com/"),
            ]);
            let jail = ScriptJail::new("/dep")
                .with_env(["ALL_PROXY".to_string()])
                .with_write_paths(["/writable".into()])
                .with_network(network);
            fit_to_jail(&mut cmd, &jail);
            cmd.get_envs()
                .filter_map(|(name, value)| {
                    Some(format!("{}={}", name.to_str()?, value?.to_str()?))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            left(false),
            [
                "ALL_PROXY=http://granted.example.com",
                "PUPPETEER_CACHE_DIR=/writable/puppeteer",
                "electron_config_cache=/home/me/electron",
                "npm_config_cache=/home/me/.npm",
                "npm_config_registry=https://npm.example.com/",
            ]
        );
        assert_eq!(
            left(true),
            [
                "ALL_PROXY=http://granted.example.com",
                "HTTPS_PROXY=http://me:pw@proxy.example.com:8080",
                "NODE_USE_ENV_PROXY=1",
                "PUPPETEER_CACHE_DIR=/writable/puppeteer",
                "no_proxy=localhost",
                "npm_config_proxy=http://proxy.example.com",
                "npm_config_registry=https://me:pw@npm.example.com/",
            ]
        );
    }
}
