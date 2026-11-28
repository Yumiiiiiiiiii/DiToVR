use rodio::{Decoder, OutputStreamBuilder, Sink, Source, source::SineWave};
use std::{
    io::{Cursor, Read},
    path::{Path, PathBuf},
    time::Duration,
};

const FILE_PLAYBACK_LIMIT: Duration = Duration::from_secs(4);
const MAX_AUDIO_BYTES: u64 = 16 * 1024 * 1024;
const FILE_SIZE_ERROR: &str = "空ではない16 MiB以下のファイルを選んでください。";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    Silent,
    Chime,
    File,
}

pub fn play(sound: Sound, file: Option<PathBuf>, volume: f32) -> Result<(), &'static str> {
    if sound == Sound::Silent {
        return Err("通知音を選んでからテストしてください。");
    }
    if volume <= 0. {
        return Err("音量を1%以上にしてください。");
    }
    let decoder = if sound == Sound::File {
        let path = file.as_deref().ok_or("音声ファイルを選んでください。")?;
        Some(open_decoder(
            path,
            "音声を読み込めません。MP3・WAV・Ogg Vorbisを選んでください。",
        )?)
    } else {
        None
    };
    play_samples(
        volume.clamp(0., 100.) / 100.,
        "再生デバイスを開けません。Windowsの出力先を確認してください。",
        |sink| {
            if let Some(decoder) = decoder {
                sink.append(decoder.take_duration(FILE_PLAYBACK_LIMIT));
            } else {
                append_tone(sink, 740., 180, 0.18);
            }
        },
    )
}

pub fn audition(sound: &str, volume: f64) -> Result<(), &'static str> {
    if sound.is_empty() || volume <= 0. || !volume.is_finite() {
        return Err("通知音を選び、音量を1%以上にしてください。");
    }
    ditovr_core::audio::validate_sound_path(sound)?;
    let decoder = if matches!(sound, "default" | "error" | "warning") {
        None
    } else {
        Some(open_decoder(
            Path::new(sound),
            "音声をデコードできません。",
        )?)
    };
    play_samples(
        volume.clamp(0., 1.) as f32,
        "Windowsの再生デバイスを開けません。",
        |sink| {
            if let Some(decoder) = decoder {
                sink.append(decoder.take_duration(FILE_PLAYBACK_LIMIT));
            } else {
                let (first, second) = match sound {
                    "error" => (440., 330.),
                    "warning" => (660., 440.),
                    _ => (880., 1174.66),
                };
                append_tone(sink, first, 180, 0.12);
                append_tone(sink, second, 240, 0.10);
            }
        },
    )
}

/// Bound playback to one Windows audio worker, separate from the OpenVR worker.
pub fn play_notification(sound: &str, volume: f64) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PLAYING: AtomicBool = AtomicBool::new(false);
    struct Playback;
    impl Drop for Playback {
        fn drop(&mut self) {
            PLAYING.store(false, Ordering::Release);
        }
    }
    if sound.is_empty() || volume <= 0. || !volume.is_finite() {
        return false;
    }
    if PLAYING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let playback = Playback;
    let sound = sound.to_owned();
    std::thread::Builder::new()
        .name("native-notification-audio".into())
        .spawn(move || {
            let _playback = playback;
            if let Err(error) = audition(&sound, volume) {
                eprintln!("Native notification audio: {error}");
            }
        })
        .is_ok()
}

fn open_decoder(
    path: &Path,
    decode_error: &'static str,
) -> Result<Decoder<Cursor<Vec<u8>>>, &'static str> {
    let mut opened = ditovr_core::audio::open_local_sound_file(&path.to_string_lossy())?;
    let input = &mut opened.file;
    let bytes = input
        .metadata()
        .map_err(|_| "ファイルを確認できません。")?
        .len();
    if !(1..=MAX_AUDIO_BYTES).contains(&bytes) {
        return Err(FILE_SIZE_ERROR);
    }
    let mut data = Vec::with_capacity(bytes as usize + 1);
    input
        .take(MAX_AUDIO_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| decode_error)?;
    if !(1..=MAX_AUDIO_BYTES).contains(&(data.len() as u64)) {
        return Err(FILE_SIZE_ERROR);
    }
    Decoder::try_from(Cursor::new(data)).map_err(|_| decode_error)
}

fn append_tone(sink: &Sink, frequency: f32, milliseconds: u64, gain: f32) {
    sink.append(
        SineWave::new(frequency)
            .take_duration(Duration::from_millis(milliseconds))
            .amplify(gain),
    );
}

fn play_samples(
    volume: f32,
    device_error: &'static str,
    append: impl FnOnce(&Sink),
) -> Result<(), &'static str> {
    let mut stream = OutputStreamBuilder::open_default_stream().map_err(|_| device_error)?;
    stream.log_on_drop(false);
    let sink = Sink::connect_new(stream.mixer());
    sink.set_volume(volume);
    append(&sink);
    sink.sleep_until_end();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn audition_validates_before_opening_an_audio_device() {
        assert!(audition("", 0.6).unwrap_err().contains("通知音を選び"));
        assert!(audition("default", f64::NAN).unwrap_err().contains("音量"));
        assert!(
            audition("relative.wav", 0.6)
                .unwrap_err()
                .contains("ファイルを選ぶ")
        );
    }

    #[test]
    #[cfg(windows)]
    fn network_sound_is_rejected_before_playback() {
        let path = r"\\server\share\sound.ogg";
        assert!(audition(path, 0.6).unwrap_err().contains("選び直し"));
        assert!(
            play(Sound::File, Some(path.into()), 60.0)
                .unwrap_err()
                .contains("選び直し")
        );
    }

    #[test]
    fn file_playback_rejects_missing_empty_oversized_and_invalid_input() {
        use std::io::Write;

        let root = std::env::temp_dir().join(format!(
            "ditovr-audition-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("sound.wav");
        let sound = path.to_str().unwrap();
        let play_file = || play(Sound::File, Some(path.clone()), 60.).unwrap_err();
        let audition_file = || audition(sound, 0.6).unwrap_err();

        assert_eq!(
            play(Sound::File, None, 60.),
            Err("音声ファイルを選んでください。")
        );
        assert!(play_file().contains("選び直して"));
        assert!(audition_file().contains("選び直して"));

        for size in [0, MAX_AUDIO_BYTES + 1] {
            File::create(&path).unwrap().set_len(size).unwrap();
            assert_eq!(play_file(), FILE_SIZE_ERROR);
            assert_eq!(audition_file(), FILE_SIZE_ERROR);
        }
        let mut file = File::create(&path).unwrap();
        file.set_len(0).unwrap();
        file.write_all(b"invalid audio").unwrap();
        drop(file);
        assert!(play_file().contains("音声を読み込めません"));
        assert!(audition_file().contains("音声をデコードできません"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
