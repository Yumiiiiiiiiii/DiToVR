//! Minimal OpenVR Applications and Overlay ABI. See Valve's openvr_capi.h
//! (v2.12.14 / v2.15.6)
//! and openvr_api_public.cpp for the C entry points.
use super::overlay_present::{OverlayPresenter, OverlayRawTarget, PresentError};
use super::overlay_render::RgbaFrame;
use super::routing::OverlayReason;
use super::startup::APP_KEY;
use std::{
    borrow::Cow,
    ffi::{c_char, c_void, CStr, CString, OsString},
    fmt, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null_mut, NonNull},
    rc::Rc,
    sync::{Mutex, MutexGuard, TryLockError},
};

#[path = "d3d11_overlay.rs"]
mod d3d11_overlay;
#[path = "dashboard.rs"]
mod dashboard;
pub use dashboard::{DashboardEvent, DashboardEventSource, OpenVrDashboard};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, FARPROC, HMODULE, MAX_PATH},
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    },
    UI::Shell::{
        AssocQueryStringW, SHGetFolderPathW, ASSOCF_IS_PROTOCOL, ASSOCSTR_EXECUTABLE,
        CSIDL_PROGRAM_FILES, CSIDL_PROGRAM_FILESX86, SHGFP_TYPE_DEFAULT,
    },
};

const OVERLAY: i32 = 2;
const UTILITY: i32 = 4;
const NO_SERVER: i32 = 121;
const INTERFACE_NOT_FOUND: i32 = 105;
const INVALID_INTERFACE: i32 = 106;
const LEFT_HAND_ROLE: i32 = 1;
const RIGHT_HAND_ROLE: i32 = 2;
const QUIT_EVENT: u32 = 700;
const MAX_SYSTEM_EVENTS: usize = 64;
const RUNTIME_OVERRIDE: &str = "VR_OVERRIDE";
static SESSION: Mutex<()> = Mutex::new(());
const BIN: &str = if cfg!(target_pointer_width = "64") {
    "win64"
} else {
    "win32"
};
const CLIENT_DLL: &str = if cfg!(target_pointer_width = "64") {
    "vrclient_x64.dll"
} else {
    "vrclient.dll"
};

// The exported C++ implementation returns uint32_t; the disabled capi declaration differs.
type Init = unsafe extern "C" fn(*mut i32, i32) -> u32;
type Shutdown = unsafe extern "C" fn();
type GetInterface = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;
type Symbol = unsafe extern "system" fn() -> isize;
type AppCall = unsafe extern "system" fn(*const c_char) -> i32;
type AppFlag = unsafe extern "system" fn(*const c_char) -> u8;
type IdentifyApplication = unsafe extern "system" fn(u32, *const c_char) -> i32;

fn identify_installed(
    installed: AppFlag,
    identify: IdentifyApplication,
    key: &CStr,
) -> Result<bool, i32> {
    // SAFETY: callers supply functions from a live verified table and a NUL-terminated key.
    if unsafe { installed(key.as_ptr()) } == 0 {
        return Ok(false);
    }
    // Valve documents PID 0 as the current process.
    let code = unsafe { identify(0, key.as_ptr()) };
    if code == 0 {
        Ok(true)
    } else {
        Err(code)
    }
}

// Both supported versions have this identical prefix. Unused slots are pointer-sized only.
#[repr(C)]
struct ApplicationsTable {
    #[allow(dead_code)]
    add_manifest: Option<unsafe extern "system" fn(*const c_char, u8) -> i32>,
    remove_manifest: Option<AppCall>,
    installed: Option<AppFlag>,
    _before_identify: [FARPROC; 8],
    identify: Option<IdentifyApplication>,
    _after_identify: [FARPROC; 5],
    set_auto_launch: Option<unsafe extern "system" fn(*const c_char, u8) -> i32>,
    #[allow(dead_code)]
    auto_launch: Option<AppFlag>,
}

type ControllerIndex = unsafe extern "system" fn(i32) -> u32;
type PollSystemEvent = unsafe extern "system" fn(*mut dashboard::RawOverlayEvent, u32) -> u8;
type DeviceConnected = unsafe extern "system" fn(u32) -> u8;
type AcknowledgeQuit = unsafe extern "system" fn();

// IVRSystem_026 adds one slot before controller lookup and two before quit acknowledgement.
#[repr(C)]
struct SystemTable<const BEFORE_CONTROLLER: usize, const BEFORE_ACK: usize> {
    _before_controller: [FARPROC; BEFORE_CONTROLLER],
    controller: Option<ControllerIndex>,
    _before_connected: [FARPROC; 2],
    connected: Option<DeviceConnected>,
    _before_poll: [FARPROC; 8],
    poll: Option<PollSystemEvent>,
    _before_ack: [FARPROC; BEFORE_ACK],
    acknowledge: Option<AcknowledgeQuit>,
}

#[derive(Clone, Copy)]
struct SystemCalls {
    controller: ControllerIndex,
    connected: DeviceConnected,
    poll: PollSystemEvent,
    acknowledge: AcknowledgeQuit,
}

impl SystemCalls {
    fn from_table<const BEFORE_CONTROLLER: usize, const BEFORE_ACK: usize>(
        session: &Session,
        version: &CStr,
    ) -> Option<Self> {
        let (table, error) = session.interface(version);
        let table = NonNull::<SystemTable<BEFORE_CONTROLLER, BEFORE_ACK>>::new(table.cast())
            .filter(|_| error == 0)?;
        // SAFETY: callers pair the pinned IVRSystem version with its table layout. The session owns the table.
        let table = unsafe { table.as_ref() };
        Some(Self {
            controller: table.controller?,
            connected: table.connected?,
            poll: table.poll?,
            acknowledge: table.acknowledge?,
        })
    }

    fn quit_requested(&self) -> bool {
        for _ in 0..MAX_SYSTEM_EVENTS {
            let mut event = std::mem::MaybeUninit::<dashboard::RawOverlayEvent>::zeroed();
            // SAFETY: the live system owns this function and the event buffer has the Windows VREvent_t layout.
            if unsafe { (self.poll)(event.as_mut_ptr(), std::mem::size_of_val(&event) as u32) } == 0
            {
                break;
            }
            // SAFETY: the buffer started zeroed and VREvent_t's fields accept every bit pattern.
            if unsafe { event.assume_init() }.kind == QUIT_EVENT {
                // SAFETY: the live system delivered VREvent_Quit. The owner will now drop the session.
                unsafe { (self.acknowledge)() };
                return true;
            }
        }
        false
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ApplicationError {
    NoManifest,
    UnknownApplication,
    Call(&'static str, i32),
    Local(&'static str),
}

impl fmt::Display for ApplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoManifest => f.write_str("OpenVR reported NoManifest"),
            Self::UnknownApplication => f.write_str("OpenVR reported UnknownApplication"),
            Self::Call(name, code) => write!(f, "OpenVR {name} failed ({code})"),
            Self::Local(reason) => f.write_str(reason),
        }
    }
}

pub(super) enum ConnectError {
    NotRunning,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConnectMode {
    Normal,
    Uninstall,
}

pub(super) trait Applications {
    fn remove_manifest(&self, path: &Path) -> Result<(), ApplicationError>;
    fn installed(&self) -> Result<bool, ApplicationError>;
    fn set_auto_launch(&self, enabled: bool) -> Result<(), ApplicationError>;
}

pub(super) fn find_dll() -> Result<Option<PathBuf>, &'static str> {
    find_dll_for(ConnectMode::Normal)
}

pub(super) fn find_dll_for(mode: ConnectMode) -> Result<Option<PathBuf>, &'static str> {
    // Unit tests must not inspect the user's SteamVR installation or registry.
    if cfg!(test) {
        return Ok(None);
    }
    let defaults = [CSIDL_PROGRAM_FILESX86, CSIDL_PROGRAM_FILES]
        .into_iter()
        .filter_map(default_program_files)
        .map(|path| path.join(r"Steam\steamapps\common\SteamVR"));
    let mut user_roots = Vec::new();
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| is_drive_absolute(p))
        {
            use std::io::Read as _;
            let paths = local.join("openvr/openvrpaths.vrpath");
            if let Ok(file) = std::fs::File::open(paths) {
                let mut bytes = Vec::new();
                if file.take(64 * 1024).read_to_end(&mut bytes).is_ok() {
                    #[derive(serde::Deserialize)]
                    struct RuntimePaths {
                        runtime: Vec<PathBuf>,
                    }
                    if let Ok(paths) = serde_json::from_slice::<RuntimePaths>(&bytes) {
                        user_roots.extend(paths.runtime);
                    }
                }
            }
        }
        if let Some(steam) = registered_steam_directory() {
            user_roots.push(steam.join("steamapps/common/SteamVR"));
        }
    }
    find_from_sources(mode, user_roots, defaults, verified_dll)
}

