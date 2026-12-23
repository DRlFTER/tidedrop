//! The small pieces of Windows the tray app needs.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rqs_lib::Visibility;
use windows::core::{w, HSTRING};
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, MessageBoxW, SystemParametersInfoW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    SPI_GETWORKAREA, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};
use windows_registry::CURRENT_USER;

const SETTINGS_KEY: &str = r"Software\Tidedrop";
/// Where versions up to 1.0.0, named "Quick Share", kept the settings
const OLD_SETTINGS_KEY: &str = r"Software\QuickShare";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Tidedrop";

pub fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Tidedrop").join("tidedrop.log")
}

pub fn init_logging() -> anyhow::Result<()> {
    let path = log_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // The app runs for weeks, so don't let the log grow forever
    let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1024 * 1024);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(!too_big)
        .truncate(too_big)
        .open(&path)?;

    // The per-chunk transfer logs are far too chatty for a background app
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "info,rqs_lib::hdl::inbound=warn,mdns_sd=error,polling=error,btleplug=warn".into()
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .init();

    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
    Ok(())
}

pub fn error_box(body: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(body),
            w!("Tidedrop"),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

fn shell_open(target: &str) {
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_folder(path: &Path) {
    if path.is_dir() {
        // The closing backslash matters: without it, the shell may run a
        // "name.bat" lying next to the folder "name"
        let mut target = path.to_string_lossy().into_owned();
        if !target.ends_with('\\') {
            target.push('\\');
        }
        shell_open(&target);
    }
}

/// Only web links: the text comes from another device, and the shell would
/// happily run a program or a custom protocol.
pub fn is_web_link(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn open_web_link(url: &str) {
    if is_web_link(url) {
        shell_open(url);
    }
}

/// The first start after the rename copies the settings across, so the device
/// name, the switches and the network a phone has joined carry over. The old
/// ones are left as they are.
pub fn adopt_old_settings() {
    if CURRENT_USER.open(SETTINGS_KEY).is_ok() {
        return;
    }
    let Ok(old) = CURRENT_USER.open(OLD_SETTINGS_KEY) else {
        return;
    };
    let copied = CURRENT_USER.create(SETTINGS_KEY).and_then(|new| {
        for name in ["DeviceName", "NetworkName", "NetworkPassword"] {
            if let Ok(value) = old.get_string(name) {
                new.set_string(name, &value)?;
            }
        }
        for name in ["Hidden", "Direct"] {
            if let Ok(value) = old.get_u32(name) {
                new.set_u32(name, value)?;
            }
        }
        Ok(())
    });
    if let Err(e) = copied {
        log::warn!("Couldn't copy the old settings: {e}");
    }
}

pub fn saved_visibility() -> Visibility {
    let hidden = CURRENT_USER
        .open(SETTINGS_KEY)
        .and_then(|k| k.get_u32("Hidden"))
        .is_ok_and(|v| v != 0);
    if hidden {
        Visibility::Invisible
    } else {
        Visibility::Visible
    }
}

/// "For 10 minutes" is saved as hidden, because that's where it ends up.
pub fn save_visibility(visibility: Visibility) {
    let hidden = u32::from(visibility != Visibility::Visible);
    if let Err(e) = CURRENT_USER
        .create(SETTINGS_KEY)
        .and_then(|k| k.set_u32("Hidden", hidden))
    {
        log::warn!("Couldn't save visibility: {e}");
    }
}

/// Only be found over Bluetooth, so transfers always use the direct link.
/// On unless the user switched it off.
pub fn saved_direct() -> bool {
    CURRENT_USER
        .open(SETTINGS_KEY)
        .and_then(|k| k.get_u32("Direct"))
        .map_or(true, |v| v != 0)
}

pub fn save_direct(on: bool) {
    if let Err(e) = CURRENT_USER
        .create(SETTINGS_KEY)
        .and_then(|k| k.set_u32("Direct", u32::from(on)))
    {
        log::warn!("Couldn't save the direct link setting: {e}");
    }
}

const COPY_VALUE: &str = "CopyReceived";

/// Put what arrives on the clipboard. `None` until the user has been asked,
/// and nothing is copied until they say yes.
pub fn saved_copy_received() -> Option<bool> {
    CURRENT_USER
        .open(SETTINGS_KEY)
        .and_then(|k| k.get_u32(COPY_VALUE))
        .ok()
        .map(|v| v != 0)
}

pub fn save_copy_received(on: bool) {
    if let Err(e) = CURRENT_USER
        .create(SETTINGS_KEY)
        .and_then(|k| k.set_u32(COPY_VALUE, u32::from(on)))
    {
        log::warn!("Couldn't save the clipboard setting: {e}");
    }
}

const FOLDER_VALUE: &str = "DownloadFolder";

/// Where received files go. `None` for Downloads.
pub fn saved_download_folder() -> Option<PathBuf> {
    CURRENT_USER
        .open(SETTINGS_KEY)
        .and_then(|k| k.get_string(FOLDER_VALUE))
        .ok()
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
}

pub fn save_download_folder(folder: Option<&Path>) {
    let saved = CURRENT_USER
        .create(SETTINGS_KEY)
        .and_then(|key| match folder {
            Some(folder) => key.set_string(FOLDER_VALUE, &folder.to_string_lossy()),
            // Not there is the same as removed
            None => {
                let _ = key.remove_value(FOLDER_VALUE);
                Ok(())
            }
        });
    if let Err(e) = saved {
        log::warn!("Couldn't save the folder: {e}");
    }
}

pub fn starts_with_windows() -> bool {
    CURRENT_USER
        .open(RUN_KEY)
        .and_then(|k| k.get_string(RUN_VALUE))
        .is_ok()
}

pub fn set_start_with_windows(enable: bool) -> anyhow::Result<()> {
    let key = CURRENT_USER.create(RUN_KEY)?;
    if enable {
        let exe = std::env::current_exe()?;
        key.set_string(RUN_VALUE, &format!("\"{}\" --background", exe.display()))?;
    } else {
        key.remove_value(RUN_VALUE)?;
    }
    Ok(())
}

const EXPLORER_KEY: &str = r"Software\Classes\*\shell\Tidedrop";
/// The same entry on folders
const EXPLORER_FOLDER_KEY: &str = r"Software\Classes\Directory\shell\Tidedrop";

pub fn in_explorer_menu() -> bool {
    CURRENT_USER.open(EXPLORER_KEY).is_ok()
}

/// "Send with Tidedrop" when right-clicking files and folders. On Windows 11 it
/// sits under "Show more options"; the first menu only takes packaged apps.
pub fn set_explorer_menu(enable: bool) -> anyhow::Result<()> {
    if !enable {
        // Not there is the same as removed
        let _ = CURRENT_USER.remove_tree(EXPLORER_FOLDER_KEY);
        CURRENT_USER.remove_tree(EXPLORER_KEY)?;
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let exe = exe.display();
    for entry in [EXPLORER_KEY, EXPLORER_FOLDER_KEY] {
        let key = CURRENT_USER.create(entry)?;
        key.set_string("MUIVerb", "Send with Tidedrop")?;
        key.set_string("Icon", &format!("\"{exe}\",0"))?;
        // One launch per selected item; the running app collects them
        key.set_string("MultiSelectModel", "Player")?;
        CURRENT_USER
            .create(format!(r"{entry}\command"))?
            .set_string("", &format!("\"{exe}\" --send \"%1\""))?;
    }
    Ok(())
}

/// Versions up to 1.1.0 added the entry for files only. Add the folder one, if
/// the files entry is this copy's own.
pub fn update_explorer_menu() {
    if CURRENT_USER.open(EXPLORER_FOLDER_KEY).is_ok() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let ours = CURRENT_USER
        .open(format!(r"{EXPLORER_KEY}\command"))
        .and_then(|k| k.get_string(""))
        .is_ok_and(|command| command.starts_with(&format!("\"{}\"", exe.display())));
    if ours {
        if let Err(e) = set_explorer_menu(true) {
            log::warn!("Couldn't add the folder entry to Explorer: {e}");
        }
    }
}

/// `--register-startup` and `--register-explorer`: turn those tray options on
/// and exit, for the setup program. False if neither was given.
pub fn register(args: &[String]) -> anyhow::Result<bool> {
    let startup = args.iter().any(|a| a == "--register-startup");
    let explorer = args.iter().any(|a| a == "--register-explorer");
    if startup {
        set_start_with_windows(true)?;
    }
    if explorer {
        set_explorer_menu(true)?;
    }
    Ok(startup || explorer)
}

pub fn show_in_folder(path: &Path) {
    if path.exists() {
        // raw_arg: explorer wants the quotes after the comma, not around it all
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
    }
}

/// Open a received file, but only a kind that can't run code. Anything else is
/// shown in its folder, so the user decides.
pub fn open_received(path: &Path) {
    if path.is_dir() {
        return open_folder(path);
    }
    const SAFE: &[&str] = &[
        "jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "mp4", "mov", "mkv", "webm", "mp3",
        "m4a", "wav", "flac", "ogg", "pdf", "txt",
    ];
    let safe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SAFE.contains(&e.to_ascii_lowercase().as_str()));
    if safe && path.is_file() {
        shell_open(&path.to_string_lossy());
    } else {
        show_in_folder(path);
    }
}

/// The user's accent colour, in the shades Windows uses on light and dark.
#[derive(Clone, Copy)]
pub struct Accent {
    pub light: [u8; 3],
    pub dark: [u8; 3],
}

pub fn accent() -> Accent {
    let shade = |kind: UIColorType, fallback: [u8; 3]| {
        UISettings::new()
            .and_then(|s| s.GetColorValue(kind))
            .map(|c| [c.R, c.G, c.B])
            .unwrap_or(fallback)
    };
    Accent {
        light: shade(UIColorType::AccentDark1, [0x00, 0x5f, 0xb8]),
        dark: shade(UIColorType::AccentLight2, [0x60, 0xcd, 0xff]),
    }
}

/// The primary screen minus the taskbar, in physical pixels.
pub fn work_area() -> RECT {
    let mut area = RECT::default();
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut area as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    area
}

pub fn cursor() -> (i32, i32) {
    let mut at = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut at);
    }
    (at.x, at.y)
}

const NAME_VALUE: &str = "DeviceName";

pub fn saved_device_name() -> Option<String> {
    CURRENT_USER
        .open(SETTINGS_KEY)
        .and_then(|key| key.get_string(NAME_VALUE))
        .ok()
}

pub fn save_device_name(name: Option<&str>) {
    let saved = CURRENT_USER
        .create(SETTINGS_KEY)
        .and_then(|key| match name {
            Some(name) => key.set_string(NAME_VALUE, name),
            // Not there is the same as removed
            None => {
                let _ = key.remove_value(NAME_VALUE);
                Ok(())
            }
        });
    if let Err(e) = saved {
        log::warn!("Couldn't save the device name: {e}");
    }
}

/// The name and password of this PC's own Wi-Fi network. Made up once and
/// kept, so a phone that joined it before rejoins without asking again.
pub fn own_network_credentials() -> (String, String) {
    let key = CURRENT_USER.create(SETTINGS_KEY);
    if let Ok(key) = &key {
        if let (Ok(ssid), Ok(password)) = (key.get_string("NetworkName"), key.get_string("NetworkPassword")) {
            if !ssid.is_empty() && password.len() >= 8 {
                return (ssid, password);
            }
        }
    }

    // No digits or letters that are easy to mix up when typed from the screen
    const LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let random = |n: usize| -> String {
        use std::hash::{BuildHasher, RandomState};
        (0..n)
            .map(|i| LETTERS[(RandomState::new().hash_one(i) % LETTERS.len() as u64) as usize] as char)
            .collect()
    };
    let ssid = format!("Tidedrop-{}", random(4).to_uppercase());
    let password = random(12);
    match &key {
        Ok(key) => {
            let _ = key.set_string("NetworkName", &ssid);
            let _ = key.set_string("NetworkPassword", &password);
        }
        Err(e) => log::warn!("Couldn't save the network name: {e}"),
    }
    (ssid, password)
}

/// Windows' own thumbnail of a file (the one Explorer shows): works for
/// videos and HEIC photos, which the image crate can't decode. RGBA pixels.
/// Runs on a worker thread.
pub fn shell_thumbnail(path: &str, size: i32) -> Option<(u32, u32, Vec<u8>)> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
        SIIGBF_THUMBNAILONLY,
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        // Only a real thumbnail, never the file type's icon
        let bitmap = factory
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY)
            .ok()?;

        let mut info = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut info as *mut _ as *mut _),
        );
        let (width, height) = (info.bmWidth, info.bmHeight.abs());
        let mut pixels = vec![0u8; (width * height * 4).max(0) as usize];
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative: rows top to bottom
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = GetDC(None);
        let lines = if got > 0 && width > 0 && height > 0 {
            GetDIBits(
                dc,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut header,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        ReleaseDC(None, dc);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        if lines == 0 {
            return None;
        }

        // BGRA to RGBA. Photo thumbnails often leave alpha at zero.
        let opaque = pixels.chunks_exact(4).all(|p| p[3] == 0);
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            if opaque {
                p[3] = 255;
            }
        }
        Some((width as u32, height as u32, pixels))
    }
}

