//! The declared surface of the groups Nub dispatches by hand: `nub node`,
//! `nub pm` and `nub agent`. Each group's help pages render from its table and
//! the CLI reference documents the same table, while [`Group::verb`] refuses a
//! verb the table lacks, so a handler nobody declared cannot run.
//!
//! The handlers keep reading raw argv rather than the parsed command, because
//! their usage errors carry project-specific guidance (`nub node app.ts` points
//! at `nub app.ts`) that the parser's own wording would replace.

use usage_rs::argv::Command;

pub(crate) struct Group {
    command: fn() -> &'static Command<'static>,
    render: fn(&'static Command<'static>, bool) -> Option<String>,
}

pub(crate) const NODE: Group = Group {
    command: NodeCli::command,
    render: |command, long| NodeCli::render_help(command, long),
};
pub(crate) const PM: Group = Group {
    command: PmCli::command,
    render: |command, long| PmCli::render_help(command, long),
};
pub(crate) const AGENT: Group = Group {
    command: AgentCli::command,
    render: |command, long| AgentCli::render_help(command, long),
};

impl Group {
    fn declared(&self, typed: &str) -> Option<&'static Command<'static>> {
        (self.command)()
            .subcommands
            .iter()
            .copied()
            .find(|sub| sub.name == typed || sub.aliases.contains(&typed))
    }

    /// The canonical name of the verb `typed` selects, by name or alias.
    pub(crate) fn verb(&self, typed: &str) -> Option<&'static str> {
        self.declared(typed).map(|sub| sub.name)
    }

    /// Every verb with its aliases, for a "takes a subcommand" error.
    pub(crate) fn verbs(&self) -> String {
        (self.command)()
            .subcommands
            .iter()
            .map(|sub| match sub.aliases {
                [] => sub.name.to_string(),
                aliases => format!("{} ({})", sub.name, aliases.join(", ")),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The help page `args` asks for: a named verb's own, else the group's.
    pub(crate) fn help(&self, args: &[String]) -> String {
        let command = args
            .iter()
            .find_map(|arg| self.declared(arg))
            .unwrap_or_else(self.command);
        (self.render)(command, true)
            .unwrap_or_default()
            .trim_end()
            .to_string()
    }
}

// `dead_code`: the fields are declarations the tables are built from, never
// read (see the module doc). Doc comments below are `--help` and docs text.
#[derive(usage_rs::Cli)]
#[usage(
    name = "nub node",
    about = "Manage Node versions, or print the one the project runs.",
    disable_help_subcommand
)]
#[allow(dead_code)]
pub(crate) struct NodeCli {
    #[usage(subcommand)]
    command: Option<NodeCommand>,
}

#[derive(usage_rs::Subcommands)]
#[allow(dead_code)]
enum NodeCommand {
    /// Print the path of the resolved Node binary.
    ///
    /// The path goes to stdout, and where it was resolved from to stderr.
    Which,
    /// Download Node versions into Nub's cache.
    Install {
        /// Version or alias, such as `26.3.0`, `26`, or `lts`. Defaults to the project's pin.
        version: Vec<String>,
    },
    /// List the Node versions in Nub's cache.
    Ls,
    /// Remove a Node version from Nub's cache.
    Uninstall {
        /// Exact version, such as `26.3.0`.
        version: String,
    },
    /// Write the project's Node pin.
    Pin {
        /// Version or alias to pin, such as `26.3.0`, `26`, or `lts`.
        version: String,
    },
    /// Put a `node` on your `PATH` that runs the project's version.
    ///
    /// Run it again after `nub upgrade`.
    Shim(NodeShimArgs),
    /// Remove the `node` shim and its `PATH` entry.
    Unshim,
}

#[derive(usage_rs::Args)]
#[allow(dead_code)]
struct NodeShimArgs {
    /// Edit your shell config file to add the shim to `PATH` (the default).
    #[usage(long)]
    modify_path: bool,
    /// Leave your shell config file alone, now and on later runs.
    #[usage(long)]
    no_modify_path: bool,
}

#[derive(usage_rs::Cli)]
#[usage(
    name = "nub pm",
    about = "Manage the project's package manager.",
    disable_help_subcommand
)]
#[allow(dead_code)]
pub(crate) struct PmCli {
    #[usage(subcommand)]
    command: PmCommand,
}

#[derive(usage_rs::Subcommands)]
#[allow(dead_code)]
enum PmCommand {
    /// Print the path of the project's package manager.
    ///
    /// The path goes to stdout, and where it was resolved from to stderr.
    Which,
    /// Set the project's package manager and convert its lockfile.
    ///
    /// `use nub` also migrates the project's config, and `use pnpm` reverses it.
    Use {
        /// Package manager (`npm`, `pnpm`, `yarn`, `bun`, or `nub`), with an optional
        /// version such as `pnpm@11`.
        package_manager: String,
    },
    /// Pin the project to an exact Nub version.
    Pin {
        /// Exact version. Defaults to the Nub you are running.
        version: Option<String>,
    },
    /// Move the pin to the newest version in its range, or to the latest without one.
    #[usage(visible_alias = "up")]
    Update,
    /// List the package managers in Nub's cache.
    Cache {
        /// Pass `clear` to empty the cache instead.
        #[usage(value_name = "clear")]
        action: Option<String>,
    },
    /// Route `npm`, `pnpm`, and `yarn` through the project's pinned version.
    ///
    /// Run it again after `nub upgrade`.
    Shim(PmShimArgs),
    /// Remove the package manager shims and their `PATH` entry.
    Unshim,
}

#[derive(usage_rs::Args)]
#[allow(dead_code)]
struct PmShimArgs {
    /// Run `npm ci` and `npm install` on Nub's engine, now and on later runs.
    #[usage(long)]
    route_installs: bool,
    /// Run `npm ci` and `npm install` on npm (the default).
    #[usage(long)]
    no_route_installs: bool,
    /// Edit your shell config file to add the shims to `PATH` (the default).
    #[usage(long)]
    modify_path: bool,
    /// Leave your shell config file alone, now and on later runs.
    #[usage(long)]
    no_modify_path: bool,
}

#[derive(usage_rs::Cli)]
#[usage(
    name = "nub agent",
    about = "Print Nub's docs and agent skill, with no network.",
    disable_help_subcommand
)]
#[allow(dead_code)]
pub(crate) struct AgentCli {
    #[usage(subcommand)]
    command: AgentCommand,
}

#[derive(usage_rs::Subcommands)]
#[allow(dead_code)]
enum AgentCommand {
    /// List the docs pages bundled with this version of Nub.
    Docs {
        /// Print one page's Markdown, such as `/docs/runtime/jsx`.
        #[usage(long, value_name = "PATH")]
        page: Option<String>,
        /// Print only the list of pages.
        #[usage(long, visible_alias = "toc")]
        list: bool,
    },
    /// Print Nub's agent skill.
    Skill,
}
