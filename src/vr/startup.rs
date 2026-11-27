//! Uninstall-only cleanup for legacy SteamVR startup manifest registrations.
use super::openvr::{self, ApplicationError, Applications, ConnectError, ConnectMode};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, TryLockError as MutexTryLockError,
    },
};

pub(super) const APP_KEY: &str = "ditovr.desktop";
const MANIFEST: &str = "ditovr.vrmanifest";
const PENDING: &str = "steamvr-startup-pending.json";
static OPERATION: Mutex<()> = Mutex::new(());
static PATH_MISMATCH_REPORTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnavailableReason {
    SteamVrNotInstalled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Unavailable(UnavailableReason),
    NotRegistered,
    SteamVrNotRunning,
    Error(String),
}

/// Synchronous, uninstall-only cleanup for the headless uninstaller.
pub fn unregister_for_uninstall() -> State {
    run_uninstall().unwrap_or_else(State::Error)
}

pub(super) fn startup_directory() -> Result<PathBuf, &'static str> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|local| local.join("DiToVR"))
        .ok_or("LOCALAPPDATA is missing or invalid")
}

/// Ensure a persistent Dashboard manifest without changing SteamVR's autolaunch preference.
/// The caller supplies the live session's Applications functions, never a second OpenVR session.
pub(super) fn ensure_registered(
    directory: &Path,
    executable: &Path,
    installed: bool,
    add: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let _operation = OPERATION
        .lock()
        .map_err(|_| "SteamVR startup lock poisoned")?;
    let exe = executable
        .to_str()
        .ok_or("Executable path is not Unicode")?;
    let manifest = directory.join(MANIFEST);
    let original = match fs::read(&manifest) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Cannot read SteamVR manifest: {error}")),
    };
    let existing = original
        .as_ref()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
    let current_path = existing
        .as_ref()
        .and_then(|value| value.get("applications"))
        .and_then(|apps| apps.as_array())
        .and_then(|apps| {
            apps.iter()
                .find(|app| app.get("app_key").and_then(|v| v.as_str()) == Some(APP_KEY))
        })
        .and_then(|app| app.get("binary_path_windows"))
        .and_then(|value| value.as_str());
    let changed = current_path != Some(exe);
    if installed && current_path.is_some() && changed {
        if !PATH_MISMATCH_REPORTED.swap(true, Ordering::Relaxed) {
            eprintln!("登録済み manifest のパスが現在の実行ファイルと異なります（再インストール・移動で更新）");
        }
        return Ok(());
    }
    if changed {
        let new_app = serde_json::json!({
            "app_key": APP_KEY, "launch_type": "binary", "binary_path_windows": exe,
            "is_dashboard_overlay": true,
            "strings": { "en_us": { "name": "DiToVR" }, "ja_jp": { "name": "DiToVR" } }
        });
        let mut document = existing
            .filter(|value| {
                value
                    .get("applications")
                    .and_then(|apps| apps.as_array())
                    .is_some()
            })
            .unwrap_or_else(|| serde_json::json!({ "source": "builtin", "applications": [] }));
        let apps = document
            .get_mut("applications")
            .and_then(|apps| apps.as_array_mut())
            .ok_or("Invalid SteamVR manifest applications")?;
        if let Some(app) = apps
            .iter_mut()
            .find(|app| app.get("app_key").and_then(|v| v.as_str()) == Some(APP_KEY))
            .and_then(|app| app.as_object_mut())
        {
            app.insert("binary_path_windows".into(), exe.into());
        } else {
            apps.push(new_app);
        }
        let contents = serde_json::to_vec_pretty(&document).map_err(|error| error.to_string())?;
        fs::create_dir_all(directory)
            .map_err(|error| format!("Cannot create SteamVR manifest directory: {error}"))?;
        crate::config::atomic_write(&manifest, &contents)
            .map_err(|error| format!("Cannot write SteamVR manifest: {error}"))?;
    }
    if changed || !installed {
        if let Err(error) = add(&manifest) {
            if changed {
                let rollback = match &original {
                    Some(bytes) => crate::config::atomic_write(&manifest, bytes),
                    None => remove_optional(&manifest),
                };
                if let Err(rollback_error) = rollback {
                    return Err(format!(
                        "{error}; manifest rollback failed: {rollback_error}"
                    ));
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

fn run_uninstall() -> Result<State, String> {
    if cfg!(test) {
        return Err("SteamVR startup operations are disabled in unit tests".into());
    }
    if !crate::system::has_unelevated_token() {
        return Err("SteamVR startup requires an unelevated user token".into());
    }
    let _operation = match OPERATION.try_lock() {
        Ok(lock) => lock,
        Err(MutexTryLockError::Poisoned(error)) => {
            eprintln!("Recovering poisoned SteamVR startup lock");
            OPERATION.clear_poison();
            error.into_inner()
        }
        Err(MutexTryLockError::WouldBlock) => {
            return Ok(State::Error("SteamVR startup worker is busy".into()));
        }
    };
    let startup = Startup::new(startup_directory()?);
    let _process_lock = startup
        .lock()
        .map_err(|_| "Cannot lock SteamVR startup files")?;
    Ok(startup
        .unregister(openvr::find_dll_for, openvr::connect)
        .unwrap_or_else(|reason| State::Error(reason.into())))
}

struct Startup {
    #[cfg(test)]
    directory: PathBuf,
    manifest: PathBuf,
    journal: PathBuf,
    lock_file: PathBuf,
}

impl Startup {
    fn new(directory: PathBuf) -> Self {
        Self {
            manifest: directory.join(MANIFEST),
            journal: directory.join(PENDING),
            lock_file: directory.with_extension("steamvr-startup.lock"),
            #[cfg(test)]
            directory,
        }
    }

    fn lock(&self) -> io::Result<File> {
        // Keep the lock beside the install directory so it survives uninstall.
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_file)?;
        // The headless uninstaller already has a deadline for the whole operation.
        file.lock()?;
        Ok(file)
    }

    fn unregister<A: Applications>(
        &self,
        locate: impl FnOnce(ConnectMode) -> Result<Option<PathBuf>, &'static str>,
        connect: impl FnOnce(&Path, ConnectMode) -> Result<A, ConnectError>,
    ) -> Result<State, &'static str> {
        let Some(dll) = locate(ConnectMode::Uninstall)? else {
            return Ok(State::Unavailable(UnavailableReason::SteamVrNotInstalled));
        };
        // Utility mode may be able to remove manifests without a running server during uninstall.
        let api = match connect(&dll, ConnectMode::Uninstall) {
            Ok(api) => api,
            Err(ConnectError::NotRunning) => return Ok(State::SteamVrNotRunning),
            Err(ConnectError::Failed(reason)) => return Ok(State::Error(reason)),
        };
        match self.remove_registration(&api) {
            Ok(state) => Ok(state),
            Err(error) => Ok(State::Error(error.to_string())),
        }
    }

    fn remove_registration(&self, api: &impl Applications) -> Result<State, ApplicationError> {
        if api.installed()? {
            ignore_missing(api.set_auto_launch(false))?;
        }
        ignore_missing(api.remove_manifest(&self.manifest))?;
        remove_optional(&self.manifest)
            .map_err(|_| ApplicationError::Local("Cannot remove SteamVR manifest"))?;
        remove_optional(&self.journal)
            .map_err(|_| ApplicationError::Local("Cannot clear SteamVR startup request"))?;
        Ok(State::NotRegistered)
    }
}

fn ignore_missing(result: Result<(), ApplicationError>) -> Result<(), ApplicationError> {
    match result {
        Err(ApplicationError::UnknownApplication | ApplicationError::NoManifest) => Ok(()),
        result => result,
    }
}

fn remove_optional(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests;