fn find_from_sources(
    _mode: ConnectMode,
    user_roots: impl IntoIterator<Item = PathBuf>,
    defaults: impl IntoIterator<Item = PathBuf>,
    probe: impl Fn(&Path) -> io::Result<Option<PathBuf>>,
) -> Result<Option<PathBuf>, &'static str> {
    find_in(user_roots.into_iter().chain(defaults), probe)
}

fn registered_steam_directory() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let mut chars = buffer.len() as u32;
    // SAFETY: the protocol is terminated and the output buffer holds chars UTF-16 units.
    let result = unsafe {
        AssocQueryStringW(
            ASSOCF_IS_PROTOCOL,
            ASSOCSTR_EXECUTABLE,
            windows_sys::w!("steam"),
            std::ptr::null(),
            buffer.as_mut_ptr(),
            &mut chars,
        )
    };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|&ch| ch == 0)?;
    let exe = PathBuf::from(OsString::from_wide(&buffer[..end]));
    if !is_drive_absolute(&exe)
        || !exe.file_name()?.eq_ignore_ascii_case("steam.exe")
        || !is_plain_file(&exe).ok()?
    {
        return None;
    }
    exe.parent().map(Path::to_path_buf)
}

fn find_in(
    roots: impl IntoIterator<Item = PathBuf>,
    probe: impl Fn(&Path) -> io::Result<Option<PathBuf>>,
) -> Result<Option<PathBuf>, &'static str> {
    let mut first_error = None;
    for root in roots {
        if !is_drive_absolute(&root) {
            continue;
        }
        let candidate = root.join("bin").join(BIN).join("openvr_api.dll");
        match probe(&candidate) {
            Ok(Some(dll)) => return Ok(Some(dll)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err("Unsafe SteamVR client DLL");
            }
            Err(_) => {
                first_error.get_or_insert("Cannot inspect SteamVR installation");
            }
        }
    }
    first_error.map_or(Ok(None), Err)
}

fn is_drive_absolute(path: &Path) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

fn loader_path(path: &Path) -> Option<Cow<'_, Path>> {
    if !path.is_absolute() {
        return None;
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(_) => Some(Cow::Borrowed(path)),
        Prefix::VerbatimDisk(_) => {
            let wide: Vec<_> = path.as_os_str().encode_wide().skip(4).collect();
            Some(Cow::Owned(PathBuf::from(OsString::from_wide(&wide))))
        }
        _ => None,
    }
}

fn is_plain_dll(dll: &Path) -> io::Result<bool> {
    // Check from the drive root down so a junction cannot redirect a subsequent probe.
    let parents: Vec<_> = dll.ancestors().skip(1).collect();
    for parent in parents.into_iter().rev() {
        let metadata = parent.symlink_metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(false);
        }
    }
    is_plain_file(dll)
}

fn is_plain_file(path: &Path) -> io::Result<bool> {
    let metadata = path.symlink_metadata()?;
    Ok(metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}

fn verified_dll(dll: &Path) -> io::Result<Option<PathBuf>> {
    if is_drive_absolute(dll) && is_plain_dll(dll)? && verified_client(dll)?.is_some() {
        return Ok(Some(dll.to_path_buf()));
    }
    Ok(None)
}

fn verified_client(dll: &Path) -> io::Result<Option<PathBuf>> {
    verified_client_with(dll, is_plain_file)
}

fn load_verified_client<T>(
    dll: &Path,
    load: impl FnOnce(&Path) -> Result<T, ConnectError>,
) -> Result<T, ConnectError> {
    let client = if is_drive_absolute(dll) && is_plain_dll(dll).unwrap_or(false) {
        verified_client(dll).ok().flatten()
    } else {
        None
    }
    .ok_or_else(|| ConnectError::Failed("Cannot verify OpenVR DLL files".into()))?;
    load(&client)
}

fn verified_client_with(
    dll: &Path,
    probe: impl Fn(&Path) -> io::Result<bool>,
) -> io::Result<Option<PathBuf>> {
    let Some(directory) = dll.parent() else {
        return Ok(None);
    };
    let Some(parent) = directory.parent() else {
        return Ok(None);
    };
    let mut selected = None;
    // OpenVR may load either location, so reject any unsafe existing candidate.
    for candidate in [directory.join(CLIENT_DLL), parent.join(CLIENT_DLL)] {
        match probe(&candidate) {
            Ok(true) => {
                if selected.is_none() {
                    selected = Some(candidate);
                }
            }
            Ok(false) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(selected)
}

fn default_program_files(folder: u32) -> Option<PathBuf> {
    let mut buffer = [0u16; MAX_PATH as usize];
    // SAFETY: SHGetFolderPathW receives a MAX_PATH buffer and no creation flag.
    let result = unsafe {
        SHGetFolderPathW(
            null_mut(),
            folder as i32,
            null_mut(),
            SHGFP_TYPE_DEFAULT as u32,
            buffer.as_mut_ptr(),
        )
    };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|&ch| ch == 0)?;
    Some(PathBuf::from(OsString::from_wide(&buffer[..end])))
}

struct Library(NonNull<c_void>);

#[cfg(test)]
static TEST_DLL_LOAD_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Library {
    fn load(path: &Path) -> Result<Self, ConnectError> {
        #[cfg(test)]
        TEST_DLL_LOAD_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if cfg!(test) {
            return Err(ConnectError::Failed(
                "OpenVR DLL loading is disabled in unit tests".into(),
            ));
        }
        let path = loader_path(path).ok_or_else(|| {
            ConnectError::Failed("OpenVR DLL path is not an absolute drive path".into())
        })?;
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(ConnectError::Failed("OpenVR DLL path contains NUL".into()));
        }
        wide.push(0);
        // SAFETY: this is an absolute, NUL-terminated SteamVR DLL path.
        let module: HMODULE = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        NonNull::new(module).map(Self).ok_or_else(|| {
            ConnectError::Failed(format!(
                "Cannot load OpenVR DLL ({})",
                io::Error::last_os_error()
            ))
        })
    }

    fn symbol(&self, name: &CStr) -> Result<Symbol, ConnectError> {
        // SAFETY: the module is alive and name is NUL-terminated.
        unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr().cast()) }.ok_or_else(|| {
            ConnectError::Failed(format!(
                "OpenVR export missing ({})",
                name.to_string_lossy()
            ))
        })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this instance owns the reference returned by LoadLibraryExW.
        unsafe { FreeLibrary(self.0.as_ptr()) };
    }
}

struct Session {
    get_interface: GetInterface,
    shutdown: Shutdown,
    _library: Library,
    _client: Library,
    _lock: MutexGuard<'static, ()>,
}

impl Session {
    fn open(path: &Path, application_type: i32) -> Result<Self, ConnectError> {
        // Defense in depth: tests using the real connector can never load a DLL.
        if cfg!(test) {
            return Err(ConnectError::Failed(
                "OpenVR is disabled in unit tests".into(),
            ));
        }
        // VR_InitInternal, VR_ShutdownInternal and VR_OVERRIDE are process-wide.
        let lock = match SESSION.try_lock() {
            Ok(lock) => lock,
            Err(TryLockError::Poisoned(error)) => {
                eprintln!("Recovering poisoned OpenVR session lock");
                SESSION.clear_poison();
                error.into_inner()
            }
            Err(TryLockError::WouldBlock) => {
                return Err(ConnectError::Failed("OpenVR session is busy".into()))
            }
        };
        let runtime = path.ancestors().nth(3).ok_or_else(|| {
            ConnectError::Failed("Cannot locate the verified SteamVR runtime directory".into())
        })?;
        let client = load_verified_client(path, Library::load)?;
        let library = Library::load(path)?;
        // SAFETY: these named exports have the SDK's C signatures.
        let (init, shutdown, get_interface) = unsafe {
            (
                std::mem::transmute::<Symbol, Init>(library.symbol(c"VR_InitInternal")?),
                std::mem::transmute::<Symbol, Shutdown>(library.symbol(c"VR_ShutdownInternal")?),
                std::mem::transmute::<Symbol, GetInterface>(
                    library.symbol(c"VR_GetGenericInterface")?,
                ),
            )
        };
        let mut error = 0;
        // SAFETY: error is writable and callers pass a Valve EVRApplicationType value.
        {
            let _runtime_override = RuntimeOverride::set(runtime);
            unsafe { init(&mut error, application_type) };
        }
        match error {
            0 => Ok(Self {
                get_interface,
                shutdown,
                _library: library,
                _client: client,
                _lock: lock,
            }),
            NO_SERVER => Err(ConnectError::NotRunning),
            _ => Err(ConnectError::Failed(format!(
                "OpenVR initialization failed ({error})"
            ))),
        }
    }

