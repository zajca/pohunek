//! The git the import jail runs: the host's own, from a place the jail can be
//! given whole.

// Rust guideline compliant 2026-12-23

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::firecracker::jail_error;
use crate::host::{bubblewrap_could_not_jail, jail_refusal};
use crate::jail::{Access, Bubblewrap, Jail, JailKeeper, Mount, Network, RunningJail, Source};
use crate::SandboxError;

/// Where distributions install git, tried before the `PATH`.
const SYSTEM_GIT: &str = "/usr/bin/git";
/// The store of Nix and Guix-like systems: programs and their libraries.
const NIX_STORE: &str = "/nix/store";
/// What a git outside the store needs to start.
const SYSTEM: [&str; 3] = ["/usr", "/lib", "/lib64"];
/// What a host without a usable git is told to do.
const REMEDY: &str = "Install git with the package manager of this system";

/// A git the jail can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitProgram {
    path: PathBuf,
}

impl GitProgram {
    /// The system's git, else the first one on `search_path`, whose real file
    /// lies below `/usr` or the Nix store.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`] naming what was found and the one
    /// step that fixes it.
    pub fn find(search_path: Option<&OsStr>) -> Result<Self, SandboxError> {
        let on_path = search_path
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file());
        Self::of(std::iter::once(PathBuf::from(SYSTEM_GIT)).chain(on_path))
    }

    /// The first of `candidates` the jail can be given.
    ///
    /// # Errors
    ///
    /// As [`GitProgram::find`].
    pub fn of(candidates: impl IntoIterator<Item = PathBuf>) -> Result<Self, SandboxError> {
        let mut elsewhere = None;
        for candidate in candidates {
            let Ok(real) = candidate.canonicalize() else {
                continue;
            };
            if real.is_file() && (real.starts_with("/usr") || real.starts_with(NIX_STORE)) {
                return Ok(Self { path: real });
            }
            elsewhere.get_or_insert(real);
        }
        Err(SandboxError::Unavailable {
            what: elsewhere.map_or_else(
                || "git is not installed".to_owned(),
                |real| {
                    format!(
                        "git at {} is below neither /usr nor {NIX_STORE}, so work cannot be taken out of a sandbox",
                        real.display()
                    )
                },
            ),
            remedy: REMEDY.to_owned(),
        })
    }

    /// The real path of the program, the same inside the jail.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What a jail shows so that the program runs: its directories and the
    /// null device git opens.
    pub(super) fn mounts(&self) -> Vec<Mount> {
        let store = self.path.starts_with(NIX_STORE).then_some(NIX_STORE);
        SYSTEM
            .into_iter()
            .chain(store)
            .filter(|path| Path::new(path).exists())
            .map(|path| (path, Access::ReadOnly))
            .chain([("/dev/null", Access::Device)])
            .map(|(path, access)| Mount {
                source: Source::Path(path.into()),
                inside: path.into(),
                access,
            })
            .collect()
    }

    /// Shows that the program starts in a jail like the import's, so a host
    /// where it cannot is refused before a session works on anything.
    ///
    /// `host_root` is the host's file system root.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError::Unavailable`]: with the step for the host when
    /// bubblewrap cannot make the jail, else with the one for git.
    pub fn check(&self, host_root: &Path, bubblewrap: &Bubblewrap) -> Result<(), SandboxError> {
        let no_jail = |why: &str| {
            let (what, remedy) = jail_refusal(host_root, &why.escape_debug().to_string());
            SandboxError::Unavailable { what, remedy }
        };
        let unusable = |why: String| SandboxError::Unavailable {
            what: format!("git does not run in the import jail: {why}"),
            remedy: REMEDY.to_owned(),
        };
        let jail = Jail {
            network: Network::Isolated,
            mounts: self.mounts(),
            program: self.path.clone(),
            args: vec!["--version".into()],
            keep_open: None,
            env: Vec::new(),
        };
        let mut command = jail
            .command(bubblewrap)
            .map_err(|error| jail_error(&error))?;
        command.stderr(Stdio::piped());
        let keeper = JailKeeper::new().map_err(|error| no_jail(&error.to_string()))?;
        let output = keeper
            .spawn(command)
            .and_then(RunningJail::wait_with_output)
            .map_err(|error| no_jail(&error.to_string()))?;
        if output.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        if bubblewrap_could_not_jail(said) {
            return Err(no_jail(said));
        }
        Err(unusable(said.escape_debug().to_string()))
    }
}
