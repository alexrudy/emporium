//! Simple client for using oAuth applications with the Github API.
//!
//! [`Clients`] gives a [`GithubClient`] for each account an App is installed on.
//! Their tokens come from a [`TokenSource`], usually a [`GithubApp`], and can
//! be narrowed with a [`TokenScope`].

use std::fmt;
use std::fs::{DirBuilder, OpenOptions, Permissions as FilePermissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use api_client::Secret;

mod app;
mod client;
mod clients;
mod error;
mod key;
pub mod models;
mod scope;
mod source;
#[cfg(test)]
mod tests;

pub use crate::app::GithubApp;
pub use crate::client::GithubClient;
pub use crate::clients::Clients;
pub use crate::error::{Error, ResponseError};
pub use crate::key::{KeyFileError, read_key_file};
pub use crate::scope::{Access, Permissions, ScopeError, TokenScope};
pub use crate::source::{TokenSource, Transport};
pub use jaws::crypto::rsa;

/// Where the credentials helper keeps the state it needs to undo its changes.
struct GithubCredentialHelperSettings {
    /// The file holding the token, read by git's `credential-store`.
    credentials: PathBuf,
    /// Directories created to hold `credentials`, shallowest first.
    created_dirs: Vec<PathBuf>,
    /// Every `credential.helper` value before we replaced them, in order.
    existing_global_setting: Vec<String>,
    /// A global git config file to use instead of the user's. Only tests set this.
    git_config_global: Option<PathBuf>,
}

/// A guard that points git's global `credential.helper` at a file holding a
/// token. Dropping it restores the previous helpers and deletes the file.
///
/// Cleanup runs git synchronously, so `drop` blocks the current thread for as
/// long as those commands take. Restoring removes every `credential.helper`
/// value and re-adds the original ones, so a helper that someone adds while the
/// guard is alive is removed too. Two guards alive at once overwrite each
/// other's settings. If the process is killed before the guard is dropped, the
/// token file and the changed config are left behind. Neither case is handled.
pub struct GithubCredentialsHelper {
    settings: GithubCredentialHelperSettings,
}

/// Build a `git` command. When `git_config_global` is set, git reads and writes
/// that file as its global config.
fn git(git_config_global: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    if let Some(path) = git_config_global {
        command.env("GIT_CONFIG_GLOBAL", path);
    }
    command
}

/// Run git and return its output. An exit code in `allowed` counts as success
/// too. Any other failure is an error that carries stderr, but not the args,
/// so a token that is passed as an argument never appears in it.
fn run_git(
    git_config_global: Option<&Path>,
    action: &'static str,
    args: &[&str],
    allowed: &[i32],
) -> Result<Output, Error> {
    let output = git(git_config_global).args(args).output()?;
    let accepted = output.status.success()
        || output
            .status
            .code()
            .is_some_and(|code| allowed.contains(&code));
    if accepted {
        Ok(output)
    } else {
        Err(Error::GitCommand {
            action,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// Read every `credential.helper` value in the global config, in order.
fn read_helpers(git_config_global: Option<&Path>) -> Result<Vec<String>, Error> {
    // Exit code 1 means the key is unset. Any other failure is an error.
    let output = run_git(
        git_config_global,
        "reading credential.helper",
        &[
            "config",
            "--global",
            "--null",
            "--get-all",
            "credential.helper",
        ],
        &[1],
    )?;
    if output.status.code() == Some(1) {
        return Ok(Vec::new());
    }

    // With --null every value ends in a NUL byte, so an empty value is an empty
    // piece and is kept. Git treats an empty helper as a reset of the list.
    Ok(String::from_utf8(output.stdout)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

/// The `credential.helper` value that makes git read the file at `path`. Git
/// runs helpers through a shell, so the path is single-quoted.
fn store_helper(path: &Path) -> Result<String, Error> {
    let text = path
        .to_str()
        .ok_or_else(|| Error::InvalidPath(path.to_path_buf()))?;
    Ok(format!("store --file '{}'", text.replace('\'', r"'\''")))
}

/// Create the directories above `path` that don't exist yet, with mode 0700.
/// Each one is recorded in `created` as soon as it exists, so that a failure
/// part way through can still be cleaned up.
fn create_parent_dirs(path: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir);
        ancestor = dir.parent();
    }

    // Create the shallowest directory first, so each parent already exists.
    for dir in missing.into_iter().rev() {
        DirBuilder::new().mode(0o700).create(dir)?;
        created.push(dir.to_path_buf());
    }
    Ok(())
}

/// Write `contents` to `path` with mode 0600. An existing file is restricted
/// before anything is written to it, so the token is never in a file that
/// other users can read.
fn write_token(path: &Path, contents: &str) -> io::Result<()> {
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_permissions(FilePermissions::from_mode(0o600))?;
            file.set_len(0)?;
            file
        }
        Err(error) => return Err(error),
    };
    file.write_all(contents.as_bytes())
}

impl GithubCredentialHelperSettings {
    /// Create the token file and point the global `credential.helper` at it.
    /// The caller removes the file if this fails. A failed `--replace-all`
    /// leaves the config as it was, because git writes it through a lock file.
    fn write_and_point(&mut self, contents: &str, helper: &str) -> Result<(), Error> {
        create_parent_dirs(&self.credentials, &mut self.created_dirs)?;
        write_token(&self.credentials, contents)?;
        run_git(
            self.git_config_global.as_deref(),
            "setting credential.helper",
            &[
                "config",
                "--global",
                "--replace-all",
                "credential.helper",
                helper,
            ],
            &[],
        )?;
        Ok(())
    }

    /// Replace the global `credential.helper` values with the originals.
    fn restore_config(&self) -> Result<(), Error> {
        let git_config = self.git_config_global.as_deref();
        // Exit code 5 means the key is already unset, which is what we want.
        run_git(
            git_config,
            "removing credential.helper",
            &["config", "--global", "--unset-all", "credential.helper"],
            &[5],
        )?;
        for value in &self.existing_global_setting {
            run_git(
                git_config,
                "restoring credential.helper",
                &[
                    "config",
                    "--global",
                    "--add",
                    "credential.helper",
                    value.as_str(),
                ],
                &[],
            )?;
        }
        Ok(())
    }

    /// Delete the token file, then the directories we created for it, deepest
    /// first. Errors are logged and never returned.
    fn remove_credentials(&self) {
        match std::fs::remove_file(&self.credentials) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::error!(path = ?self.credentials, "Failed to remove github app git credentials: {}", error);
            }
        }

        for dir in self.created_dirs.iter().rev() {
            match std::fs::remove_dir(dir) {
                Ok(()) => {}
                // Something else is in the directory now, so it stays.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => {
                    tracing::error!(path = ?dir, "Failed to remove directory for github app git credentials: {}", error);
                }
            }
        }
    }
}

