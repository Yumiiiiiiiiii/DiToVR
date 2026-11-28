//! Prepare user-selected sounds once, outside the notification and UI threads.
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Cursor, Read},
    num::{NonZeroU32, NonZeroU8},
    path::Path,
    time::{Duration, Instant},
};
use symphonia::core::{audio::SampleBuffer, errors::Error, io::MediaSourceStream, probe::Hint};
use vorbis_rs::VorbisEncoderBuilder;

const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SECONDS: u64 = 120;
const CACHE_PREFIX: &str = "ditovr-audio-v1-";
const MAX_CACHED_SOUNDS: usize = 8;
const INVALID_AUDIO: &str =
    "音声を読み込めません。MP3・WAV・Ogg Vorbis のファイルを選んでください。";

pub fn validate_sound_path(sound: &str) -> Result<(), &'static str> {
    if matches!(sound, "" | "default" | "error" | "warning") {
        return Ok(());
    }
    let path = Path::new(sound);
    if !path.is_absolute() {
        return Err("通知音のファイルを「ファイルを選ぶ」から選んでください。");
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err(LOCAL_SOUND_ERROR);
        };
        let Prefix::Disk(drive) = prefix.kind() else {
            return Err(LOCAL_SOUND_ERROR);
        };
        for component in path.components() {
            if let Component::Normal(name) = component {
                let name = name.to_string_lossy();
                let base = name
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches([' ', '.']);
                let upper = base.to_ascii_uppercase();
                if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    || (upper.len() == 4
                        && (upper.starts_with("COM") || upper.starts_with("LPT"))
                        && matches!(upper.as_bytes()[3], b'1'..=b'9'))
                {
                    return Err(LOCAL_SOUND_ERROR);
                }
            }
        }
        let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
        // Accept only fixed, removable, optical and RAM drives; unknown and remote fail closed.
        if !probe_local_drive(move || unsafe { GetDriveTypeW(root.as_ptr()) })? {
            return Err(LOCAL_SOUND_ERROR);
        }
    }
    if !path.extension().is_some_and(|ext| {
        ["mp3", "wav", "ogg"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
    }) {
        return Err("通知音は MP3・WAV・Ogg Vorbis（.ogg）に対応しています。");
    }
    Ok(())
}

const LOCAL_SOUND_ERROR: &str = "通知音はローカルのファイルを「ファイルを選ぶ」から選び直してください。ネットワークや特殊パスは使用できません。";

#[cfg(windows)]
fn local_drive_type(kind: u32) -> bool {
    matches!(kind, 2 | 3 | 5 | 6)
}

// Detached OS probes have a deadline and a global concurrency bound. A timed-out
// syscall cannot be cancelled, so its slot stays occupied until it returns.
/// Run an OS drive-type probe with a bounded wait and bounded worker count.
#[cfg(windows)]
pub fn probe_local_drive(
    probe: impl FnOnce() -> u32 + Send + 'static,
) -> Result<bool, &'static str> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Release);
        }
    }
    ACTIVE
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < 32).then_some(n + 1)
        })
        .map_err(|_| LOCAL_SOUND_ERROR)?;
    let slot = Slot;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("sound-drive-probe".into())
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(local_drive_type(probe()));
        })
        .map_err(|_| LOCAL_SOUND_ERROR)?;
    rx.recv_timeout(Duration::from_millis(300))
        .map_err(|_| LOCAL_SOUND_ERROR)
}

/// Own every opened component until the read (or external URL use) finishes.
/// The file denies write/delete sharing. Parents deny delete sharing, so they
/// cannot be renamed or removed, but share writes: denying that refuses every
/// rename into them, including atomic replacement of the settings file and the
/// sound cache. A parent holding a pinned child is never empty, so it cannot
/// become a reparse point, and each child is checked to have been opened
/// directly inside its pinned parent.
pub struct LocalSoundFile {
    pub file: File,
    resolved_path: String,
    _parents: Vec<File>,
}

pub fn open_local_sound_file(sound: &str) -> Result<LocalSoundFile, &'static str> {
    open_observed(sound, |_| {})
}

