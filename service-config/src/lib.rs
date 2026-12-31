//! Load a service's configuration, reporting the settings it doesn't know.
//!
//! A binary and its configuration file are rarely replaced at the same moment. If an unknown
//! setting is an error, a file written for a newer build stops an older one from starting. If it
//! is ignored silently, nobody notices a misspelled one. Here it is ignored, and returned beside
//! the configuration in [`UnknownKeys`]:
//!
//! ```no_run
//! # #[derive(serde::Deserialize)]
//! # struct Config {}
//! # fn init_tracing(config: &Config) {}
//! # fn main() -> Result<(), service_config::Error> {
//! let path = std::path::Path::new("config.toml");
//! let loaded = service_config::load::<Config>(path)?;
//! // Logging is usually configured by the file itself, so warn once it is set up.
//! init_tracing(&loaded.config);
//! loaded.unknown.warn();
//! # Ok(())
//! # }
//! ```
//!
//! The `clap` feature adds `ConfigCommand`, a `config check` subcommand which reports the same
//! without starting the service.
//!
//! # Strict tables
//!
//! Some settings mustn't be ignored, such as one which restricts who gets in. Put
//! `#[serde(deny_unknown_fields)]` on the struct of the table which holds them. An unknown key in
//! that table is then an error, while the rest of the file still only warns:
//!
//! ```
//! #[derive(Debug, serde::Deserialize)]
//! struct Config {
//!     proxy: ProxyConfig,
//! }
//!
//! // A misspelled `required_role` mustn't let everyone in.
//! #[derive(Debug, serde::Deserialize)]
//! #[serde(deny_unknown_fields)]
//! struct ProxyConfig {
//!     required_role: Option<String>,
//! }
//!
//! assert!(service_config::from_toml::<Config>("new = 1\n[proxy]").is_ok());
//! assert!(service_config::from_toml::<Config>("[proxy]\nrequird_role = 'admin'").is_err());
//! ```
//!
//! # What isn't reported
//!
//! Serde buffers the contents of a struct with a `#[serde(flatten)]` field, and of an internally
//! tagged, adjacently tagged or untagged enum. Unknown keys in there, at any depth, are ignored
//! without being reported. Avoid `flatten` in the top-level struct, where it hides the whole file.
//!
//! Only unknown keys are forgiven. A missing required setting, or a value the build doesn't
//! know, is still an error, so give new settings a default.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, de::DeserializeOwned};

#[cfg(feature = "clap")]
mod command;
#[cfg(feature = "clap")]
pub use command::{CheckArgs, ConfigCommand};

/// A configuration, and what was ignored to read it.
#[derive(Debug, Clone)]
pub struct Loaded<T> {
    /// The configuration.
    pub config: T,

    /// The settings which were ignored.
    pub unknown: UnknownKeys,
}

/// The settings which a configuration held but the program doesn't know.
///
/// Only their names are kept, as a value may be a secret.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use = "unknown settings go unnoticed unless they are reported"]
pub struct UnknownKeys(Vec<String>);

impl UnknownKeys {
    /// Log a warning for each. Call it once logging is set up.
    pub fn warn(&self) {
        for key in self.iter() {
            tracing::warn!(key, "ignoring an unknown setting in the configuration");
        }
    }

    /// Whether every setting was known.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The path of each, such as `server.tls.cret` or `repos[0].nmae`.
    ///
    /// The value of an enum has its variant's name left out: serde doesn't say what it was.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

/// Why a configuration file could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The file could not be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// Why not.
        source: std::io::Error,
    },

    /// The file isn't TOML, or not what the program expects.
    #[error("{path}: {source}")]
    Parse {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        source: ParseError,
    },
}

/// What is wrong with a configuration, and where.
///
/// Unlike [`toml::de::Error`], this doesn't quote the line, which may hold a secret. The message
/// can still name a value which has the wrong type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct ParseError {
    line: Option<usize>,
    message: String,
}

impl ParseError {
    fn new(text: &str, error: &toml::de::Error) -> Self {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|before| before.matches('\n').count() + 1);
        Self {
            line,
            message: error.message().to_owned(),
        }
    }

    /// The line it is on, counted from 1, if known.
    pub fn line(&self) -> Option<usize> {
        self.line
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        f.write_str(&self.message)
    }
}