impl GithubCredentialsHelper {
    /// Set the current credentials to be used by git.
    ///
    /// The `credential.helper` values already in the global git config are read
    /// first, and they are restored when the returned guard is dropped. This
    /// call blocks the current thread while git runs.
    pub async fn new(path: impl Into<PathBuf>, credential: &Secret) -> Result<Self, Error> {
        Self::install(path.into(), credential, None)
    }

    /// Install the credential, reading and writing `git_config_global` as the
    /// global config when it is given.
    fn install(
        path: PathBuf,
        credential: &Secret,
        git_config_global: Option<PathBuf>,
    ) -> Result<Self, Error> {
        let helper = store_helper(&path)?;
        let existing_global_setting = read_helpers(git_config_global.as_deref())?;
        let contents = format!(
            "https://x-access-token:{}@github.com\n",
            credential.revealed()
        );

        let mut settings = GithubCredentialHelperSettings {
            credentials: path,
            created_dirs: Vec::new(),
            existing_global_setting,
            git_config_global,
        };

        if let Err(error) = settings.write_and_point(&contents, &helper) {
            settings.remove_credentials();
            return Err(error);
        }

        Ok(Self { settings })
    }
}

impl fmt::Debug for GithubCredentialsHelper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubCredentialsHelper")
            .field("credentials", &self.settings.credentials)
            .field(
                "existing_global_setting",
                &self.settings.existing_global_setting,
            )
            .finish()
    }
}

impl Drop for GithubCredentialsHelper {
    fn drop(&mut self) {
        if let Err(error) = self.settings.restore_config() {
            tracing::error!(
                existing_global_setting = ?self.settings.existing_global_setting,
                "Failed to restore git credential.helper: {}",
                error
            );
        }
        self.settings.remove_credentials();
    }
}