/// What Ctrl+V should add: files copied in Explorer as they are; a copied
/// picture or text saved as a file in a temporary folder first.
pub fn clipboard_files() -> anyhow::Result<Vec<String>> {
    let mut clipboard = arboard::Clipboard::new()?;
    if let Ok(files) = clipboard.get().file_list() {
        if !files.is_empty() {
            return Ok(files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect());
        }
    }

    let folder = std::env::temp_dir().join("Tidedrop");
    std::fs::create_dir_all(&folder)?;
    let stamp = {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!(
            "{}-{:02}-{:02} {:02}.{:02}.{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        )
    };

    if let Ok(image) = clipboard.get_image() {
        let pixels = image::RgbaImage::from_raw(
            image.width as u32,
            image.height as u32,
            image.bytes.into_owned(),
        )
        .ok_or_else(|| anyhow::anyhow!("the copied picture is malformed"))?;
        let path = folder.join(format!("Pasted image {stamp}.png"));
        pixels.save(&path)?;
        return Ok(vec![path.to_string_lossy().into_owned()]);
    }

    if let Ok(text) = clipboard.get_text() {
        // Paths copied as text ("Copy as path" in Explorer) mean those files
        let paths: Vec<String> = text
            .lines()
            .map(|l| l.trim().trim_matches('"').to_owned())
            .filter(|l| !l.is_empty())
            .collect();
        // A full path only: a copied word mustn't pick up a folder of that name
        let is_item = |p: &String| {
            let p = Path::new(p);
            p.is_absolute() && (p.is_file() || (p.is_dir() && p.parent().is_some()))
        };
        if !paths.is_empty() && paths.iter().all(is_item) {
            return Ok(paths);
        }
        if !text.trim().is_empty() {
            let path = folder.join(format!("Pasted text {stamp}.txt"));
            std::fs::write(&path, text)?;
            return Ok(vec![path.to_string_lossy().into_owned()]);
        }
    }
    Ok(Vec::new())
}