    fn interface(&self, version: &CStr) -> (*mut c_void, i32) {
        let mut error = 0;
        // SAFETY: the session is live, the version is NUL-terminated and error is writable.
        let table = unsafe { (self.get_interface)(version.as_ptr(), &mut error) };
        (table, error)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: this session initialized OpenVR and still owns the library.
        unsafe { (self.shutdown)() };
    }
}

struct RuntimeOverride(Option<OsString>);

impl RuntimeOverride {
    fn set(runtime: &Path) -> Self {
        let previous = std::env::var_os(RUNTIME_OVERRIDE);
        std::env::set_var(RUNTIME_OVERRIDE, runtime);
        Self(previous)
    }
}

impl Drop for RuntimeOverride {
    fn drop(&mut self) {
        if let Some(previous) = &self.0 {
            std::env::set_var(RUNTIME_OVERRIDE, previous);
        } else {
            std::env::remove_var(RUNTIME_OVERRIDE);
        }
    }
}

struct OpenVr {
    table: NonNull<ApplicationsTable>,
    _session: Session,
    app_key: CString,
}

pub(super) fn connect(path: &Path, mode: ConnectMode) -> Result<impl Applications, ConnectError> {
    if cfg!(test) {
        return Err(ConnectError::Failed(
            "OpenVR is disabled in unit tests".into(),
        ));
    }
    if mode != ConnectMode::Uninstall && crate::system::steamvr_process_running() == Some(false) {
        return Err(ConnectError::NotRunning);
    }
    let session = Session::open(path, UTILITY)?;
    for version in [
        c"FnTable:IVRApplications_008",
        c"FnTable:IVRApplications_007",
    ] {
        let (table, error) = session.interface(version);
        if matches!(error, INTERFACE_NOT_FOUND | INVALID_INTERFACE) {
            continue;
        }
        if error != 0 {
            return Err(ConnectError::Failed(format!(
                "OpenVR Applications interface failed ({error})"
            )));
        }
        if let Some(table) = NonNull::new(table.cast()) {
            let app_key = CString::new(APP_KEY)
                .map_err(|_| ConnectError::Failed("Invalid OpenVR application key".into()))?;
            return Ok(OpenVr {
                table,
                _session: session,
                app_key,
            });
        }
    }
    Err(ConnectError::Failed(
        "OpenVR Applications interface unavailable".into(),
    ))
}

impl OpenVr {
    fn table(&self) -> &ApplicationsTable {
        // SAFETY: the requested table version uses this prefix and the session keeps it alive.
        unsafe { self.table.as_ref() }
    }
}

impl Applications for OpenVr {
    fn remove_manifest(&self, path: &Path) -> Result<(), ApplicationError> {
        let path = manifest_path(path)?;
        let remove = self.table().remove_manifest.ok_or(MISSING_FUNCTION)?;
        // SAFETY: path stays alive for the call.
        result("RemoveApplicationManifest", unsafe {
            remove(path.as_ptr())
        })
    }

    fn installed(&self) -> Result<bool, ApplicationError> {
        let installed = self.table().installed.ok_or(MISSING_FUNCTION)?;
        // SAFETY: the application key stays alive for the call.
        Ok(unsafe { installed(self.app_key.as_ptr()) } != 0)
    }

    fn set_auto_launch(&self, enabled: bool) -> Result<(), ApplicationError> {
        let set = self.table().set_auto_launch.ok_or(MISSING_FUNCTION)?;
        // SAFETY: the application key stays alive for the call and the flag is 0 or 1.
        result("SetApplicationAutoLaunch", unsafe {
            set(self.app_key.as_ptr(), u8::from(enabled))
        })
    }
}

const MISSING_FUNCTION: ApplicationError = ApplicationError::Local("OpenVR function unavailable");

const OVERLAY_VERSION: &CStr = c"FnTable:IVROverlay_028";
// DiToVR's upload ceiling. The SDK does not specify the numeric SetOverlayRaw limit.
const MAX_RAW_WIDTH: u32 = 1920;
const MAX_RAW_HEIGHT: u32 = 1080;
const RGBA_BYTES: u32 = 4;

type HandleCall = unsafe extern "system" fn(u64) -> i32;
type FloatCall = unsafe extern "system" fn(u64, f32) -> i32;
type CreateOverlay = unsafe extern "system" fn(*const c_char, *const c_char, *mut u64) -> i32;
type FindOverlay = unsafe extern "system" fn(*const c_char, *mut u64) -> i32;
type SetOverlayRaw = unsafe extern "system" fn(u64, *mut c_void, u32, u32, u32) -> i32;

#[repr(C)]
struct OverlayTexture {
    handle: *mut c_void,
    kind: i32,
    color_space: i32,
}

type SetOverlayTexture = unsafe extern "system" fn(u64, *const OverlayTexture) -> i32;
type GetOverlayTexture = unsafe extern "system" fn(
    u64,
    *mut *mut c_void,
    *mut c_void,
    *mut u32,
    *mut u32,
    *mut u32,
    *mut i32,
    *mut i32,
    *mut c_void,
) -> i32;
type ReleaseNativeOverlayHandle = unsafe extern "system" fn(u64, *mut c_void) -> i32;

#[repr(C)]
struct Matrix34 {
    rows: [[f32; 4]; 3],
}

// Prefix of Valve's IVROverlay_028 C table, through IsActiveDashboardOverlay.
// The unused slots are never called.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct OverlayTable {
    find: Option<FindOverlay>,
    create: Option<CreateOverlay>,
    _create_subview: FARPROC,
    destroy: Option<HandleCall>,
    _before_flag: [FARPROC; 7],
    set_flag: Option<unsafe extern "system" fn(u64, i32, bool) -> i32>,
    _before_alpha: [FARPROC; 4],
    alpha: Option<FloatCall>,
    _before_sort_order: [FARPROC; 3],
    set_sort_order: Option<unsafe extern "system" fn(u64, u32) -> i32>,
    _get_sort_order: FARPROC,
    width: Option<FloatCall>,
    _before_absolute: [FARPROC; 10],
    absolute: Option<unsafe extern "system" fn(u64, i32, *mut Matrix34) -> i32>,
    _get_absolute: FARPROC,
    relative: Option<unsafe extern "system" fn(u64, u32, *mut Matrix34) -> i32>,
    _before_transform_cursor: [FARPROC; 3],
    set_transform_cursor: Option<unsafe extern "system" fn(u64, *const [f32; 2]) -> i32>,
    _before_show: [FARPROC; 3],
    show: Option<HandleCall>,
    hide: Option<HandleCall>,
    _before_poll: [FARPROC; 3],
    poll_event: Option<dashboard::PollOverlayEvent>,
    _get_input_method: FARPROC,
    set_input_method: Option<unsafe extern "system" fn(u64, i32) -> i32>,
    _get_mouse_scale: FARPROC,
    set_mouse_scale: Option<unsafe extern "system" fn(u64, *const [f32; 2]) -> i32>,
    _before_cursor: [FARPROC; 4],
    set_cursor: Option<unsafe extern "system" fn(u64, u64) -> i32>,
    set_cursor_position_override: Option<unsafe extern "system" fn(u64, *const [f32; 2]) -> i32>,
    clear_cursor_position_override: Option<HandleCall>,
    set_texture: Option<SetOverlayTexture>,
    clear_texture: Option<HandleCall>,
    raw: Option<SetOverlayRaw>,
    _from_file: FARPROC,
    get_texture: Option<GetOverlayTexture>,
    release_native: Option<ReleaseNativeOverlayHandle>,
    _get_texture_size: FARPROC,
    create_dashboard: Option<dashboard::CreateDashboard>,
    _is_dashboard_visible: FARPROC,
    is_active_dashboard: Option<unsafe extern "system" fn(u64) -> u8>,
}