/// `parent_opened` runs after each parent is pinned and before the next component
/// is opened, so tests can change the tree at that point.
fn open_observed(
    sound: &str,
    #[cfg_attr(not(windows), allow(unused_variables, unused_mut))] mut parent_opened: impl FnMut(&Path),
) -> Result<LocalSoundFile, &'static str> {
    validate_sound_path(sound)?;
    let mut parents = Vec::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let path = Path::new(sound);
        let mut current = std::path::PathBuf::new();
        let mut parent_resolved: Option<String> = None;
        let parts: Vec<_> = path.components().collect();
        for (index, part) in parts.iter().enumerate() {
            current.push(part.as_os_str());
            if matches!(part, std::path::Component::Prefix(_)) {
                continue;
            }
            let leaf = index + 1 == parts.len();
            let mut options = fs::OpenOptions::new();
            options
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
            if !leaf {
                // Attribute-only opens are exempt from sharing checks. List access
                // makes the missing delete share effective.
                options
                    .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
            }
            let file = options.open(&current).map_err(|_| LOCAL_SOUND_ERROR)?;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
            let mut resolved = vec![0u16; 32768];
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle() as _,
                    resolved.as_mut_ptr(),
                    resolved.len() as u32,
                    0,
                )
            } as usize;
            if length == 0 || length >= resolved.len() {
                return Err(LOCAL_SOUND_ERROR);
            }
            let resolved =
                String::from_utf16(&resolved[..length]).map_err(|_| LOCAL_SOUND_ERROR)?;
            let local = resolved.strip_prefix(r"\\?\").is_some_and(|p| {
                let bytes = p.as_bytes();
                bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && bytes[2] == b'\\'
            });
            // A parent redirected before this open resolves the child elsewhere.
            let inside_parent = parent_resolved
                .as_deref()
                .is_none_or(|parent| Path::new(&resolved).parent() == Some(Path::new(parent)));
            if !local || !inside_parent {
                return Err(LOCAL_SOUND_ERROR);
            }
            let metadata = file.metadata().map_err(|_| LOCAL_SOUND_ERROR)?;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || (leaf && !metadata.is_file())
                || (!leaf && !metadata.is_dir())
            {
                return Err(LOCAL_SOUND_ERROR);
            }
            if leaf {
                return Ok(LocalSoundFile {
                    file,
                    resolved_path: resolved[4..].to_owned(),
                    _parents: parents,
                });
            }
            parents.push(file);
            parent_resolved = Some(resolved);
            parent_opened(&current);
        }
        Err(LOCAL_SOUND_ERROR)
    }
    #[cfg(not(windows))]
    {
        let file = File::open(sound).map_err(|_| LOCAL_SOUND_ERROR)?;
        Ok(LocalSoundFile {
            file,
            resolved_path: sound.to_owned(),
            _parents: parents,
        })
    }
}

pub fn validate_local_sound_file(sound: &str) -> Result<(), &'static str> {
    if matches!(sound, "" | "default" | "error" | "warning") {
        return Ok(());
    }
    open_local_sound_file(sound).map(|_| ())
}

/// XSOverlay opens URLs asynchronously. Retain the verified handles for the
/// process lifetime, including after settings change or a notification expires.
/// The cap bounds resource use; reaching it requires restarting to select more.
pub fn pin_notification_sound(sound: &str) -> Result<String, &'static str> {
    use std::sync::{Mutex, OnceLock};
    static PINS: OnceLock<Mutex<std::collections::HashMap<String, LocalSoundFile>>> =
        OnceLock::new();
    let pins = PINS.get_or_init(Default::default);
    {
        let guard = pins.lock().map_err(|_| LOCAL_SOUND_ERROR)?;
        if let Some(file) = guard.get(sound) {
            return Ok(file.resolved_path.clone());
        }
        if guard.len() >= 64 {
            return Err(LOCAL_SOUND_ERROR);
        }
    }
    let mut file = open_local_sound_file(sound)?;
    let mut bytes = Vec::new();
    file.file
        .by_ref()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID_AUDIO)?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(INVALID_AUDIO);
    }
    validate_vorbis(&bytes)?;
    let mut guard = pins.lock().map_err(|_| LOCAL_SOUND_ERROR)?;
    if guard.len() >= 64 {
        return Err(LOCAL_SOUND_ERROR);
    }
    Ok(guard
        .entry(sound.into())
        .or_insert(file)
        .resolved_path
        .clone())
}