#[cfg(test)]
mod credential_helper_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const TOKEN: &str = "ghs_test_token";

    /// A temporary directory with its own global git config, so the tests
    /// never touch the user's.
    struct Sandbox {
        dir: tempfile::TempDir,
    }

    impl Sandbox {
        fn new(config: &str) -> Self {
            let sandbox = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::write(sandbox.config(), config).unwrap();
            sandbox
        }

        fn config(&self) -> PathBuf {
            self.dir.path().join("gitconfig")
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn install(&self, path: PathBuf) -> Result<GithubCredentialsHelper, Error> {
            GithubCredentialsHelper::install(path, &Secret::from(TOKEN), Some(self.config()))
        }
    }

    /// The `credential.helper` values in a config file, in order.
    fn helpers(config: &Path) -> Vec<String> {
        let output = Command::new("git")
            .args(["config", "--file"])
            .arg(config)
            .args(["--null", "--get-all", "credential.helper"])
            .output()
            .unwrap();
        if output.status.code() == Some(1) {
            return Vec::new();
        }
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn no_previous_helper_is_unset_after_drop() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(
            helpers(&sandbox.config()),
            vec![format!("store --file '{}'", token.display())]
        );
        drop(guard);

        assert!(helpers(&sandbox.config()).is_empty());
        assert!(!token.exists());
    }

    #[test]
    fn one_previous_helper_is_restored() {
        let sandbox = Sandbox::new("[credential]\n\thelper = osxkeychain\n");

        let guard = sandbox.install(sandbox.path("token")).unwrap();
        assert_eq!(helpers(&sandbox.config()).len(), 1);
        drop(guard);

        assert_eq!(helpers(&sandbox.config()), vec!["osxkeychain"]);
    }

    #[test]
    fn several_previous_helpers_are_restored_in_order_including_empty() {
        let sandbox = Sandbox::new(
            "[credential]\n\thelper =\n\thelper = cache\n\thelper = !/bin/helper --flag\n",
        );
        let original = vec![
            String::new(),
            "cache".to_owned(),
            "!/bin/helper --flag".to_owned(),
        ];
        assert_eq!(helpers(&sandbox.config()), original);

        let guard = sandbox.install(sandbox.path("token")).unwrap();
        assert_eq!(helpers(&sandbox.config()).len(), 1);
        drop(guard);

        assert_eq!(helpers(&sandbox.config()), original);
    }

    #[test]
    fn token_file_is_removed_when_runtime_is_dropped_right_after() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = sandbox.config();
        let path = token.clone();

        let guard = runtime
            .block_on(async move {
                GithubCredentialsHelper::install(path, &Secret::from(TOKEN), Some(config))
            })
            .unwrap();
        assert!(token.exists());

        drop(runtime);
        drop(guard);

        assert!(!token.exists());
        assert!(helpers(&sandbox.config()).is_empty());
    }

    #[test]
    fn token_file_is_private_from_creation() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&token), 0o600);
        assert_eq!(
            std::fs::read_to_string(&token).unwrap(),
            format!("https://x-access-token:{TOKEN}@github.com\n")
        );
        drop(guard);
    }

    #[test]
    fn existing_world_readable_file_is_restricted_before_writing() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");
        std::fs::write(&token, "stale contents that are longer than the token").unwrap();
        std::fs::set_permissions(&token, FilePermissions::from_mode(0o644)).unwrap();

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&token), 0o600);
        assert_eq!(
            std::fs::read_to_string(&token).unwrap(),
            format!("https://x-access-token:{TOKEN}@github.com\n")
        );
        drop(guard);
        assert!(!token.exists());
    }

    #[test]
    fn failed_git_command_is_an_error_and_leaves_no_token_file() {
        let malformed = "[credential\n";
        let sandbox = Sandbox::new(malformed);
        let token = sandbox.path("token");

        let error = sandbox
            .install(token.clone())
            .expect_err("a malformed config must fail");

        assert!(matches!(error, Error::GitCommand { .. }), "{error:?}");
        assert!(!error.to_string().contains(TOKEN));
        assert!(!token.exists());
        assert_eq!(
            std::fs::read_to_string(sandbox.config()).unwrap(),
            malformed
        );
    }

    #[test]
    fn path_with_space_is_quoted_for_the_shell() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("with space").join("token");

        let guard = sandbox.install(token.clone()).unwrap();

        // Git runs the helper through a shell, so this only works if the
        // path survives the shell.
        let output = Command::new("git")
            .args(["credential", "fill"])
            .env("GIT_CONFIG_GLOBAL", sandbox.config())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"protocol=https\nhost=github.com\n\n")?;
                child.wait_with_output()
            })
            .unwrap();
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("password={TOKEN}")),
            "git did not read the token: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );

        drop(guard);
        assert!(!token.exists());
        assert!(!sandbox.path("with space").exists());
    }

    #[test]
    fn missing_parent_directories_are_created_private_and_removed() {
        let sandbox = Sandbox::new("");
        let outer = sandbox.path("etc-like");
        let token = outer.join("octocat").join("credentials").join("1");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&outer), 0o700);
        assert_eq!(mode(&outer.join("octocat")), 0o700);
        assert_eq!(mode(&outer.join("octocat").join("credentials")), 0o700);
        assert_eq!(mode(&token), 0o600);
        drop(guard);

        assert!(!token.exists());
        assert!(!outer.exists());
        assert!(sandbox.dir.path().exists());
    }
}
