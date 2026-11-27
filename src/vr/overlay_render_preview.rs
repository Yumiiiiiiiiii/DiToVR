//! Opt-in diagnostic exports using the production CPU renderer and Windows fonts.
use super::*;
use crate::vr::settings_page::{focus_item, select_tab, SettingId, SettingsTab};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    output.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = output.len();
    output.extend_from_slice(kind);
    output.extend_from_slice(data);
    output.extend_from_slice(&crc32(&output[start..]).to_be_bytes());
}

fn png(frame: &RgbaFrame) -> Vec<u8> {
    let mut scanlines = Vec::with_capacity(frame.pixels().len() + frame.height() as usize);
    for row in frame.pixels().chunks_exact(frame.width() as usize * 4) {
        scanlines.push(0); // PNG filter: None.
        scanlines.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    let count = scanlines.chunks(65535).len();
    for (index, block) in scanlines.chunks(65535).enumerate() {
        zlib.push(u8::from(index + 1 == count)); // DEFLATE stored block.
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in scanlines {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut output = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&frame.width().to_be_bytes());
    header.extend_from_slice(&frame.height().to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut output, b"IHDR", &header);
    chunk(&mut output, b"IDAT", &zlib);
    chunk(&mut output, b"IEND", &[]);
    output
}

fn export(dir: Option<&Path>) -> io::Result<()> {
    let Some(dir) = dir else {
        return Ok(());
    };
    let mut fonts = OverlayFonts::load_windows()?;
    fs::create_dir_all(dir)?;
    let save = |name: &str, frame: RgbaFrame| fs::write(dir.join(name), png(&frame));
    for (name, text) in [
        ("notification-short.png", "こんにちは！"),
        ("notification-long.png", "長いメッセージの折り返しを確認します。通知の内容が複数行になる場合も読みやすく表示されるか確認します。長いメッセージの折り返しを確認します。"),
        ("notification-emoji.png", "日本語のメッセージです 🎉😊✨"),
    ] {
        save(name, render_notification(&mut fonts, "Discord 通知", text))?;
    }
    let mut avatar = RgbaFrame::blank(64, 64, [95, 119, 193, 255]);
    for y in 0..64 {
        for x in 0..64 {
            let head = (x - 32_i32).pow(2) + (y - 25_i32).pow(2) < 13_i32.pow(2);
            let body = (x - 32_i32).pow(2) + (y - 62_i32).pow(2) < 23_i32.pow(2);
            if head || body {
                avatar.blend_pixel(x, y, [241, 224, 203, 255]);
            }
        }
    }
    let avatar_png = png(&avatar);
    save(
        "notification-avatar.png",
        render_notification_with_avatar(
            &mut fonts,
            "サンプル送信者",
            "通知本文",
            Some(&avatar_png),
        ),
    )?;
    save(
        "notification-avatar-default.png",
        render_notification_with_avatar(&mut fonts, "サンプル送信者", "通知本文", None),
    )?;
    save(
        "notification-avatar-invalid.png",
        render_notification_with_avatar(&mut fonts, "サンプル送信者", "通知本文", Some(b"invalid")),
    )?;
    save(
        "notification-long-name.png",
        render_notification_with_avatar(
            &mut fonts,
            "長い表示名の折り返しを確認するサンプルユーザー名長い表示名の折り返しを確認",
            "通知本文",
            Some(&avatar_png),
        ),
    )?;
    let page = SettingsPage::from_config(&crate::config::Config::default());
    let tab_notification = select_tab(&page, SettingsTab::Notification);
    let tab_overlay = select_tab(&page, SettingsTab::Overlay);
    let tab_behavior = select_tab(&page, SettingsTab::Behavior);
    let focused = focus_item(&page, SettingId::OverlayX).map_err(io::Error::other)?;
    let mut pointer_preview =
        render_settings_page_with_fonts(&mut fonts, &focused, &dashboard_hit_regions(&focused));
    let dot = render_dashboard_cursor_dot();
    for y in 0..8u32 {
        for x in 0..8u32 {
            let index = (((y * 4 + 2) * dot.width() + x * 4 + 2) * 4) as usize;
            let pixels = dot.pixels();
            pointer_preview.blend_pixel(
                636 + x as i32,
                396 + y as i32,
                [
                    pixels[index],
                    pixels[index + 1],
                    pixels[index + 2],
                    pixels[index + 3],
                ],
            );
        }
    }
    save("settings-pointer-preview.png", pointer_preview)?;
    let mut waiting = page.clone();
    waiting.last_warning = Some("操作中…".into());
    let mut error = page.clone();
    error.last_error = Some("設定を保存できませんでした。".into());
    for (name, page) in [
        ("settings-tab-notification.png", tab_notification),
        ("settings-tab-overlay.png", tab_overlay),
        ("settings-tab-behavior.png", tab_behavior),
        ("settings-default.png", page),
        ("settings-focus.png", focused),
        ("settings-waiting.png", waiting),
        ("settings-error.png", error),
    ] {
        let regions = dashboard_hit_regions(&page);
        save(
            name,
            render_settings_page_with_fonts(&mut fonts, &page, &regions),
        )?;
    }
    save(
        "dashboard-thumbnail.png",
        render_dashboard_thumbnail(Some(&mut fonts)),
    )
}

#[test]
#[ignore = "opt-in diagnostic image export"]
fn export_overlay_previews() -> io::Result<()> {
    let path = std::env::var_os("DITOVR_PREVIEW_DIR").map(PathBuf::from);
    export(path.as_deref())
}

#[test]
fn previews_require_an_output_directory_and_encode_png() -> io::Result<()> {
    export(None)?;
    let dir = std::env::temp_dir().join(format!(
        "ditovr-preview-test-{}-{}",
        std::process::id(),
        std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
    ));
    export(Some(&dir))?;
    for name in [
        "notification-short.png",
        "notification-long.png",
        "notification-emoji.png",
        "notification-avatar.png",
        "notification-avatar-default.png",
        "notification-avatar-invalid.png",
        "notification-long-name.png",
        "settings-tab-notification.png",
        "settings-tab-overlay.png",
        "settings-tab-behavior.png",
        "settings-default.png",
        "settings-focus.png",
        "settings-pointer-preview.png",
        "settings-waiting.png",
        "settings-error.png",
        "dashboard-thumbnail.png",
    ] {
        let file = fs::read(dir.join(name))?;
        assert!(file.starts_with(b"\x89PNG\r\n\x1a\n"));
        fs::remove_file(dir.join(name))?;
    }
    fs::remove_dir(dir)
}
