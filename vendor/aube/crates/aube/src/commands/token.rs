//! `aube token list|create|revoke` — manage the registry auth tokens of
//! the authenticated account. Mirrors `npm token` (pnpm does not implement
//! this verb; nub implements it for npm parity).
//!
//! - `list` — list the account's tokens (key, masked value, scope).
//! - `create` — create a classic auth token. The account password is read
//!   from the `--password`/`-p` flag or, if absent, from stdin (so it
//!   isn't captured in shell history). `--read-only` and `--cidr` map to
//!   the create-token request.
//! - `revoke <key>` — revoke a token by its key, its start as `list` shows it,
//!   or the whole token.
//!
//! All operations require an existing auth token in `.npmrc` (you must be
//! logged in to manage tokens).

use miette::miette;

use crate::commands::{make_client, make_writing_client};
use aube_registry::client::TokenInfo;

#[derive(Debug, usage_rs::Args)]
pub struct TokenArgs {
    #[usage(subcommand)]
    pub command: TokenCommand,

    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum TokenCommand {
    /// List your tokens.
    #[usage(alias = "ls")]
    List,
    /// Create a token.
    Create {
        /// Your account password. Read from standard input if omitted.
        #[usage(short = 'p', long)]
        password: Option<String>,
        /// Create a token that can install packages, not publish.
        #[usage(long)]
        read_only: bool,
        /// Limit the token to this IP range.
        #[usage(long, value_name = "CIDR")]
        cidr: Vec<String>,
    },
    /// Delete a token.
    #[usage(alias = "rm")]
    Revoke {
        /// The token's key, or the token itself.
        key: String,
    },
}

pub async fn run(args: TokenArgs) -> miette::Result<()> {
    args.network.install_overrides();
    let cwd = crate::dirs::project_root_or_cwd().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let client = make_client(&cwd);

    match args.command {
        TokenCommand::List => {
            let tokens = client.list_tokens().await.map_err(map_err)?;
            if tokens.is_empty() {
                eprintln!("no tokens found");
                return Ok(());
            }
            for t in tokens {
                let scope = if t.readonly {
                    "read-only"
                } else {
                    "read-write"
                };
                let created = t.created.as_deref().unwrap_or("");
                println!("{}\t{}\t{scope}\t{created}", t.key, t.token);
            }
        }
        TokenCommand::Create {
            password,
            read_only,
            cidr,
        } => {
            let client = make_writing_client(&cwd, None)?;
            let password = match password {
                Some(p) => p,
                None => read_password_from_stdin()?,
            };
            let created = client
                .create_token(&password, read_only, &cidr)
                .await
                .map_err(map_err)?;
            // The full token is shown exactly once, here.
            if let Some(token) = created.get("token").and_then(|t| t.as_str()) {
                println!("{token}");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&created).unwrap_or_default()
                );
            }
        }
        TokenCommand::Revoke { key } => {
            let client = make_writing_client(&cwd, None)?;
            let tokens = match client.list_tokens().await {
                Ok(tokens) => tokens,
                // A registry can delete tokens and have no list of them.
                Err(aube_registry::Error::Http(e))
                    if e.status().is_some_and(|status| status.is_client_error()) =>
                {
                    Vec::new()
                }
                Err(e) => return Err(map_err(e)),
            };
            let listed = key_to_revoke(&tokens, &key)?;
            match client.revoke_token(listed.unwrap_or(&key)).await {
                Err(aube_registry::Error::NotFound(_)) => return Err(no_token_matches()),
                revoked => revoked.map_err(map_err)?,
            }
            // What was typed can be a token, and those are printed nowhere.
            match listed {
                Some(key) => println!("revoked {key}"),
                None => println!("revoked the token"),
            }
        }
    }
    Ok(())
}

fn read_password_from_stdin() -> miette::Result<String> {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| miette!("failed to read password from stdin: {e}"))?;
    let pw = line.trim_end_matches(['\r', '\n']).to_string();
    if pw.is_empty() {
        return Err(miette!(
            "a password is required (pass --password or pipe it on stdin)"
        ));
    }
    Ok(pw)
}

/// The key of the one token that the start of a key, or of a token as the list
/// shows it, stands for. `None` for anything else: the registry takes a whole
/// token too, as `npm token revoke` sends it one. The list shortens tokens, so
/// it can't tell whose a whole one is.
fn key_to_revoke<'a>(tokens: &'a [TokenInfo], typed: &str) -> miette::Result<Option<&'a str>> {
    // Every key starts with nothing, which is what an unset variable leaves.
    if typed.trim().is_empty() {
        return Err(no_token_matches());
    }
    if let Some(exact) = tokens.iter().find(|t| t.key == typed) {
        return Ok(Some(&exact.key));
    }
    let starting = |shown: fn(&TokenInfo) -> &String| -> Vec<&TokenInfo> {
        let shown = |t: &&TokenInfo| shown(t).starts_with(typed);
        tokens.iter().filter(shown).collect()
    };
    let mut found = starting(|t| &t.key);
    if found.is_empty() {
        found = starting(|t| &t.token);
    }
    match found[..] {
        [one] => Ok(Some(&one.key)),
        [] => Ok(None),
        _ => Err(miette!(
            "{} tokens match; pass the whole key that `{}` prints",
            found.len(),
            aube_util::cmd("token list")
        )),
    }
}

fn no_token_matches() -> miette::Report {
    miette!(
        "no token matches; `{}` prints your tokens and their keys",
        aube_util::cmd("token list")
    )
}

fn map_err(e: aube_registry::Error) -> miette::Report {
    match e {
        aube_registry::Error::Unauthorized => {
            miette!(
                "not authenticated — run `{}` first",
                aube_util::cmd("login")
            )
        }
        aube_registry::Error::NotFound(n) => miette!("not found: {n}"),
        aube_registry::Error::RegistryWrite { status, body } => {
            miette!("registry rejected the request (HTTP {status}): {body}")
        }
        other => miette!("{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{TokenInfo, key_to_revoke};

    #[test]
    fn a_token_is_named_by_its_key_or_what_the_list_shows_of_it() {
        let token = |key: &str, token: &str| -> TokenInfo {
            serde_json::from_value(serde_json::json!({ "key": key, "token": token })).unwrap()
        };
        let tokens = [
            token("aaa111", "npm_aa"),
            token("aab222", "npm_bb"),
            token("ccc333", "npm_bb"),
            token("ccc3334", "npm_cC...7890"),
        ];
        let several = Err("2 tokens match");
        for (typed, key) in [
            ("aaa111", Ok(Some("aaa111"))),
            ("aaa", Ok(Some("aaa111"))),
            ("aa", several),
            ("ccc333", Ok(Some("ccc333"))),
            ("npm_aa", Ok(Some("aaa111"))),
            ("npm_bb", several),
            ("npm_cC...7890", Ok(Some("ccc3334"))),
            // Whole tokens. One that starts like a listed one can be another
            // account's.
            ("npm_aaXXXXXXXX", Ok(None)),
            ("npm_cCXXXXXXXX7890", Ok(None)),
            ("", Err("no token matches")),
        ] {
            let found = key_to_revoke(&tokens, typed).map_err(|e| e.to_string());
            match key {
                Ok(key) => assert_eq!(found, Ok(key), "{typed}"),
                Err(why) => assert!(found.is_err_and(|e| e.contains(why)), "{typed}"),
            }
        }
    }
}
