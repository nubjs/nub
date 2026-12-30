//! What a program takes from the project's `nub.jsonc`.
//!
//! `nub <file>` runs under those settings, so the program is built under them. The global file
//! doesn't count: it holds one person's settings, and a binary goes to others. An option on
//! the command line comes before the setting of the same meaning. What is about
//! the machine `nub` runs on stays there: `envFile`, `prefix`, `nodeExecutable`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use nub_tsconfig::TsCompilerOptions;

use super::{BundleOptions, needs_a_started_node};
use crate::cli::is_node_option_token;
use crate::project_config::RuntimeConfig;

/// What no option on the command line says.
#[derive(Clone, Default)]
pub struct Settings {
    /// The JSX and decorator settings. They come before every tsconfig's.
    pub compiler_options: TsCompilerOptions,
    /// `EXT=TYPE` for the program's own files. Packages know nothing of it.
    pub loaders: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Taken {
    /// `nodeOptions` and `v8Flags`, for Node's command line.
    pub node_flags: Vec<String>,
    /// What `nub <file>` does that the program won't, a line for each.
    pub left_out: Vec<String>,
}

pub fn take(bundle: &mut BundleOptions, config: RuntimeConfig) -> Result<Taken> {
    let mut taken = Taken::default();
    // `nub <file>` is plain Node then, and reads none of these.
    if config.node_compat {
        return Ok(taken);
    }
    bundle.conditions.extend(config.conditions);
    bundle.tsconfig = bundle
        .tsconfig
        .take()
        .or(config.tsconfig.map(PathBuf::from));
    let loaders = config.loader.iter();
    bundle.project = Settings {
        loaders: loaders.map(|(ext, it)| format!("{ext}={it}")).collect(),
        compiler_options: TsCompilerOptions {
            jsx: config.jsx,
            jsx_import_source: config.jsx_import_source,
            jsx_factory: config.jsx_factory,
            jsx_fragment_factory: config.jsx_fragment_factory,
            experimental_decorators: config.experimental_decorators,
            emit_decorator_metadata: config.emit_decorator_metadata,
            ..Default::default()
        },
    };
    if !config.preload.is_empty() {
        let line = "`preload`: import those modules at the top of the program instead.";
        taken.left_out.push(line.into());
    }
    for option in config.node_options.into_iter().chain(config.v8_flags) {
        if !is_node_option_token(&option) {
            bail!("nub.jsonc has {option:?} as a Node option, which has to be one complete option");
        }
        if needs_a_started_node(&option) {
            let line = format!("`{option}`: pass it with --node-options to have it all the same.");
            taken.left_out.push(line);
        } else {
            taken.node_flags.push(option);
        }
    }
    Ok(taken)
}
