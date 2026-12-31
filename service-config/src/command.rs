//! The `config` subcommand.

use std::{
    fmt::Display,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Args, Subcommand};

use crate::Loaded;

/// Inspect the configuration without starting the service.
///
/// Add it to a service's own subcommands:
///
/// ```
/// #[derive(clap::Subcommand)]
/// enum Command {
///     /// Inspect the configuration
///     #[command(subcommand)]
///     Config(service_config::ConfigCommand),
/// }
/// ```
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Check that a configuration file loads, and list the settings which would be ignored
    Check(CheckArgs),
}

/// What to check, and how strictly.
#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    /// The file to check, instead of the one the service would load
    path: Option<PathBuf>,

    /// Fail if there are unknown settings
    #[arg(long)]
    strict: bool,
}

impl ConfigCommand {
    /// Run the command, printing what it finds.
    ///
    /// `default` is the file the service would load, and `load` is how it does so, such as
    /// [`load`](crate::load) followed by checks of its own.
    pub fn run<T, E: Display>(
        self,
        default: &Path,
        load: impl FnOnce(&Path) -> Result<Loaded<T>, E>,
    ) -> io::Result<ExitCode> {
        let Self::Check(args) = self;
        let path = args.path.as_deref().unwrap_or(default);
        let passed = report(&mut io::stdout().lock(), path, args.strict, load(path))?;
        Ok(if passed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

/// Describe the outcome of loading `path`, and say whether it passes.
fn report<T, E: Display>(
    out: &mut impl Write,
    path: &Path,
    strict: bool,
    loaded: Result<Loaded<T>, E>,
) -> io::Result<bool> {
    let unknown = match loaded {
        Ok(loaded) => loaded.unknown,
        Err(error) => {
            writeln!(out, "error: {error}")?;
            return Ok(false);
        }
    };
    for key in unknown.iter() {
        writeln!(out, "unknown setting: {key}")?;
    }
    let passed = unknown.is_empty() || !strict;
    let outcome = if passed { "loads" } else { "is refused" };
    writeln!(out, "{} {outcome}", path.display())?;
    Ok(passed)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct Config {
        #[allow(dead_code)]
        port: Option<u16>,
    }

    fn check(text: &str, strict: bool) -> (bool, String) {
        let mut out = Vec::new();
        let loaded = crate::from_toml::<Config>(text);
        let passed = report(&mut out, Path::new("c.toml"), strict, loaded).unwrap();
        (passed, String::from_utf8(out).unwrap())
    }

    #[test]
    fn unknown_settings_fail_only_a_strict_check() {
        let (passed, out) = check("prot = 80", false);
        assert!(passed);
        assert_eq!(out, "unknown setting: prot\nc.toml loads\n");

        let (passed, out) = check("prot = 80", true);
        assert!(!passed);
        assert_eq!(out, "unknown setting: prot\nc.toml is refused\n");

        assert!(check("port = 80", true).0);
    }

    #[test]
    fn errors_always_fail() {
        let (passed, out) = check("port = 'x'", false);
        assert!(!passed);
        assert!(out.starts_with("error: line 1: "));
    }
}