/// MP3/WAV become content-addressed Ogg files. Configuration keeps the original path.
/// This function is blocking: desktop callers use spawn_blocking before starting services.
pub fn prepare_sound(sound: &str, cache_directory: &Path) -> Result<String, &'static str> {
    validate_sound_path(sound)?;
    if matches!(sound, "" | "default" | "error" | "warning") {
        return Ok(sound.into());
    }
    let mut opened = open_local_sound_file(sound)?;
    let mut bytes = Vec::new();
    opened
        .file
        .by_ref()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID_AUDIO)?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err("通知音は16 MiB以下のファイルを選んでください。");
    }
    if Path::new(sound)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ogg"))
    {
        // XSOverlay decodes Vorbis, not Opus. Verify the actual stream as well as the extension.
        validate_vorbis(&bytes)?;
        return Ok(sound.into());
    }
    let digest = Sha256::digest(&bytes);
    let destination = cache_directory.join(format!("{CACHE_PREFIX}{digest:x}.ogg"));
    if let Ok(mut cached) = open_local_sound_file(&destination.to_string_lossy()) {
        let mut cached_bytes = Vec::new();
        if cached
            .file
            .by_ref()
            .take(MAX_INPUT_BYTES + 1)
            .read_to_end(&mut cached_bytes)
            .is_ok()
            && cached_bytes.len() as u64 <= MAX_INPUT_BYTES
            && validate_vorbis(&cached_bytes).is_ok()
        {
            return Ok(destination.to_string_lossy().into());
        }
    }
    let ogg = transcode(bytes)?;
    fs::create_dir_all(cache_directory).map_err(|_| "通知音の変換先を作成できませんでした。")?;
    validate_sound_path(&destination.to_string_lossy())?;
    crate::config::write_generated_file(&destination, &ogg)
        .map_err(|_| "変換した通知音を保存できませんでした。保存先を確認してください。")?;
    prune_cache(cache_directory, &destination);
    Ok(destination.to_string_lossy().into())
}

fn validate_vorbis(bytes: &[u8]) -> Result<(), &'static str> {
    let started = Instant::now();
    let mut decoder =
        vorbis_rs::VorbisDecoder::new(Cursor::new(bytes)).map_err(|_| INVALID_AUDIO)?;
    let mut frames = 0u64;
    let max_frames = u64::from(decoder.sampling_frequency().get()) * MAX_SECONDS;
    while let Some(block) = decoder.decode_audio_block().map_err(|_| INVALID_AUDIO)? {
        frames += block.samples()[0].len() as u64;
        if frames > max_frames {
            return Err("通知音は120秒以下のファイルを選んでください。");
        }
        if started.elapsed() > Duration::from_secs(15) {
            return Err("通知音の読み込みが時間内に終わりませんでした。短い音声を選んでください。");
        }
    }
    if frames == 0 {
        return Err(INVALID_AUDIO);
    }
    Ok(())
}

