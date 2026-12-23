//! Puts what was just received on the clipboard, ready to paste anywhere.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use arboard::SetExtWindows;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP};
use windows::Win32::UI::Shell::DROPFILES;

/// Bigger pictures are scaled down for pasting; the file itself is untouched
const MAX_PIXELS: u64 = 16_000_000;
/// Bigger ones aren't decoded at all
const TOO_MANY_PIXELS: u64 = 100_000_000;

pub enum Received {
    /// Files and folders in the download folder
    Files(Vec<String>),
    /// Text, a link or (`private`) a Wi-Fi password
    Text { text: String, private: bool },
}

pub fn put(what: &Received) -> anyhow::Result<()> {
    match what {
        Received::Files(paths) => put_files(paths),
        Received::Text { text, private } => Ok(put_text(text, *private)?),
    }
}

/// A password is kept out of clipboard history and cloud sync.
fn put_text(text: &str, private: bool) -> Result<(), arboard::Error> {
    let mut clipboard = arboard::Clipboard::new()?;
    let mut set = clipboard.set();
    if private {
        set = set.exclude_from_history().exclude_from_cloud();
    }
    set.text(text)
}

/// As if copied in Explorer, so pasting into a folder or a chat adds the files.
/// A single picture also goes on as a picture, for editors and documents.
fn put_files(paths: &[String]) -> anyhow::Result<()> {
    let list = drop_list(paths);
    let picture = match paths {
        [one] => picture(Path::new(one)),
        _ => None,
    };

    // Another app may have it open for a moment
    let mut tries = 0;
    while let Err(e) = unsafe { OpenClipboard(None) } {
        tries += 1;
        if tries == 20 {
            return Err(e).context("the clipboard is in use");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let done = unsafe {
        EmptyClipboard().and_then(|()| {
            set(CF_HDROP.0.into(), &list)?;
            if let Some(picture) = &picture {
                // The files are on already, so this much is a bonus
                if let Err(e) = set(CF_DIB.0.into(), picture) {
                    log::warn!("Couldn't copy the picture itself: {e}");
                }
            }
            Ok(())
        })
    };
    unsafe {
        let _ = CloseClipboard();
    }
    Ok(done?)
}

/// The bytes in a block Windows can take ownership of.
pub unsafe fn global(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
    let at = GlobalLock(memory);
    if at.is_null() {
        let error = windows::core::Error::from_win32();
        let _ = GlobalFree(Some(memory));
        return Err(error);
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), at.cast::<u8>(), bytes.len());
    // Reports an "error" once nothing holds the lock any more
    let _ = GlobalUnlock(memory);
    Ok(memory)
}

/// Hand one format to the clipboard, which must be open.
unsafe fn set(format: u32, bytes: &[u8]) -> windows::core::Result<()> {
    let memory = global(bytes)?;
    // The clipboard owns the memory from here, unless it refuses it
    if let Err(e) = SetClipboardData(format, Some(HANDLE(memory.0))) {
        let _ = GlobalFree(Some(memory));
        return Err(e);
    }
    Ok(())
}

/// A CF_HDROP block: a header, then each path null-terminated, then one more.
fn drop_list(paths: &[String]) -> Vec<u8> {
    let header = std::mem::size_of::<DROPFILES>();
    let mut bytes = vec![0u8; header];
    // DROPFILES: where the names start, then (all zero) the drop point and
    // flags, the last of which says the names are UTF-16
    bytes[..4].copy_from_slice(&(header as u32).to_le_bytes());
    bytes[header - 4..].copy_from_slice(&1u32.to_le_bytes());
    for path in paths {
        for unit in Path::new(path).as_os_str().encode_wide().chain([0]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

/// A received picture as a CF_DIB block, upright. None for anything else.
fn picture(path: &Path) -> Option<Vec<u8>> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    // Not GIF: apps would paste a still instead of the animation
    if !matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp") || !path.is_file() {
        return None;
    }
    let mut decoder = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .ok()?
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels > TOO_MANY_PIXELS {
        return None;
    }
    // Phones save photos sideways and note which way is up
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    if pixels > MAX_PIXELS {
        let scale = (MAX_PIXELS as f64 / pixels as f64).sqrt();
        let fit = |side: u32| (f64::from(side) * scale) as u32;
        image = image.thumbnail(fit(image.width()), fit(image.height()));
    }
    Some(dib(&image.to_rgba8()))
}

/// A BITMAPINFOHEADER and 32-bit BGRA rows, bottom one first.
fn dib(image: &image::RgbaImage) -> Vec<u8> {
    let (width, height) = image.dimensions();
    let size = width as usize * height as usize * 4;
    let mut bytes = Vec::with_capacity(40 + size);
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.extend_from_slice(&(width as i32).to_le_bytes());
    bytes.extend_from_slice(&(height as i32).to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // planes
    bytes.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    bytes.extend_from_slice(&0u32.to_le_bytes()); // uncompressed
    bytes.extend_from_slice(&(size as u32).to_le_bytes());
    bytes.extend_from_slice(&[0; 16]); // resolution and palette: unused

    for row in image.rows().rev() {
        for pixel in row {
            let [r, g, b, a] = pixel.0;
            // Many apps ignore transparency here, so put it on white
            let flat = |c: u8| ((u32::from(c) * u32::from(a) + 255 * (255 - u32::from(a))) / 255) as u8;
            bytes.extend_from_slice(&[flat(b), flat(g), flat(r), 255]);
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_list_ends_with_two_nulls() {
        let bytes = drop_list(&["C:\\a".to_owned(), "C:\\b".to_owned()]);
        assert_eq!(std::mem::size_of::<DROPFILES>(), 20);
        assert_eq!(bytes[0], 20);
        assert_eq!(bytes[16], 1);
        let names: Vec<u16> = bytes[20..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&names).unwrap(), "C:\\a\0C:\\b\0\0");
    }

    #[test]
    fn a_dib_is_bottom_up_bgra() {
        let mut image = image::RgbaImage::new(1, 2);
        image.put_pixel(0, 0, image::Rgba([10, 20, 30, 255]));
        image.put_pixel(0, 1, image::Rgba([0, 0, 0, 0]));
        let bytes = dib(&image);
        assert_eq!(bytes.len(), 40 + 8);
        // The bottom row comes first; transparent turns white
        assert_eq!(&bytes[40..], &[255, 255, 255, 255, 30, 20, 10, 255]);
    }
}
