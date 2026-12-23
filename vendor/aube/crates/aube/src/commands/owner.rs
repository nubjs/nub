//! `aube owner ls|add|rm <pkg> [<user>]` — manage package maintainers on
//! the registry. Mirrors `npm owner` / `pnpm owner`.
//!
//! - `ls <pkg>` — list maintainers (no auth needed for public packages).
//! - `add <pkg> <user>` / `rm <pkg> <user>` — read-modify-write the
//!   packument's `maintainers` array and PUT it back (the same authed
//!   full-document write `deprecate` uses). Requires auth.

use aube_registry::RegistryPackage;
use miette::miette;

use crate::commands::{make_client, make_writing_client};

#[derive(Debug, usage_rs::Args)]
pub struct OwnerArgs {
    #[usage(subcommand)]
    pub command: OwnerCommand,

    /// One-time password from a 2FA authenticator (for add/rm).
    #[usage(long, value_name = "CODE", global)]
    pub otp: Option<String>,

    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum OwnerCommand {
    /// List a package's maintainers.
    #[usage(alias = "list")]
    Ls {
        /// Package to list maintainers for.
        package: String,
    },
    /// Add a maintainer.
    Add {
        /// Package to change.
        package: String,
        /// npm user to add.
        user: String,
    },
    /// Remove a maintainer.
    #[usage(alias = "remove")]
    Rm {
        /// Package to change.
        package: String,
        /// npm user to remove.
        user: String,
    },
}

pub async fn run(args: OwnerArgs) -> miette::Result<()> {
    args.network.install_overrides();
    let cwd = crate::dirs::project_root_or_cwd().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let client = make_client(&cwd);
    let otp = args.otp.as_deref();

    match args.command {
        OwnerCommand::Ls { package } => {
            let owners = client.fetch_owners(&package).await.map_err(map_err)?;
            if owners.is_empty() {
                eprintln!("no maintainers found for {package}");
                return Ok(());
            }
            for owner in owners {
                match owner.email {
                    Some(email) if !email.is_empty() => println!("{} <{}>", owner.name, email),
                    _ => println!("{}", owner.name),
                }
            }
        }
        OwnerCommand::Add { package, user } => {
            let client = make_writing_client(&cwd, Some(&package))?;
            client
                .change_owner(&package, &user, true, otp)
                .await
                .map_err(map_err)?;
            // Drop the full-packument cache so a same-process `owner ls` /
            // `view` in the TTL window doesn't serve the pre-change document
            // (matches the sibling `deprecate` write path).
            client.invalidate_full_packument_cache(
                &RegistryPackage::configured(&package),
                &crate::commands::packument_full_cache_dir(),
            );
            println!("+{user}: {package}");
        }
        OwnerCommand::Rm { package, user } => {
            let client = make_writing_client(&cwd, Some(&package))?;
            client
                .change_owner(&package, &user, false, otp)
                .await
                .map_err(map_err)?;
            client.invalidate_full_packument_cache(
                &RegistryPackage::configured(&package),
                &crate::commands::packument_full_cache_dir(),
            );
            println!("-{user}: {package}");
        }
    }
    Ok(())
}

fn map_err(e: aube_registry::Error) -> miette::Report {
    match e {
        aube_registry::Error::NotFound(n) => miette!("package not found: {n}"),
        aube_registry::Error::Unauthorized => {
            miette!(
                "not authenticated — run `{}` first",
                aube_util::cmd("login")
            )
        }
        aube_registry::Error::Forbidden { body } => {
            if body.is_empty() {
                miette!("registry rejected the request (insufficient permissions)")
            } else {
                miette!("registry rejected the request: {body}")
            }
        }
        other => miette!("{other}"),
    }
}