fn transcode(bytes: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    let started = Instant::now();
    let serial = i32::from_le_bytes(Sha256::digest(&bytes)[..4].try_into().unwrap());
    let source = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            source,
            &Default::default(),
            &Default::default(),
        )
        .map_err(|_| INVALID_AUDIO)?;
    let mut format = probed.format;
    let track = format.default_track().ok_or(INVALID_AUDIO)?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &Default::default())
        .map_err(|_| INVALID_AUDIO)?;
    let rate = track.codec_params.sample_rate.ok_or(INVALID_AUDIO)?;
    let channels = track.codec_params.channels.ok_or(INVALID_AUDIO)?.count();
    if !(8_000..=192_000).contains(&rate) || !(1..=2).contains(&channels) {
        return Err("通知音は8～192 kHzのモノラルまたはステレオ音声を選んでください。");
    }
    let mut encoded = Vec::new();
    let mut encoder = VorbisEncoderBuilder::new_with_serial(
        NonZeroU32::new(rate).unwrap(),
        NonZeroU8::new(channels as u8).unwrap(),
        &mut encoded,
        serial,
    )
    .build()
    .map_err(|_| "通知音をOgg Vorbisに変換できませんでした。")?;
    let mut total_frames = 0u64;
    loop {
        if started.elapsed() > Duration::from_secs(15) {
            return Err("通知音の変換が時間内に終わりませんでした。短い音声を選んでください。");
        }
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                break
            }
            Err(_) => return Err(INVALID_AUDIO),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = decoder.decode(&packet).map_err(|_| INVALID_AUDIO)?;
        if decoded.spec().rate != rate
            || decoded.spec().channels.count() != channels
            || decoded.capacity() > 192_000
        {
            return Err(INVALID_AUDIO);
        }
        let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
        samples.copy_planar_ref(decoded);
        let frames = samples.len() / channels;
        total_frames += frames as u64;
        if total_frames > u64::from(rate) * MAX_SECONDS {
            return Err("通知音は120秒以下のファイルを選んでください。");
        }
        if frames > 0 {
            let planes: Vec<&[f32]> = samples.samples().chunks_exact(frames).collect();
            encoder
                .encode_audio_block(planes)
                .map_err(|_| INVALID_AUDIO)?;
        }
    }
    if total_frames == 0 {
        return Err(INVALID_AUDIO);
    }
    encoder.finish().map_err(|_| INVALID_AUDIO)?;
    if encoded.len() as u64 > MAX_INPUT_BYTES {
        return Err("変換した通知音が大きすぎます。短い音声を選んでください。");
    }
    Ok(encoded)
}