/// Tracking space for an absolute overlay transform.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackingOrigin {
    Seated = 0,
    Standing = 1,
    RawAndUncalibrated = 2,
}

/// A row-major 3×4 transform, with translation in meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OverlayTransform {
    TrackedDeviceRelative {
        device_index: u32,
        matrix: [[f32; 4]; 3],
    },
    Absolute {
        origin: TrackingOrigin,
        matrix: [[f32; 4]; 3],
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum OverlayError {
    Connection(String),
    MissingFunction(&'static str),
    InvalidInput(&'static str),
    InvalidHandle,
    Call(&'static str, i32),
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(reason) => f.write_str(reason),
            Self::MissingFunction(name) => write!(f, "OpenVR function unavailable ({name})"),
            Self::InvalidInput(reason) => f.write_str(reason),
            Self::InvalidHandle => f.write_str("OpenVR returned an invalid overlay handle"),
            Self::Call(name, code) => write!(f, "OpenVR {name} failed ({code})"),
        }
    }
}

impl std::error::Error for OverlayError {}

fn overlay_result(name: &'static str, code: i32) -> Result<(), OverlayError> {
    if code == 0 {
        Ok(())
    } else {
        Err(OverlayError::Call(name, code))
    }
}

struct OverlayHandle {
    handle: u64,
    table: OverlayTable,
    destroy: HandleCall,
}

impl OverlayHandle {
    /// Informational probe only: SteamVR keeps a closed app's Dashboard overlay alive across
    /// restarts, and duplicate DiToVR instances are already prevented by the host's
    /// single-instance mutex. Log when a leftover overlay from a previous process is present,
    /// never take ownership or destroy it, and never reject overlay creation.
    fn log_existing_key(table: &OverlayTable, key: &CStr) {
        let Some(find) = table.find else {
            return;
        };
        let mut existing = 0;
        // SAFETY: key is NUL-terminated and existing is writable. Never take ownership.
        let code = unsafe { find(key.as_ptr(), &mut existing) };
        let key_name = key.to_string_lossy();
        if code == 0 {
            eprintln!(
                "OpenVR overlay key '{key_name}' still exists from a previous process; proceeding to recreate"
            );
        }
        super::overlay_trace::log(|| {
            format!("FindOverlay key={key_name} result={code} existing_handle={existing}")
        });
    }

    fn create(table: OverlayTable) -> Result<Self, OverlayError> {
        Self::create_with_key(table, c"ditovr.desktop.notification", c"DiToVR")
    }

    fn create_with_key(
        table: OverlayTable,
        key: &CStr,
        friendly_name: &CStr,
    ) -> Result<Self, OverlayError> {
        // Duplicate DiToVR instances are prevented by the single-instance mutex, so another
        // live process is not expected to own this key. Probe for informational logging only
        // and call CreateOverlay directly so recreation is never blocked.
        Self::log_existing_key(&table, key);
        let destroy = table
            .destroy
            .ok_or(OverlayError::MissingFunction("DestroyOverlay"))?;
        let create = table
            .create
            .ok_or(OverlayError::MissingFunction("CreateOverlay"))?;
        let mut handle = 0;
        // SAFETY: both strings are NUL-terminated inputs and handle is writable.
        let started = super::overlay_trace::start();
        let code = unsafe { create(key.as_ptr(), friendly_name.as_ptr(), &mut handle) };
        let key_name = key.to_string_lossy();
        super::overlay_trace::log(|| {
            format!(
                "CreateOverlay key={key_name} result={code} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        overlay_result("CreateOverlay", code)?;
        if handle == 0 {
            return Err(OverlayError::InvalidHandle);
        }
        Ok(Self {
            handle,
            table,
            destroy,
        })
    }

    fn set_sort_order(&self, sort_order: u32) -> Result<(), OverlayError> {
        let name = "SetOverlaySortOrder";
        let call = self
            .table
            .set_sort_order
            .ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and overlay handle are live for this call.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe { call(self.handle, sort_order) });
        super::overlay_trace::log(|| {
            format!(
                "{name} value={sort_order} result={result:?} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    fn set_transform_cursor(&self, hotspot: [f32; 2]) -> Result<(), OverlayError> {
        if !hotspot.into_iter().all(f32::is_finite) {
            return Err(OverlayError::InvalidInput(
                "Cursor hotspot coordinates must be finite",
            ));
        }
        let name = "SetOverlayTransformCursor";
        let call = self
            .table
            .set_transform_cursor
            .ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and cursor handle are live and hotspot has HmdVector2_t layout.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe { call(self.handle, &hotspot) });
        super::overlay_trace::log(|| {
            format!(
                "{name} hotspot=[{:.3},{:.3}] result={result:?} elapsed_us={}",
                hotspot[0],
                hotspot[1],
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    fn set_cursor(&self, cursor_handle: u64) -> Result<(), OverlayError> {
        let name = "SetOverlayCursor";
        let call = self
            .table
            .set_cursor
            .ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and panel handle are live; 0 clears the custom cursor.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe { call(self.handle, cursor_handle) });
        super::overlay_trace::log(|| {
            format!(
                "{name} cursor={cursor_handle} result={result:?} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    fn set_cursor_position_override(&self, position: [f32; 2]) -> Result<(), OverlayError> {
        if !position.into_iter().all(f32::is_finite) {
            return Err(OverlayError::InvalidInput(
                "Cursor position coordinates must be finite",
            ));
        }
        let name = "SetOverlayCursorPositionOverride";
        let call = self
            .table
            .set_cursor_position_override
            .ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and panel handle are live and position has HmdVector2_t layout.
        overlay_result(name, unsafe { call(self.handle, &position) })
    }

    fn clear_cursor_position_override(&self) -> Result<(), OverlayError> {
        let name = "ClearOverlayCursorPositionOverride";
        let call = self
            .table
            .clear_cursor_position_override
            .ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and panel handle are live for this call.
        overlay_result(name, unsafe { call(self.handle) })
    }

    fn set_width(&self, meters: f32) -> Result<(), OverlayError> {
        if !meters.is_finite() || meters <= 0.0 {
            return Err(OverlayError::InvalidInput(
                "Overlay width must be positive and finite",
            ));
        }
        self.set_float("SetOverlayWidthInMeters", self.table.width, meters)
    }

    fn set_float(
        &self,
        name: &'static str,
        call: Option<FloatCall>,
        value: f32,
    ) -> Result<(), OverlayError> {
        let call = call.ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and overlay handle are live for this call.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe { call(self.handle, value) });
        super::overlay_trace::log(|| {
            format!(
                "{name} value={value} result={result:?} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    fn set_transform(&self, transform: OverlayTransform) -> Result<(), OverlayError> {
        let (OverlayTransform::TrackedDeviceRelative { matrix, .. }
        | OverlayTransform::Absolute { matrix, .. }) = transform;
        if !matrix.iter().flatten().all(|value| value.is_finite()) {
            return Err(OverlayError::InvalidInput(
                "Overlay transform must be finite",
            ));
        }
        let mut matrix = Matrix34 { rows: matrix };
        match transform {
            OverlayTransform::TrackedDeviceRelative { device_index, .. } => {
                let name = "SetOverlayTransformTrackedDeviceRelative";
                let call = self
                    .table
                    .relative
                    .ok_or(OverlayError::MissingFunction(name))?;
                // SAFETY: the session and handle are live and matrix has HmdMatrix34_t layout.
                let started = super::overlay_trace::start();
                let result = overlay_result(name, unsafe {
                    call(self.handle, device_index, &mut matrix)
                });
                super::overlay_trace::log(|| {
                    format!(
                        "{name} result={result:?} elapsed_us={}",
                        super::overlay_trace::elapsed(started)
                    )
                });
                result
            }
            OverlayTransform::Absolute { origin, .. } => {
                let name = "SetOverlayTransformAbsolute";
                let call = self
                    .table
                    .absolute
                    .ok_or(OverlayError::MissingFunction(name))?;
                // SAFETY: the session and handle are live and matrix has HmdMatrix34_t layout.
                let started = super::overlay_trace::start();
                let result = overlay_result(name, unsafe {
                    call(self.handle, origin as i32, &mut matrix)
                });
                super::overlay_trace::log(|| {
                    format!(
                        "{name} result={result:?} elapsed_us={}",
                        super::overlay_trace::elapsed(started)
                    )
                });
                result
            }
        }
    }

    fn set_visible(&self, visible: bool) -> Result<(), OverlayError> {
        let (name, call) = if visible {
            ("ShowOverlay", self.table.show)
        } else {
            ("HideOverlay", self.table.hide)
        };
        let call = call.ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the owning session and overlay handle are live for this call.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe { call(self.handle) });
        super::overlay_trace::log(|| {
            format!(
                "{name} result={result:?} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }
}

impl Drop for OverlayHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was created by this session, which outlives this field.
        let started = super::overlay_trace::start();
        let code = unsafe { (self.destroy)(self.handle) };
        super::overlay_trace::log(|| {
            format!(
                "DestroyOverlay result={code} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
    }
}

impl OverlayRawTarget for OverlayHandle {
    type Error = OverlayError;

    fn set_overlay_raw(&mut self, frame: &RgbaFrame) -> Result<(), Self::Error> {
        self.upload_rgba(frame.width(), frame.height(), frame.pixels())
    }
}

impl OverlayHandle {
    fn upload_rgba(&self, width: u32, height: u32, pixels: &[u8]) -> Result<(), OverlayError> {
        if !(1..=MAX_RAW_WIDTH).contains(&width) || !(1..=MAX_RAW_HEIGHT).contains(&height) {
            return Err(OverlayError::InvalidInput(
                "Overlay texture dimensions are out of range",
            ));
        }
        if pixels.len() != (width * height * RGBA_BYTES) as usize {
            return Err(OverlayError::InvalidInput(
                "Overlay texture must be tightly packed RGBA8",
            ));
        }
        let name = "SetOverlayRaw";
        let call = self.table.raw.ok_or(OverlayError::MissingFunction(name))?;
        // SAFETY: the SDK reads this input buffer during the call. It contains width ×
        // height straight-alpha RGBA pixels in byte order R, G, B, A.
        let started = super::overlay_trace::start();
        let result = overlay_result(name, unsafe {
            call(
                self.handle,
                pixels.as_ptr().cast_mut().cast(),
                width,
                height,
                RGBA_BYTES,
            )
        });
        super::overlay_trace::log(|| {
            format!(
                "{name} {width}x{height} result={result:?} elapsed_us={}",
                super::overlay_trace::elapsed(started)
            )
        });
        result
    }
}

/// One live OpenVR session, independent of either overlay handle.
pub(super) struct OpenVrSession {
    session: Rc<Session>,
    table: OverlayTable,
    system: SystemCalls,
}

impl OpenVrSession {
    pub(super) fn connect() -> Result<Self, OverlayReason> {
        let started = super::overlay_trace::start();
        let result = (|| {
            if !overlay_start_allowed().map_err(|_| OverlayReason::NativeInitializationFailed)? {
                return Err(OverlayReason::SteamVrUnavailable);
            }
            let path = find_dll()
                .map_err(|_| OverlayReason::NativeInitializationFailed)?
                .ok_or(OverlayReason::DllMissing)?;
            let (session, table) = open_overlay_session_at(&path)
                .map_err(|_| OverlayReason::NativeInitializationFailed)?
                .ok_or(OverlayReason::SteamVrUnavailable)?;
            let system = SystemCalls::from_table::<18, 16>(&session, c"FnTable:IVRSystem_026")
                .or_else(|| SystemCalls::from_table::<17, 14>(&session, c"FnTable:IVRSystem_023"))
                .ok_or(OverlayReason::NativeInitializationFailed)?;
            Ok(Self {
                session,
                table,
                system,
            })
        })();
        super::overlay_trace::log(|| match &result {
            Ok(_) => format!(
                "OpenVrSession::connect result=ok elapsed_us={}",
                super::overlay_trace::elapsed(started)
            ),
            Err(reason) => format!(
                "OpenVrSession::connect result=err({reason:?}) elapsed_us={}",
                super::overlay_trace::elapsed(started)
            ),
        });
        result
    }

    /// Poll `IVRSystem` for `VREvent_Quit` and acknowledge it immediately.
    /// When this returns `true`, the owner must drop all overlay handles and this session
    /// so `VR_ShutdownInternal` runs promptly.
    pub(super) fn quit_requested(&self) -> bool {
        self.system.quit_requested()
    }

    pub(super) fn steamvr_process_running(&self) -> Option<bool> {
        // Unit tests must not inspect real host processes.
        if cfg!(test) {
            return Some(false);
        }
        crate::system::steamvr_process_running()
    }

    /// Identify only an already-registered application, using the verified 008 table.
    pub(super) fn identify_registered_application(&self) {
        let (ptr, error) = self.session.interface(c"FnTable:IVRApplications_008");
        let Some(table) = NonNull::<ApplicationsTable>::new(ptr.cast()).filter(|_| error == 0)
        else {
            eprintln!("OpenVR application identification unavailable ({error})");
            return;
        };
        // SAFETY: only the pinned IVRApplications_008 prefix is read while the session lives.
        let table = unsafe { table.as_ref() };
        let (Some(installed), Some(identify), Some(add)) =
            (table.installed, table.identify, table.add_manifest)
        else {
            eprintln!("OpenVR application identification functions unavailable");
            return;
        };
        let Ok(key) = CString::new(APP_KEY) else {
            eprintln!("OpenVR application key is invalid");
            return;
        };
        if !cfg!(test) {
            let registration = (|| -> Result<(), String> {
                let directory = super::startup::startup_directory().map_err(str::to_string)?;
                let executable = std::env::current_exe().map_err(|error| error.to_string())?;
                let is_installed = unsafe { installed(key.as_ptr()) != 0 };
                super::startup::ensure_registered(&directory, &executable, is_installed, |path| {
                    let path = manifest_path(path).map_err(|error| error.to_string())?;
                    let code = unsafe { add(path.as_ptr(), 0) };
                    if code == 0 {
                        Ok(())
                    } else {
                        Err(format!("AddApplicationManifest failed ({code})"))
                    }
                })
            })();
            if let Err(error) = registration {
                eprintln!("SteamVR startup registration failed: {error}");
            }
        }
        if let Err(code) = identify_installed(installed, identify, &key) {
            eprintln!("OpenVR IdentifyApplication failed ({code})");
        }
    }
}

impl super::session_slots::OverlayBackend for OpenVrSession {
    type Notification = OpenVrOverlay;
    type Dashboard = OpenVrDashboard;
    type Error = OverlayError;

    fn create_notification(&self) -> Result<Self::Notification, Self::Error> {
        OpenVrOverlay::create(Rc::clone(&self.session), self.table, Some(self.system))
    }

    fn create_dashboard(&self) -> Result<Self::Dashboard, Self::Error> {
        OpenVrDashboard::create(
            Rc::clone(&self.session),
            self.table,
            super::overlay_render::DASHBOARD_WIDTH,
            super::overlay_render::DASHBOARD_HEIGHT,
        )
    }

    fn identify_registered_application(&self) {
        OpenVrSession::identify_registered_application(self);
    }

    fn quit_requested(&self) -> bool {
        OpenVrSession::quit_requested(self)
    }

    fn steamvr_process_running(&self) -> Option<bool> {
        OpenVrSession::steamvr_process_running(self)
    }
}

/// An opt-in notification overlay. Use from a dedicated worker and drop it before exiting.
/// Owns the process-wide OpenVR session for its lifetime.
pub struct OpenVrOverlay {
    // The presenter owns the handle, which must be destroyed before shutting down OpenVR.
    presenter: OverlayPresenter<OverlayHandle>,
    session: Rc<Session>,
    system: Option<SystemCalls>,
    visible: bool,
}

impl OpenVrOverlay {
    /// Create a hidden overlay. Returns None in diagnostic/preview mode, or when
    /// SteamVR is unavailable. Configure the width and transform before presenting.
    pub fn connect(debug: bool, ui_preview: bool) -> Result<Option<Self>, OverlayError> {
        connect_if_enabled(debug, ui_preview, Self::connect_live)
    }

    fn connect_live() -> Result<Option<Self>, OverlayError> {
        let Some((session, table)) = open_overlay_session()? else {
            return Ok(None);
        };
        Self::create(session, table, None).map(Some)
    }

    fn create(
        session: Rc<Session>,
        table: OverlayTable,
        system: Option<SystemCalls>,
    ) -> Result<Self, OverlayError> {
        let handle = OverlayHandle::create(table)?;
        Ok(Self {
            presenter: OverlayPresenter::new(handle),
            session,
            system,
            visible: false,
        })
    }

    pub(super) fn controller_indices(&self) -> (Option<u32>, Option<u32>) {
        let Some(system) = &self.system else {
            return (None, None);
        };
        let index = |role| {
            // SAFETY: this live session owns the function and the role is a Valve enum value.
            let index = unsafe { (system.controller)(role) };
            // SAFETY: the index came from this session and is not the invalid sentinel.
            (index != u32::MAX && unsafe { (system.connected)(index) } != 0).then_some(index)
        };
        (index(LEFT_HAND_ROLE), index(RIGHT_HAND_ROLE))
    }

    /// Create a Dashboard overlay on the same worker and OpenVR session.
    ///
    /// Both handles share the underlying `Rc<Session>`. When `OpenVrSession::quit_requested()`
    /// returns `true` after `AcknowledgeQuit_Exiting`, the worker must drop both the
    /// `OpenVrDashboard` and this `OpenVrOverlay` so `VR_ShutdownInternal` runs promptly.
    pub fn create_dashboard(
        &self,
        width: u32,
        height: u32,
    ) -> Result<OpenVrDashboard, OverlayError> {
        OpenVrDashboard::create(
            Rc::clone(&self.session),
            self.presenter.target().table,
            width,
            height,
        )
    }

    pub fn set_width(&self, meters: f32) -> Result<(), OverlayError> {
        self.presenter.target().set_width(meters)
    }

    pub fn set_transform(&self, transform: OverlayTransform) -> Result<(), OverlayError> {
        self.presenter.target().set_transform(transform)
    }

    pub(super) fn probe_display(&self) -> Result<(), OverlayError> {
        let target = self.presenter.target();
        target.upload_rgba(1, 1, &[0; 4])?;
        self.set_alpha(0.0)?;
        target.set_visible(true)?;
        target.set_visible(false)
    }

    pub(super) fn set_alpha(&self, alpha: f32) -> Result<(), OverlayError> {
        let target = self.presenter.target();
        target.set_float("SetOverlayAlpha", target.table.alpha, alpha)
    }

    /// Present a frame with the given opacity, or hide it for None or zero.
    /// Returns whether the texture changed and was uploaded.
    pub fn present(
        &mut self,
        alpha: Option<f32>,
        render: impl FnOnce() -> io::Result<RgbaFrame>,
    ) -> Result<bool, PresentError<OverlayError>> {
        let alpha = alpha.unwrap_or(0.0);
        if !(0.0..=1.0).contains(&alpha) {
            return Err(PresentError::Control(OverlayError::InvalidInput(
                "Overlay opacity must be between zero and one",
            )));
        }
        let visible = alpha > 0.0;
        let uploaded = self.presenter.present(visible, render)?;
        let target = self.presenter.target();
        if visible {
            target
                .set_float("SetOverlayAlpha", target.table.alpha, alpha)
                .map_err(PresentError::Control)?;
        }
        if self.visible != visible {
            target.set_visible(visible).map_err(PresentError::Control)?;
            self.visible = visible;
        }
        Ok(uploaded)
    }
}

fn overlay_start_allowed() -> Result<bool, OverlayError> {
    // Do not even inspect the real process list during unit tests.
    if cfg!(test) {
        return Ok(false);
    }
    // Never initialize an Overlay application when SteamVR's status is unknown or stopped.
    if crate::system::steamvr_process_running() != Some(true) {
        return Ok(false);
    }
    if !crate::system::has_unelevated_token() {
        return Err(OverlayError::Connection(
            "OpenVR overlay requires an unelevated user token".into(),
        ));
    }
    Ok(true)
}

fn open_overlay_session() -> Result<Option<(Rc<Session>, OverlayTable)>, OverlayError> {
    if !overlay_start_allowed()? {
        return Ok(None);
    }
    with_overlay_dll(find_dll(), |path| open_overlay_session_at(&path))
}

fn open_overlay_session_at(
    path: &Path,
) -> Result<Option<(Rc<Session>, OverlayTable)>, OverlayError> {
    let session = match Session::open(path, OVERLAY) {
        Ok(session) => session,
        Err(ConnectError::NotRunning) => return Ok(None),
        Err(ConnectError::Failed(reason)) => return Err(OverlayError::Connection(reason)),
    };
    let (table, error) = session.interface(OVERLAY_VERSION);
    let table = NonNull::<OverlayTable>::new(table.cast())
        .filter(|_| error == 0)
        .ok_or_else(|| {
            OverlayError::Connection(format!("OpenVR Overlay interface unavailable ({error})"))
        })?;
    // SAFETY: the pinned IVROverlay_028 prefix has this layout and the live session owns it.
    let table = unsafe { *table.as_ref() };
    Ok(Some((Rc::new(session), table)))
}

fn with_overlay_dll<T>(
    path: Result<Option<PathBuf>, &'static str>,
    open: impl FnOnce(PathBuf) -> Result<Option<T>, OverlayError>,
) -> Result<Option<T>, OverlayError> {
    match path.map_err(|error| OverlayError::Connection(error.into()))? {
        Some(path) => open(path),
        None => Ok(None),
    }
}

fn connect_if_enabled<T>(
    debug: bool,
    ui_preview: bool,
    connect: impl FnOnce() -> Result<Option<T>, OverlayError>,
) -> Result<Option<T>, OverlayError> {
    if debug || ui_preview {
        return Ok(None);
    }
    connect()
}

fn manifest_path(path: &Path) -> Result<CString, ApplicationError> {
    let text = path
        .to_str()
        .filter(|_| path.is_absolute())
        .ok_or(ApplicationError::Local("Invalid SteamVR manifest path"))?;
    CString::new(text).map_err(|_| ApplicationError::Local("SteamVR manifest path contains NUL"))
}

fn result(name: &'static str, code: i32) -> Result<(), ApplicationError> {
    match code {
        0 => Ok(()),
        101 => Err(ApplicationError::NoManifest),
        104 => Err(ApplicationError::UnknownApplication),
        _ => Err(ApplicationError::Call(name, code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_test_connectors_never_probe_or_load_openvr() {
        use std::sync::atomic::Ordering;
        let before = TEST_DLL_LOAD_CALLS.load(Ordering::SeqCst);
        assert_eq!(overlay_start_allowed(), Ok(false));
        assert!(matches!(
            OpenVrSession::connect(),
            Err(OverlayReason::SteamVrUnavailable)
        ));
        assert!(OpenVrOverlay::connect(false, false).unwrap().is_none());
        assert!(OpenVrDashboard::connect(false, false, 1280, 800)
            .unwrap()
            .is_none());
        assert!(matches!(
            Session::open(Path::new(r"C:\no-test-openvr.dll"), OVERLAY),
            Err(ConnectError::Failed(_))
        ));
        assert!(matches!(
            connect(Path::new(r"C:\no-test-openvr.dll"), ConnectMode::Uninstall),
            Err(ConnectError::Failed(_))
        ));
        assert_eq!(
            TEST_DLL_LOAD_CALLS.load(Ordering::SeqCst),
            before,
            "test connector called the DLL loader"
        );
    }
    use std::mem::{offset_of, size_of};

    #[test]
    fn quit_event_is_acknowledged_once_and_other_events_are_ignored() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        static ACKS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn controller(_: i32) -> u32 {
            u32::MAX
        }
        unsafe extern "system" fn connected(_: u32) -> u8 {
            0
        }
        unsafe extern "system" fn poll(event: *mut dashboard::RawOverlayEvent, size: u32) -> u8 {
            assert_eq!(size as usize, size_of::<dashboard::RawOverlayEvent>());
            let kind = match NEXT.fetch_add(1, Ordering::SeqCst) {
                0 => 1,
                1 => QUIT_EVENT,
                _ => return 0,
            };
            // SAFETY: the caller supplies a writable event of the specified size.
            unsafe {
                (*event).kind = kind;
            }
            1
        }
        unsafe extern "system" fn acknowledge() {
            ACKS.fetch_add(1, Ordering::SeqCst);
        }
        let system = SystemCalls {
            controller,
            connected,
            poll,
            acknowledge,
        };
        assert!(system.quit_requested());
        assert_eq!(ACKS.load(Ordering::SeqCst), 1);
        assert!(!system.quit_requested());
        assert_eq!(ACKS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn plain_file_checks_reject_file_and_directory_symlinks_when_available() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let root = std::env::temp_dir().join(format!("ditovr-links-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let real_dir = root.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let dll = real_dir.join("openvr_api.dll");
        std::fs::write(&dll, b"test").unwrap();
        assert!(is_plain_file(&dll).unwrap());
        assert!(is_plain_dll(&dll).unwrap());
        let file_link = root.join("file-link.dll");
        if let Err(error) = symlink_file(&dll, &file_link) {
            eprintln!("file symlink test skipped: {error}");
        } else {
            assert!(!is_plain_file(&file_link).unwrap());
            assert!(!is_plain_dll(&file_link).unwrap());
            std::fs::remove_file(&file_link).unwrap();
        }
        let dir_link = root.join("dir-link");
        if let Err(error) = symlink_dir(&real_dir, &dir_link) {
            eprintln!("directory symlink test skipped: {error}");
        } else {
            assert!(!is_plain_dll(&dir_link.join("openvr_api.dll")).unwrap());
            std::fs::remove_dir(&dir_link).unwrap();
        }
        std::fs::remove_file(&dll).unwrap();
        std::fs::remove_dir(&real_dir).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn loader_converts_verbatim_drive_paths_and_rejects_unc() {
        let normal = Path::new(r"D:\Steam ライブラリ\SteamVR\bin\win64\openvr_api.dll");
        let verbatim = Path::new(r"\\?\D:\Steam ライブラリ\SteamVR\bin\win64\openvr_api.dll");
        assert_eq!(loader_path(normal).as_deref(), Some(normal));
        assert_eq!(loader_path(verbatim).as_deref(), Some(normal));
        for invalid in [
            r"\\?\UNC\server\share\openvr_api.dll",
            r"\\server\share\openvr_api.dll",
            r"D:openvr_api.dll",
        ] {
            assert!(loader_path(Path::new(invalid)).is_none());
        }
    }

    #[test]
    fn applications_table_matches_valve_007_and_008_prefix() {
        let slot = size_of::<FARPROC>();
        assert_eq!(offset_of!(ApplicationsTable, add_manifest), 0);
        assert_eq!(offset_of!(ApplicationsTable, remove_manifest), slot);
        assert_eq!(offset_of!(ApplicationsTable, installed), 2 * slot);
        assert_eq!(offset_of!(ApplicationsTable, identify), 11 * slot);
        assert_eq!(offset_of!(ApplicationsTable, set_auto_launch), 17 * slot);
        assert_eq!(offset_of!(ApplicationsTable, auto_launch), 18 * slot);
        assert_eq!(size_of::<ApplicationsTable>(), 19 * slot);
    }

    #[test]
    fn identification_requires_registered_manifest_and_propagates_failure() {
        unsafe extern "system" fn no(_: *const c_char) -> u8 {
            0
        }
        unsafe extern "system" fn yes(_: *const c_char) -> u8 {
            1
        }
        unsafe extern "system" fn identify(pid: u32, _: *const c_char) -> i32 {
            if pid == 0 {
                123
            } else {
                456
            }
        }
        assert_eq!(identify_installed(no, identify, c"fixture"), Ok(false));
        assert_eq!(identify_installed(yes, identify, c"fixture"), Err(123));
    }

    #[test]
    fn system_tables_match_valve_023_and_026_prefixes() {
        type System023 = SystemTable<17, 14>;
        type System026 = SystemTable<18, 16>;
        let slot = size_of::<FARPROC>();
        assert_eq!(offset_of!(System023, controller), 17 * slot);
        assert_eq!(offset_of!(System023, connected), 20 * slot);
        assert_eq!(offset_of!(System023, poll), 29 * slot);
        assert_eq!(offset_of!(System023, acknowledge), 44 * slot);
        assert_eq!(offset_of!(System026, controller), 18 * slot);
        assert_eq!(offset_of!(System026, connected), 21 * slot);
        assert_eq!(offset_of!(System026, poll), 30 * slot);
        assert_eq!(offset_of!(System026, acknowledge), 47 * slot);
    }

    #[test]
    fn overlay_table_matches_valve_028_prefix() {
        let slot = size_of::<FARPROC>();
        for (offset, index) in [
            (offset_of!(OverlayTable, find), 0),
            (offset_of!(OverlayTable, create), 1),
            (offset_of!(OverlayTable, destroy), 3),
            (offset_of!(OverlayTable, set_flag), 11),
            (offset_of!(OverlayTable, alpha), 16),
            (offset_of!(OverlayTable, set_sort_order), 20),
            (offset_of!(OverlayTable, width), 22),
            (offset_of!(OverlayTable, absolute), 33),
            (offset_of!(OverlayTable, relative), 35),
            (offset_of!(OverlayTable, set_transform_cursor), 39),
            (offset_of!(OverlayTable, show), 43),
            (offset_of!(OverlayTable, hide), 44),
            (offset_of!(OverlayTable, poll_event), 48),
            (offset_of!(OverlayTable, set_input_method), 50),
            (offset_of!(OverlayTable, set_mouse_scale), 52),
            (offset_of!(OverlayTable, set_cursor), 57),
            (offset_of!(OverlayTable, set_cursor_position_override), 58),
            (offset_of!(OverlayTable, clear_cursor_position_override), 59),
            (offset_of!(OverlayTable, set_texture), 60),
            (offset_of!(OverlayTable, clear_texture), 61),
            (offset_of!(OverlayTable, raw), 62),
            (offset_of!(OverlayTable, get_texture), 64),
            (offset_of!(OverlayTable, release_native), 65),
            (offset_of!(OverlayTable, create_dashboard), 67),
            (offset_of!(OverlayTable, is_active_dashboard), 69),
        ] {
            assert_eq!(offset, index * slot);
        }
        assert_eq!(size_of::<OverlayTable>(), 70 * slot);
        assert_eq!(size_of::<Matrix34>(), 48);
    }

    #[test]
    fn existing_notification_key_still_creates_new_handle_without_destroying_old() {
        use std::cell::{Cell, RefCell};

        thread_local! {
            static DESTROYED: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
            static CREATE_RESULT: Cell<i32> = const { Cell::new(0) };
        }

        unsafe extern "system" fn found(_: *const c_char, out: *mut u64) -> i32 {
            // SAFETY: FindOverlay receives a writable output handle.
            unsafe { *out = 123 };
            0
        }
        unsafe extern "system" fn find_err(_: *const c_char, _: *mut u64) -> i32 {
            42
        }
        unsafe extern "system" fn create(_: *const c_char, _: *const c_char, out: *mut u64) -> i32 {
            let code = CREATE_RESULT.with(Cell::get);
            if code == 0 {
                // SAFETY: CreateOverlay receives a writable output handle.
                unsafe { *out = 456 };
            }
            code
        }
        unsafe extern "system" fn destroy(handle: u64) -> i32 {
            DESTROYED.with_borrow_mut(|destroyed| destroyed.push(handle));
            0
        }

        // FindOverlay returning 0 (leftover handle 123) must not block CreateOverlay or destroy 123.
        DESTROYED.with_borrow_mut(Vec::clear);
        CREATE_RESULT.with(|c| c.set(0));
        let handle = OverlayHandle::create(OverlayTable {
            find: Some(found),
            create: Some(create),
            destroy: Some(destroy),
            ..OverlayTable::default()
        })
        .unwrap();
        assert_eq!(handle.handle, 456);
        DESTROYED.with_borrow(|destroyed| assert!(destroyed.is_empty()));
        drop(handle);
        DESTROYED.with_borrow(|destroyed| assert_eq!(destroyed.as_slice(), &[456]));

        // FindOverlay returning an error or being absent must also allow CreateOverlay to run.
        for find_fn in [Some(find_err as FindOverlay), None] {
            DESTROYED.with_borrow_mut(Vec::clear);
            let handle = OverlayHandle::create(OverlayTable {
                find: find_fn,
                create: Some(create),
                destroy: Some(destroy),
                ..OverlayTable::default()
            })
            .unwrap();
            assert_eq!(handle.handle, 456);
            drop(handle);
            DESTROYED.with_borrow(|destroyed| assert_eq!(destroyed.as_slice(), &[456]));
        }

        // Actual CreateOverlay KeyInUse (17) error is still propagated without destroying anything.
        DESTROYED.with_borrow_mut(Vec::clear);
        CREATE_RESULT.with(|c| c.set(17));
        assert_eq!(
            OverlayHandle::create(OverlayTable {
                find: Some(found),
                create: Some(create),
                destroy: Some(destroy),
                ..OverlayTable::default()
            })
            .err(),
            Some(OverlayError::Call("CreateOverlay", 17))
        );
        DESTROYED.with_borrow(|destroyed| assert!(destroyed.is_empty()));
    }

    #[test]
    fn diagnostic_modes_skip_openvr_connection() {
        for (debug, preview) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                connect_if_enabled::<()>(debug, preview, || panic!("attempted OpenVR connection")),
                Ok(None)
            );
        }
        assert_eq!(
            connect_if_enabled(false, false, || Ok(Some(()))),
            Ok(Some(()))
        );
    }

    #[test]
    fn raw_upload_preserves_rgba_validates_dimensions_and_returns_native_errors() {
        unsafe extern "system" fn fake_find(_: *const c_char, _: *mut u64) -> i32 {
            10
        }
        unsafe extern "system" fn fake_create(
            _: *const c_char,
            _: *const c_char,
            out: *mut u64,
        ) -> i32 {
            // SAFETY: OverlayHandle::create supplies a writable handle pointer.
            unsafe { *out = 42 };
            0
        }

        unsafe extern "system" fn fake_destroy(_: u64) -> i32 {
            0
        }

        unsafe extern "system" fn fake_raw(
            handle: u64,
            pixels: *mut c_void,
            width: u32,
            height: u32,
            depth: u32,
        ) -> i32 {
            if (handle, width, height, depth) != (42, 1, 1, 4) {
                return -1;
            }
            // SAFETY: the caller supplies one tightly packed pixel for this test.
            match unsafe { *pixels.cast::<[u8; 4]>() } {
                [11, 22, 33, 44] => 0,
                [55, 66, 77, 88] => 24,
                _ => -1,
            }
        }

        let handle = OverlayHandle::create(OverlayTable {
            find: Some(fake_find),
            create: Some(fake_create),
            destroy: Some(fake_destroy),
            raw: Some(fake_raw),
            ..OverlayTable::default()
        })
        .unwrap();

        assert_eq!(handle.upload_rgba(1, 1, &[11, 22, 33, 44]), Ok(()));
        assert_eq!(
            handle.upload_rgba(1, 1, &[55, 66, 77, 88]),
            Err(OverlayError::Call("SetOverlayRaw", 24))
        );
        for (width, height, pixels) in [
            (0, 1, &[][..]),
            (1, 0, &[][..]),
            (MAX_RAW_WIDTH + 1, 1, &[][..]),
            (1, MAX_RAW_HEIGHT + 1, &[][..]),
            (u32::MAX, u32::MAX, &[][..]),
            (1, 1, &[0, 0, 0][..]),
            (1, 1, &[0, 0, 0, 0, 0][..]),
        ] {
            assert!(matches!(
                handle.upload_rgba(width, height, pixels),
                Err(OverlayError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn openvr_manifest_path_and_error_conversion() {
        let absolute = r"C:\path with spaces\ditovr.vrmanifest";
        assert_eq!(
            manifest_path(Path::new(absolute)).unwrap().to_bytes(),
            absolute.as_bytes()
        );
        assert!(manifest_path(Path::new("relative.vrmanifest")).is_err());
        assert!(manifest_path(Path::new("C:\\nul\0.vrmanifest")).is_err());
        assert_eq!(result("remove", 0), Ok(()));
        assert_eq!(result("remove", 101), Err(ApplicationError::NoManifest));
        assert_eq!(
            result("remove", 104),
            Err(ApplicationError::UnknownApplication)
        );
        assert_eq!(
            result("remove", 105),
            Err(ApplicationError::Call("remove", 105))
        );
    }

    #[test]
    fn discovery_skips_bad_candidates_and_reports_probe_failure() {
        let blocked = PathBuf::from(r"C:\blocked");
        let valid = PathBuf::from(r"C:\SteamVR");
        let probe = |dll: &Path| {
            if dll.starts_with(&blocked) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(Some(dll.to_path_buf()))
        };
        assert_eq!(
            find_in(
                [
                    PathBuf::from(r"\\server\share"),
                    blocked.clone(),
                    valid.clone()
                ],
                probe,
            ),
            Ok(Some(valid.join("bin").join(BIN).join("openvr_api.dll")))
        );
        assert_eq!(
            find_in([blocked.clone()], probe),
            Err("Cannot inspect SteamVR installation")
        );
    }

    #[test]
    fn uninstall_and_normal_discover_custom_runtime_with_same_validation() {
        let custom = PathBuf::from(r"D:\custom\SteamVR");
        let expected = custom.join("bin").join(BIN).join("openvr_api.dll");
        for mode in [ConnectMode::Normal, ConnectMode::Uninstall] {
            let seen = std::cell::RefCell::new(Vec::new());
            let found = find_from_sources(mode, [custom.clone()], [], |path| {
                seen.borrow_mut().push(path.to_path_buf());
                Ok(Some(path.to_path_buf()))
            });
            assert_eq!(found, Ok(Some(expected.clone())));
            assert_eq!(seen.borrow().as_slice(), std::slice::from_ref(&expected));
            assert_eq!(
                find_from_sources(mode, [custom.clone()], [], |_| Ok(None)),
                Ok(None)
            );
        }
    }

    #[test]
    fn candidate_requires_both_openvr_dll_files() -> io::Result<()> {
        use std::fs;

        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("ditovr-openvr-{}", uuid::Uuid::new_v4()));
        let directory = root.join("bin").join(BIN);
        let dll = directory.join("openvr_api.dll");
        let client = directory.join(CLIENT_DLL);
        let parent_client = root.join("bin").join(CLIENT_DLL);
        fs::create_dir_all(&directory)?;
        let result =
            (|| {
                fs::write(&dll, [])?;
                assert_eq!(verified_dll(&dll)?, None);
                fs::write(&client, [])?;
                assert_eq!(verified_client(&dll)?, Some(client.clone()));
                assert_eq!(verified_dll(&dll)?, Some(dll.clone()));
                assert_eq!(
                    load_verified_client(&dll, |path| Ok(path.to_owned())).ok(),
                    Some(client.clone())
                );
                fs::write(&parent_client, [])?;
                assert_eq!(verified_client(&dll)?, Some(client.clone()));
                fs::remove_file(&client)?;
                assert_eq!(verified_client(&dll)?, Some(parent_client.clone()));
                assert_eq!(verified_dll(&dll)?, Some(dll.clone()));
                assert_eq!(
                    load_verified_client(&dll, |path| Ok(path.to_owned())).ok(),
                    Some(parent_client.clone())
                );
                // Exercise rejection even where creating symbolic links requires privileges.
                for invalid in [&client, &parent_client] {
                    let checked = verified_client_with(&dll, |path| {
                        if path == invalid {
                            Ok(false)
                        } else {
                            Ok(true)
                        }
                    });
                    assert_eq!(checked.unwrap_err().kind(), io::ErrorKind::InvalidData);
                }
                Ok::<_, io::Error>(())
            })();
        let _ = fs::remove_file(&dll);
        let _ = fs::remove_file(&client);
        let _ = fs::remove_file(&parent_client);
        fs::remove_dir(directory)?;
        fs::remove_dir(root.join("bin"))?;
        fs::remove_dir(root)?;
        result?;
        Ok(())
    }
}