/// Load the TOML file at `path`.
pub fn load<T: DeserializeOwned>(path: &Path) -> Result<Loaded<T>, Error> {
    let text = std::fs::read_to_string(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })?;
    from_toml(&text).map_err(|source| Error::Parse {
        path: path.to_owned(),
        source,
    })
}

/// Read a configuration from TOML.
pub fn from_toml<T: DeserializeOwned>(text: &str) -> Result<Loaded<T>, ParseError> {
    toml::Deserializer::parse(text)
        .and_then(deserialize)
        .map_err(|error| ParseError::new(text, &error))
}

/// Read a configuration from any deserializer, such as the merged layers of several files.
pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Loaded<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    let mut unknown = Vec::new();
    let config = serde_ignored::deserialize(deserializer, |path| unknown.push(key(&path)))?;
    // Files don't always come in the order they were written.
    unknown.sort();
    Ok(Loaded {
        config,
        unknown: UnknownKeys(unknown),
    })
}

/// A path as people write it, without serde's `Option`s and newtypes.
fn key(path: &serde_ignored::Path<'_>) -> String {
    use serde_ignored::Path;

    match path {
        Path::Root => String::new(),
        Path::Seq { parent, index } => format!("{}[{index}]", key(parent)),
        Path::Map { parent, key: name } => {
            let bare = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            let name = if !name.is_empty() && name.chars().all(bare) {
                name.clone()
            } else {
                format!("{name:?}")
            };
            match key(parent) {
                parent if parent.is_empty() => name,
                parent => format!("{parent}.{name}"),
            }
        }
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => key(parent),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Config {
        port: u16,
        server: Option<Server>,
        repos: Vec<Server>,
        hosts: BTreeMap<String, Server>,
        storage: Option<Storage>,
        proxy: Option<Strict>,
    }

    #[derive(Debug, Deserialize)]
    struct Server {
        #[allow(dead_code)]
        name: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Storage {
        Local(#[allow(dead_code)] Server),
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        #[allow(dead_code)]
        role: Option<String>,
    }

    fn unknown(text: &str) -> Vec<String> {
        from_toml::<Config>(text).unwrap().unknown.0
    }

    #[test]
    fn known_settings_are_not_reported() {
        let loaded = from_toml::<Config>("port = 80\n[server]\nname = 'a'").unwrap();
        assert_eq!(loaded.config.port, 80);
        assert!(loaded.unknown.is_empty());
    }

    #[test]
    fn unknown_settings_are_reported_wherever_they_are() {
        let text = "
            prot = 80
            [server]
            x = 1
            [[repos]]
            [[repos]]
            x = 1
            [hosts.'a.example']
            x = 1
            [new.table]
            x = 1
            [storage.local]
            x = 1
        ";
        assert_eq!(
            unknown(text),
            [
                "hosts.\"a.example\".x",
                "new",
                "prot",
                "repos[1].x",
                "server.x",
                "storage.x",
            ]
        );
    }

    #[test]
    fn a_strict_table_refuses_unknown_settings() {
        let error = from_toml::<Config>("new = 1\n[proxy]\nrolle = 'admin'").unwrap_err();
        assert_eq!(error.line(), Some(3));
        assert!(error.to_string().contains("unknown field `rolle`"));
    }

    #[test]
    fn errors_do_not_quote_the_line() {
        for text in ["\nsecret = 'hunter2", "\nport = 'x' # hunter2"] {
            let error = from_toml::<Config>(text).unwrap_err();
            assert_eq!(error.line(), Some(2), "{error}");
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn merged_layers_are_checked_too() {
        let layers: toml::Table = toml::from_str("[server]\nx = 1").unwrap();
        let loaded: Loaded<Config> = deserialize(layers).unwrap();
        assert_eq!(loaded.unknown.0, ["server.x"]);
    }

    #[test]
    fn errors_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(matches!(load::<Config>(&path), Err(Error::Read { .. })));

        std::fs::write(&path, "port = 'x'").unwrap();
        let error = load::<Config>(&path).unwrap_err().to_string();
        assert!(error.starts_with(&format!("{}: line 1: ", path.display())));
    }
}