fn prune_cache(directory: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut generated: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            let Some(digest) = name
                .strip_prefix(CACHE_PREFIX)
                .and_then(|s| s.strip_suffix(".ogg"))
            else {
                return false;
            };
            digest.len() == 64
                && digest.bytes().all(|c| c.is_ascii_hexdigit())
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .collect();
    generated.sort_by_key(|entry| entry.metadata().and_then(|m| m.modified()).ok());
    let excess = generated.len().saturating_sub(MAX_CACHED_SOUNDS);
    for entry in generated
        .into_iter()
        .filter(|entry| entry.path() != keep)
        .take(excess)
    {
        let _ = fs::remove_file(entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn rejects_network_device_and_nonlocal_drives() {
        for path in [
            r"\\server\share\sound.ogg",
            r"\\?\C:\sound.ogg",
            r"\\.\C:\sound.ogg",
            r"\\?\UNC\server\share\sound.ogg",
            r"C:\NUL.ogg",
            r"C:\COM1.ogg",
        ] {
            assert!(validate_sound_path(path).unwrap_err().contains("選び直し"));
            assert!(validate_local_sound_file(path).is_err());
        }
        assert!(!local_drive_type(4)); // DRIVE_REMOTE
        assert!(!local_drive_type(0)); // DRIVE_UNKNOWN
        assert!(local_drive_type(3)); // DRIVE_FIXED
    }

    #[test]
    #[cfg(windows)]
    fn rejected_sound_cannot_be_saved_or_prepared() {
        let directory = Directory::new();
        let path = directory.0.join("config.json");
        let sound = r"\\server\share\sound.ogg";
        let config = crate::config::Config {
            client_id: "123".into(),
            client_secret: "test-secret".into(),
            notification_sound: sound.into(),
            ..Default::default()
        };
        let error = crate::config::save_setup_at(&path, &config).unwrap_err();
        assert!(error.to_string().contains("選び直し"));
        assert!(!path.exists());
        assert!(prepare_sound(sound, &directory.0)
            .unwrap_err()
            .contains("選び直し"));
    }
    #[test]
    #[cfg(windows)]
    fn disconnected_drive_probe_is_bounded_and_rejected() {
        let (release, wait) = std::sync::mpsc::channel();
        let started = Instant::now();
        let result = probe_local_drive(move || {
            wait.recv().unwrap();
            3
        });
        assert_eq!(result, Err(LOCAL_SOUND_ERROR));
        assert!(started.elapsed() < Duration::from_secs(2));
        release.send(()).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn unavailable_parent_handle_rejects_sound_without_fallback() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        let directory = Directory::new();
        let sound = directory.0.join("sound.ogg");
        fs::write(&sound, b"fixture").unwrap();
        // A holder that may delete or rename the parent conflicts with its pin.
        let deleter = fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&directory.0)
            .unwrap();
        assert!(matches!(
            open_local_sound_file(sound.to_str().unwrap()),
            Err(LOCAL_SOUND_ERROR)
        ));
        drop(deleter);
        assert!(open_local_sound_file(sound.to_str().unwrap()).is_ok());
    }

    /// Regression: a pinned notification sound must not stop the settings file or
    /// the sound cache from being replaced in the directories that hold it.
    #[test]
    #[cfg(windows)]
    fn pinned_sound_and_cache_do_not_block_settings_or_cache_replacement() {
        let directory = Directory::new();
        let music = directory.0.join("Music");
        let settings = directory.0.join("DiToVR");
        let cache = settings.join("sound-cache");
        fs::create_dir(&music).unwrap();
        fs::create_dir(&settings).unwrap();
        let source = music.join("source.wav");
        fs::write(&source, wav(1, 2_205)).unwrap();
        let path = settings.join("config.json");
        let mut config = crate::config::Config {
            client_id: "123".into(),
            client_secret: "test-secret".into(),
            notification_sound: source.to_str().unwrap().into(),
            notification_volume: 0.6,
            ..Default::default()
        };
        crate::config::save_setup_at(&path, &config).unwrap();

        // Same order as the application: convert, then hand XSOverlay a URL.
        let prepared = prepare_sound(source.to_str().unwrap(), &cache).unwrap();
        let url = crate::vr::notification_audio_path(&prepared).unwrap();
        let used = reqwest::Url::parse(&url).unwrap().to_file_path().unwrap();
        let verified = fs::read(&used).unwrap();
        // An Ogg source chosen from the settings directory is pinned in place.
        let local_ogg = settings.join("local.ogg");
        fs::write(&local_ogg, &verified).unwrap();
        crate::vr::notification_audio_path(local_ogg.to_str().unwrap()).unwrap();

        config.max_title_length = 80;
        crate::config::save_setup_at(&path, &config).unwrap();
        crate::config::save_sound_only_at(&path, true).unwrap();
        let saved = crate::config::setup_defaults(&path).unwrap();
        assert_eq!(saved.max_title_length, 80);
        assert!(saved.notification_sound_only);
        // Every pinned level still accepts atomic replacement of unrelated files.
        for folder in [&directory.0, &settings, &cache, &music] {
            let other = folder.join("other.json");
            crate::config::write_generated_file(&other, b"first").unwrap();
            crate::config::write_generated_file(&other, b"second").unwrap();
            assert_eq!(fs::read(&other).unwrap(), b"second");
        }
        // A changed source needs a new cache entry inside the pinned cache folder.
        fs::write(&source, wav(2, 4_410)).unwrap();
        let next = prepare_sound(source.to_str().unwrap(), &cache).unwrap();
        assert_ne!(next, prepared);
        assert!(fs::read_dir(&settings)
            .unwrap()
            .chain(fs::read_dir(&cache).unwrap())
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")));

        // The pinned files and every directory on their paths remain immutable.
        for pinned in [used.as_path(), local_ogg.as_path()] {
            assert!(fs::write(pinned, b"replacement").is_err());
            assert!(fs::remove_file(pinned).is_err());
            assert!(fs::rename(pinned, pinned.with_extension("moved")).is_err());
            // Replacing by name: both the Win32 move used for settings and Rust's rename.
            assert!(crate::config::write_generated_file(pinned, b"replacement").is_err());
            let substitute = directory.0.join("substitute.ogg");
            fs::write(&substitute, b"replacement").unwrap();
            assert!(fs::rename(&substitute, pinned).is_err());
            assert_eq!(fs::read(pinned).unwrap(), verified);
        }
        for pinned in [&cache, &settings, &directory.0] {
            assert!(fs::rename(pinned, pinned.with_extension("moved")).is_err());
            assert!(fs::remove_dir(pinned).is_err());
        }
    }

    /// Sharing writes on a parent is safe only because a parent holding a pinned
    /// child is never empty, and NTFS refuses to redirect a non-empty directory.
    #[test]
    #[cfg(windows)]
    fn pinned_parents_cannot_become_reparse_points() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA};
        const ERROR_DIR_NOT_EMPTY: i32 = 145;
        let directory = Directory::new();
        let selected = directory.0.join("selected");
        let child = selected.join("child");
        let elsewhere = directory.0.join("elsewhere");
        let empty = directory.0.join("empty");
        for folder in [&selected, &child, &elsewhere, &empty] {
            fs::create_dir(folder).unwrap();
        }
        // Control: the same request succeeds on an empty directory.
        set_junction(&empty, &elsewhere, FILE_WRITE_ATTRIBUTES).unwrap();
        fs::remove_dir(&empty).unwrap();
        let sound = child.join("sound.ogg");
        fs::write(&sound, b"verified").unwrap();
        let opened = open_local_sound_file(sound.to_str().unwrap()).unwrap();
        for parent in [&child, &selected, &directory.0] {
            for access in [FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA] {
                assert_eq!(
                    set_junction(parent, &elsewhere, access)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(ERROR_DIR_NOT_EMPTY)
                );
            }
        }
        assert_eq!(fs::read(&opened.resolved_path).unwrap(), b"verified");
    }

    #[test]
    #[cfg(windows)]
    fn parent_redirected_between_component_opens_is_rejected() {
        use windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES;
        let directory = Directory::new();
        let selected = directory.0.join("selected");
        let elsewhere = directory.0.join("elsewhere");
        fs::create_dir(&selected).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let sound = selected.join("sound.ogg");
        fs::write(&sound, b"selected").unwrap();
        fs::write(elsewhere.join("sound.ogg"), b"elsewhere").unwrap();
        let mut redirected = false;
        let result = open_observed(sound.to_str().unwrap(), |parent| {
            if parent.file_name() == selected.file_name() {
                // The child is not pinned yet: empty the parent and redirect it.
                fs::remove_file(&sound).unwrap();
                set_junction(&selected, &elsewhere, FILE_WRITE_ATTRIBUTES).unwrap();
                redirected = true;
            }
        });
        assert!(redirected);
        assert!(matches!(result, Err(LOCAL_SOUND_ERROR)));
        fs::remove_dir(&selected).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn differently_cased_paths_still_open() {
        let directory = Directory::new();
        let parent = directory.0.join("Selected");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("Sound.ogg"), b"fixture").unwrap();
        let upper = parent.join("Sound.ogg").to_str().unwrap().to_uppercase();
        assert!(open_local_sound_file(&upper).is_ok());
    }

    /// Request a junction on an existing directory with the given handle access.
    #[cfg(windows)]
    fn set_junction(link: &Path, target: &Path, access: u32) -> std::io::Result<()> {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        #[link(name = "kernel32")]
        extern "system" {
            fn DeviceIoControl(
                device: *mut std::ffi::c_void,
                code: u32,
                input: *const u8,
                input_size: u32,
                output: *mut u8,
                output_size: u32,
                returned: *mut u32,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        let handle = fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let substitute: Vec<u16> = r"\??\"
            .encode_utf16()
            .chain(target.as_os_str().encode_wide())
            .collect();
        let name_bytes = (substitute.len() * 2) as u16;
        let mut data = Vec::new();
        data.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        // Data length: four u16 offsets/lengths and both NUL-terminated names.
        data.extend_from_slice(&(name_bytes + 12).to_le_bytes());
        for field in [0, 0, name_bytes, name_bytes + 2, 0] {
            data.extend_from_slice(&u16::to_le_bytes(field));
        }
        for unit in substitute.into_iter().chain([0, 0]) {
            data.extend_from_slice(&unit.to_le_bytes());
        }
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle() as _,
                FSCTL_SET_REPARSE_POINT,
                data.as_ptr(),
                data.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn parent_delete_access_and_path_replacement_are_blocked_until_release() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };

        let directory = Directory::new();
        let parent = directory.0.join("selected");
        let moved = directory.0.join("moved");
        let replacement = directory.0.join("replacement");
        fs::create_dir(&parent).unwrap();
        fs::create_dir(&replacement).unwrap();
        let sound = parent.join("sound.ogg");
        fs::write(&sound, b"verified").unwrap();
        fs::write(replacement.join("sound.ogg"), b"replacement").unwrap();
        let opened = open_local_sound_file(sound.to_str().unwrap()).unwrap();
        let delete_access = || {
            fs::OpenOptions::new()
                .access_mode(DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&parent)
        };
        // ERROR_SHARING_VIOLATION, rather than a nonempty-directory/ACL error.
        assert_eq!(delete_access().unwrap_err().raw_os_error(), Some(32));
        assert_eq!(
            fs::rename(&parent, &moved).unwrap_err().raw_os_error(),
            Some(32)
        );
        assert!(fs::remove_dir(&parent).is_err());
        assert!(fs::rename(&replacement, &parent).is_err());
        assert_eq!(fs::read(&opened.resolved_path).unwrap(), b"verified");
        drop(opened);
        drop(delete_access().unwrap());
        fs::rename(&parent, &moved).unwrap();
        fs::rename(&replacement, &parent).unwrap();
        assert_eq!(fs::read(&sound).unwrap(), b"replacement");
        fs::remove_file(&sound).unwrap();
        fs::remove_dir(&parent).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn verified_url_keeps_leaf_and_parents_immutable() {
        let directory = Directory::new();
        let parent = directory.0.join("selected");
        fs::create_dir(&parent).unwrap();
        let sound = parent.join("sound.ogg");
        let bytes = transcode(wav(1, 2205)).unwrap();
        fs::write(&sound, &bytes).unwrap();
        let prepared = prepare_sound(sound.to_str().unwrap(), &directory.0.join("cache")).unwrap();
        let url = crate::vr::notification_audio_path(&prepared).unwrap();
        let used_path = reqwest::Url::parse(&url).unwrap().to_file_path().unwrap();
        assert!(fs::rename(&parent, directory.0.join("replaced")).is_err());
        assert!(fs::remove_file(&sound).is_err());
        assert!(fs::write(&sound, b"replacement").is_err());
        assert_eq!(fs::read(used_path).unwrap(), bytes);
    }

    struct Directory(std::path::PathBuf);
    impl Directory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("ditovr-audio-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn inspect(path: &str) -> (u8, u32, usize, f32) {
        let mut decoder = vorbis_rs::VorbisDecoder::new(File::open(path).unwrap()).unwrap();
        let (channels, rate) = (decoder.channels().get(), decoder.sampling_frequency().get());
        let (mut frames, mut energy) = (0, 0.0);
        while let Some(block) = decoder.decode_audio_block().unwrap() {
            frames += block.samples()[0].len();
            energy += block
                .samples()
                .iter()
                .flat_map(|channel| channel.iter())
                .map(|sample| sample.abs())
                .sum::<f32>();
        }
        (channels, rate, frames, energy)
    }
    fn wav(channels: u16, frames: u32) -> Vec<u8> {
        let data_size = frames * u32::from(channels) * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&22_050u32.to_le_bytes());
        bytes.extend_from_slice(&(22_050u32 * u32::from(channels) * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        for frame in 0..frames {
            let sample =
                ((frame as f32 * 660.0 * std::f32::consts::TAU / 22_050.0).sin() * 8_000.0) as i16;
            for _ in 0..channels {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        bytes
    }

    #[test]
    fn actual_mp3_files_decode_to_playable_vorbis_and_reuse_the_cache() {
        let directory = Directory::new();
        for (channels, bytes) in [
            (
                1,
                &include_bytes!("../tests/fixtures/audio/sine-1ch.mp3")[..],
            ),
            (
                2,
                &include_bytes!("../tests/fixtures/audio/sine-2ch.mp3")[..],
            ),
        ] {
            let source = directory.0.join(format!("通知音 #1 % {channels}.MP3"));
            fs::write(&source, bytes).unwrap();
            let original = source.to_str().unwrap();
            let output = prepare_sound(original, &directory.0.join("cache")).unwrap();
            let (decoded_channels, rate, frames, energy) = inspect(&output);
            assert_eq!(decoded_channels, channels);
            assert_eq!(rate, 22_050);
            assert!(
                (4_000..=8_000).contains(&frames),
                "decoded frames: {frames}"
            );
            assert!(energy > 1.0);
            assert_eq!(fs::read(&source).unwrap(), bytes);
            let modified = fs::metadata(&output).unwrap().modified().unwrap();
            assert_eq!(
                prepare_sound(original, &directory.0.join("cache")).unwrap(),
                output
            );
            assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), modified);
            fs::write(&output, b"OggS damaged cache").unwrap();
            assert_eq!(
                prepare_sound(original, &directory.0.join("cache")).unwrap(),
                output
            );
            assert!(inspect(&output).3 > 1.0);
        }
    }

    #[test]
    fn wav_changes_invalidate_cache_and_vorbis_sources_remain_unchanged() {
        let directory = Directory::new();
        let source = directory.0.join("sound.wav");
        let original = source.to_str().unwrap();
        fs::write(&source, wav(1, 2_205)).unwrap();
        let first = prepare_sound(original, &directory.0.join("cache")).unwrap();
        assert_eq!(inspect(&first).0, 1);
        fs::write(&source, wav(2, 4_410)).unwrap();
        let second = prepare_sound(original, &directory.0.join("cache")).unwrap();
        assert_ne!(first, second);
        let (_, rate, frames, energy) = inspect(&second);
        assert_eq!(rate, 22_050);
        assert_eq!(frames, 4_410);
        assert!(energy > 1.0);
        let bytes = fs::read(&second).unwrap();
        assert_eq!(
            prepare_sound(&second, &directory.0.join("cache")).unwrap(),
            second
        );
        assert_eq!(fs::read(second).unwrap(), bytes);
        let unrelated = directory.0.join("cache/user-recording.ogg");
        fs::write(&unrelated, b"preserve").unwrap();
        for index in 0..10 {
            fs::write(&source, wav(1, 1_000 + index)).unwrap();
            prepare_sound(original, &directory.0.join("cache")).unwrap();
        }
        assert_eq!(fs::read(&unrelated).unwrap(), b"preserve");
        assert_eq!(
            fs::read_dir(directory.0.join("cache")).unwrap().count(),
            MAX_CACHED_SOUNDS + 1
        );
    }

    #[test]
    fn relative_sound_path_error_names_the_file_picker() {
        let error = validate_sound_path("relative.wav").unwrap_err();
        assert!(error.contains("ファイルを選ぶ"));
        assert!(!error.contains("参照"));
    }

    #[test]
    fn missing_sound_file_error_names_the_file_picker() {
        let directory = Directory::new();
        let cache = directory.0.join("cache");
        for filename in ["missing.wav", "missing.mp3"] {
            let source = directory.0.join(filename);
            let sound = source.to_str().unwrap();
            validate_sound_path(sound).unwrap();
            let error = prepare_sound(sound, &cache).unwrap_err();
            assert!(error.contains("ファイルを選ぶ"));
            assert!(!error.contains("参照"));
        }
    }

    #[test]
    fn invalid_empty_and_oversized_files_do_not_create_cached_output() {
        let directory = Directory::new();
        let cache = directory.0.join("cache");
        let source = directory.0.join("bad.mp3");
        for bytes in [b"".as_slice(), b"not audio", b"OggS"] {
            fs::write(&source, bytes).unwrap();
            assert!(prepare_sound(source.to_str().unwrap(), &cache).is_err());
            assert!(!cache.exists());
        }
        File::create(&source)
            .unwrap()
            .set_len(MAX_INPUT_BYTES + 1)
            .unwrap();
        assert!(prepare_sound(source.to_str().unwrap(), &cache)
            .unwrap_err()
            .contains("16 MiB"));
        assert!(!cache.exists());
        for built_in in ["", "default", "error", "warning"] {
            assert_eq!(prepare_sound(built_in, &cache).unwrap(), built_in);
        }
    }
}
