use super::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
struct Mock {
    calls: RefCell<Vec<&'static str>>,
    installed: Cell<bool>,
    auto_launch: Cell<bool>,
}

impl Applications for &Mock {
    fn remove_manifest(&self, _path: &Path) -> Result<(), ApplicationError> {
        self.calls.borrow_mut().push("remove");
        self.installed.set(false);
        Ok(())
    }

    fn installed(&self) -> Result<bool, ApplicationError> {
        self.calls.borrow_mut().push("installed");
        Ok(self.installed.get())
    }

    fn set_auto_launch(&self, enabled: bool) -> Result<(), ApplicationError> {
        self.calls
            .borrow_mut()
            .push(if enabled { "enable" } else { "disable" });
        self.auto_launch.set(enabled);
        Ok(())
    }
}

struct Fixture(Startup);

#[test]
fn registration_does_not_modify_installed_manifest_when_path_changes() {
    let fixture = Fixture::new();
    let first = Path::new(r"C:\Program Files\DiToVR\DiToVR.exe");
    let next = Path::new(r"D:\DiToVR\DiToVR.exe");
    let calls = Cell::new(0);
    let add = |_: &Path| {
        calls.set(calls.get() + 1);
        Ok(())
    };
    ensure_registered(&fixture.0.directory, first, false, add).unwrap();
    assert_eq!(calls.get(), 1);
    let original = fs::read(&fixture.0.manifest).unwrap();
    ensure_registered(&fixture.0.directory, first, true, add).unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(fs::read(&fixture.0.manifest).unwrap(), original);
    ensure_registered(&fixture.0.directory, next, true, add).unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(fs::read(&fixture.0.manifest).unwrap(), original);
}

#[test]
fn registration_propagates_add_failure_and_repairs_invalid_manifest() {
    let fixture = Fixture::new();
    let executable = Path::new(r"C:\DiToVR\DiToVR.exe");
    let result = ensure_registered(&fixture.0.directory, executable, false, |_| {
        Err("add failed".into())
    });
    assert_eq!(result.unwrap_err(), "add failed");
    fs::write(&fixture.0.manifest, b"invalid").unwrap();
    assert!(
        ensure_registered(&fixture.0.directory, executable, false, |_| Err(
            "failed".into()
        ))
        .is_err()
    );
    assert_eq!(fs::read(&fixture.0.manifest).unwrap(), b"invalid");
    ensure_registered(&fixture.0.directory, executable, false, |_| Ok(())).unwrap();
    let repaired: serde_json::Value =
        serde_json::from_slice(&fs::read(&fixture.0.manifest).unwrap()).unwrap();
    assert_eq!(repaired["applications"][0]["app_key"], APP_KEY);
    fs::write(
        &fixture.0.manifest,
        br#"{"applications":[{"app_key":"other"}]}"#,
    )
    .unwrap();
    ensure_registered(&fixture.0.directory, executable, true, |_| Ok(())).unwrap();
    let repaired: serde_json::Value =
        serde_json::from_slice(&fs::read(&fixture.0.manifest).unwrap()).unwrap();
    assert_eq!(repaired["applications"][0]["app_key"], "other");
    assert_eq!(repaired["applications"][1]["app_key"], APP_KEY);
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("ditovr-startup-test-{}", uuid::Uuid::new_v4()));
        Self(Startup::new(root))
    }

    fn unregister(&self, api: Result<&Mock, ConnectError>) -> State {
        self.0
            .unregister(
                |mode| {
                    assert_eq!(mode, ConnectMode::Uninstall);
                    Ok(Some(self.0.directory.join("fake.dll")))
                },
                |_, mode| {
                    assert_eq!(mode, ConnectMode::Uninstall);
                    api
                },
            )
            .unwrap_or_else(|reason| State::Error(reason.into()))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0.lock_file);
        let _ = fs::remove_file(&self.0.manifest);
        let _ = fs::remove_file(&self.0.journal);
        let _ = fs::remove_dir(&self.0.directory);
    }
}

#[test]
fn uninstall_disables_auto_launch_removes_manifest_and_cleans_local_files() {
    let fixture = Fixture::new();
    let mock = Mock::default();
    mock.installed.set(true);
    mock.auto_launch.set(true);
    fs::create_dir_all(&fixture.0.directory).unwrap();
    fs::write(&fixture.0.manifest, b"{}").unwrap();
    fs::write(&fixture.0.journal, b"\"Register\"").unwrap();

    assert_eq!(fixture.unregister(Ok(&mock)), State::NotRegistered);
    assert_eq!(mock.calls.take(), ["installed", "disable", "remove"]);
    assert!(!mock.installed.get());
    assert!(!mock.auto_launch.get());
    assert!(!fixture.0.manifest.exists());
    assert!(!fixture.0.journal.exists());
}

#[test]
fn uninstall_skips_auto_launch_disable_when_not_installed_and_still_cleans_files() {
    let fixture = Fixture::new();
    let mock = Mock::default();
    fs::create_dir_all(&fixture.0.directory).unwrap();
    fs::write(&fixture.0.manifest, b"{}").unwrap();

    assert_eq!(fixture.unregister(Ok(&mock)), State::NotRegistered);
    assert_eq!(mock.calls.take(), ["installed", "remove"]);
    assert!(!fixture.0.manifest.exists());
}

#[test]
fn missing_steamvr_does_not_connect_or_create_registration_files() {
    let fixture = Fixture::new();
    let state = fixture.0.unregister::<&Mock>(
        |mode| {
            assert_eq!(mode, ConnectMode::Uninstall);
            Ok(None)
        },
        |_, _| panic!("must not connect"),
    );
    assert_eq!(
        state,
        Ok(State::Unavailable(UnavailableReason::SteamVrNotInstalled))
    );
    assert!(!fixture.0.directory.exists());
}

#[test]
fn offline_uninstall_with_missing_local_files_does_not_create_files() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.unregister(Err(ConnectError::NotRunning)),
        State::SteamVrNotRunning
    );
    assert!(!fixture.0.manifest.exists());
    assert!(!fixture.0.journal.exists());
    assert!(!fixture.0.directory.exists());
}

#[test]
fn uninstall_lock_serializes_access_beside_install_directory() -> io::Result<()> {
    let fixture = Fixture::new();
    let lock = fixture.0.lock()?;
    assert!(fixture.0.lock_file.is_file());
    let second = File::options()
        .read(true)
        .write(true)
        .open(&fixture.0.lock_file)?;
    assert!(second.try_lock().is_err());
    drop(lock);
    second.try_lock().expect("lock should be free after drop");
    Ok(())
}

#[test]
fn uninstaller_removes_lock_only_after_cleanup_and_outside_update_mode() {
    let script = include_str!("../../../desktop/installer/DiToVR.nsi");
    let section = script.split("Section \"Uninstall\"").nth(1).unwrap();
    let cleanup = section.find("--unregister-startup").unwrap();
    let guard = section[cleanup..].find("${If} $UpdateMode <> 1").unwrap() + cleanup;
    let deletion = section
        .find("Delete \"$LOCALAPPDATA\\DiToVR.steamvr-startup.lock\"")
        .unwrap();
    let end = section[guard..].find("${EndIf}").unwrap() + guard;
    assert!(cleanup < guard && guard < deletion && deletion < end);
}
