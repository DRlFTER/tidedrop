use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use get_if_addrs::get_if_addrs;
use hkdf::Hkdf;
use num_bigint::{BigUint, ToBigInt};
use p256::elliptic_curve::rand_core::OsRng;
use p256::{PublicKey, SecretKey};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use ts_rs::TS;

use crate::CUSTOM_DOWNLOAD;

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize, TS)]
#[ts(export)]
#[allow(dead_code)]
pub enum DeviceType {
    Unknown = 0,
    Phone = 1,
    Tablet = 2,
    Laptop = 3,
}

#[allow(dead_code)]
impl DeviceType {
    pub fn from_raw_value(value: u8) -> Self {
        match value {
            0 => DeviceType::Unknown,
            1 => DeviceType::Phone,
            2 => DeviceType::Tablet,
            3 => DeviceType::Laptop,
            _ => DeviceType::Unknown,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct RemoteDeviceInfo {
    pub name: String,
    pub device_type: DeviceType,
}

impl RemoteDeviceInfo {
    pub fn serialize(&self) -> Vec<u8> {
        // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bit)
        let mut endpoint_info: Vec<u8> = vec![((self.device_type.clone() as u8) << 1) & 0b111];

        // 16 bytes: unknown random bytes
        endpoint_info.extend((0..16).map(|_| rand::rng().random_range(0..=255)));

        // Device name in UTF-8 prefixed with 1-byte length
        let mut name_chars = self.name.as_bytes().to_vec();
        if name_chars.len() > 255 {
            name_chars.truncate(255);
        }
        endpoint_info.push(name_chars.len() as u8);
        endpoint_info.extend(name_chars);

        endpoint_info
    }
}

pub fn gen_mdns_name(endpoint_id: [u8; 4]) -> String {
    let mut name_b = Vec::new();

    let pcp: [u8; 1] = [0x23];
    name_b.extend_from_slice(&pcp);

    name_b.extend_from_slice(&endpoint_id);

    let service_id: [u8; 3] = [0xFC, 0x9F, 0x5E];
    name_b.extend_from_slice(&service_id);

    let unknown_bytes: [u8; 2] = [0x00, 0x00];
    name_b.extend_from_slice(&unknown_bytes);

    URL_SAFE_NO_PAD.encode(&name_b)
}

/// Random bytes in the endpoint info that stay the same while we run
static ENDPOINT_IDENTITY: std::sync::LazyLock<[u8; 16]> =
    std::sync::LazyLock::new(|| rand::rng().random());

/// Who we are, as shown to nearby devices. The same bytes go in the mDNS record
/// and the Bluetooth beacon.
pub fn endpoint_info(device_type: u8, device_name: &str) -> Vec<u8> {
    let mut record = Vec::new();

    // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bits)
    // Device types: unknown=0, phone=1, tablet=2, laptop=3
    record.push(device_type << 1);
    record.extend_from_slice(ENDPOINT_IDENTITY.as_slice());

    let name = device_name.as_bytes();
    let name = &name[..name.len().min(255)];
    record.push(name.len() as u8);
    record.extend_from_slice(name);
    record
}

pub fn gen_mdns_endpoint_info(device_type: u8, device_name: &str) -> String {
    URL_SAFE_NO_PAD.encode(endpoint_info(device_type, device_name))
}

/// What another device says about itself in its mDNS record
#[derive(Debug, PartialEq)]
pub struct FoundInfo {
    pub device_type: DeviceType,
    /// Absent while the device is hidden
    pub name: Option<String>,
    /// Sent after the device scanned a QR code
    pub qr_data: Option<Vec<u8>>,
}

pub fn parse_mdns_endpoint_info(encoded_str: &str) -> Result<FoundInfo, anyhow::Error> {
    let bytes = URL_SAFE_NO_PAD.decode(encoded_str)?;
    if bytes.len() < 17 {
        return Err(anyhow!("Invalid data length"));
    }

    let device_type = DeviceType::from_raw_value((bytes[0] >> 1) & 0x7);
    let mut rest = &bytes[17..];
    let mut name = None;
    // Bit 4 set means hidden: no name follows
    if bytes[0] & 0x10 == 0 {
        let (&length, after) = rest.split_first().ok_or_else(|| anyhow!("No name"))?;
        let text = after
            .get(..length as usize)
            .ok_or_else(|| anyhow!("Invalid name length"))?;
        name = Some(String::from_utf8(text.to_vec())?);
        rest = &after[length as usize..];
    }

    // Then records of type, length, value
    let mut qr_data = None;
    while let [kind, length, after @ ..] = rest {
        let Some(value) = after.get(..*length as usize) else {
            break;
        };
        if *kind == 1 {
            qr_data = Some(value.to_vec());
        }
        rest = &after[*length as usize..];
    }

    Ok(FoundInfo {
        device_type,
        name,
        qr_data,
    })
}

pub async fn stream_read_exact(
    socket: &mut TcpStream,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    match socket.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// How often a running transfer tells the front end how far it has got. Every
/// chunk would be 10-20 messages a second on a fast link, for no visible gain.
pub const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// AES-256-CBC with PKCS#7 padding, as the secure channel uses it. The
/// RustCrypto implementation uses the CPU's AES instructions (about 15x faster
/// than the libaes crate used before, same output).
pub fn aes_cbc_encrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, anyhow::Error> {
    let key = key.get(..32).ok_or_else(|| anyhow!("AES key too short"))?;
    let enc = cbc::Encryptor::<aes::Aes256>::new_from_slices(key, iv)
        .map_err(|e| anyhow!("AES setup: {e}"))?;
    Ok(enc.encrypt_padded_vec_mut::<Pkcs7>(data))
}

pub fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, anyhow::Error> {
    let key = key.get(..32).ok_or_else(|| anyhow!("AES key too short"))?;
    let dec = cbc::Decryptor::<aes::Aes256>::new_from_slices(key, iv)
        .map_err(|e| anyhow!("AES setup: {e}"))?;
    dec.decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| anyhow!("AES: bad padding"))
}

pub fn gen_ecdsa_keypair() -> (SecretKey, PublicKey) {
    let secret_key = SecretKey::random(&mut OsRng);
    let public_key = secret_key.public_key();

    (secret_key, public_key)
}

pub fn encode_point(unsigned: Bytes) -> Result<Vec<u8>, anyhow::Error> {
    let big_int = BigUint::from_bytes_be(&unsigned)
        .to_bigint()
        .ok_or_else(|| anyhow!("Failed to convert to bigint"))?;

    Ok(big_int.to_signed_bytes_be())
}

pub fn hkdf_extract_expand(
    salt: &[u8],
    input: &[u8],
    info: &[u8],
    output_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), input);
    let mut okm = vec![0u8; output_len];
    hkdf.expand(info, &mut okm)
        .map_err(|e| anyhow!("HKDF expand failed: {}", e))?;
    Ok(okm)
}

pub fn to_four_digit_string(bytes: &Vec<u8>) -> String {
    let k_hash_modulo = 9973;
    let k_hash_base_multiplier = 31;

    let mut hash = 0;
    let mut multiplier = 1;
    for &byte in bytes {
        let byte = byte as i8 as i32;
        hash = (hash + byte * multiplier) % k_hash_modulo;
        multiplier = (multiplier * k_hash_base_multiplier) % k_hash_modulo;
    }

    format!("{:04}", hash.abs())
}

pub fn gen_random(size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    rand::rng().fill_bytes(&mut data);

    data
}

/// The folder the user picked, or Downloads if there is none or it's gone (a
/// drive that was unplugged, say).
pub fn get_download_dir() -> PathBuf {
    let cdown = CUSTOM_DOWNLOAD.read();
    match cdown {
        Ok(mg) => {
            if let Some(dir) = mg.as_ref().filter(|dir| dir.is_dir()) {
                return dir.to_path_buf();
            }
        }
        Err(_) => {
            // TODO
        }
    }

    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(dd) = user_dirs.download_dir() {
            return dd.to_path_buf();
        }

        return user_dirs.home_dir().to_path_buf();
    }

    Path::new("/").to_path_buf()
}

/// Reduce a sender-supplied file name to a plain name that is safe to create
/// inside the download folder: no directories, drive letters or device names.
pub fn sanitize_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut safe: String = last
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    // Windows drops trailing dots and spaces, which would turn ".. " into ".."
    safe.truncate(safe.trim_end_matches(['.', ' ']).len());
    if safe.is_empty() {
        return "file".to_owned();
    }

    let stem = safe.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered_device = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| c.is_ascii_digit());
    if numbered_device || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        safe.insert(0, '_');
    }
    safe
}

/// The most files one folder may hold to be sent. They are all listed in a
/// single message before the transfer starts, which has a size limit.
pub const MAX_FOLDER_FILES: usize = 5000;

/// How deep incoming folders are followed
const MAX_FOLDER_DEPTH: usize = 32;

/// The files that sending `path` consists of. A file in a picked folder comes
/// with the folder it sits in, relative to what was picked and '/'-separated
/// ("Holiday/Day 1"). Empty folders can't be sent: only files travel.
pub fn files_to_send(path: &Path) -> std::io::Result<Vec<(PathBuf, Option<String>)>> {
    use std::io::{Error, ErrorKind};

    let kind = std::fs::metadata(path)?;
    if kind.is_file() {
        return Ok(vec![(path.to_path_buf(), None)]);
    }
    if !kind.is_dir() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a file or folder"));
    }
    // A whole drive has no name of its own
    let top = path
        .file_name()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "a whole drive can't be sent"))?
        .to_string_lossy()
        .into_owned();

    let mut found = Vec::new();
    let mut folders = vec![(path.to_path_buf(), top)];
    while let Some((folder, inside)) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            // Links and junctions are neither: they can lead anywhere, even in circles
            let kind = entry.file_type()?;
            if kind.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                folders.push((entry.path(), format!("{inside}/{name}")));
            } else if kind.is_file() {
                if found.len() == MAX_FOLDER_FILES {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("it has more than {MAX_FOLDER_FILES} files; zip it first"),
                    ));
                }
                found.push((entry.path(), Some(inside.clone())));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Where each incoming file goes under `root`. `files` holds each file's name
/// and parent folder as the other device sent them, so neither is trusted as a
/// path. Nothing that already exists is written over: a taken folder or file
/// name gets a number in front.
pub fn plan_destinations(
    root: &Path,
    files: &[(&str, &str)],
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    // Windows ignores case, so names that differ only in case collide
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let free = |folder: &Path, name: &str, taken: &HashSet<String>| {
        let mut dest = folder.join(name);
        let mut counter = 1;
        while exists(&dest) || taken.contains(&key(&dest)) {
            dest = folder.join(format!("{counter}_{name}"));
            counter += 1;
        }
        dest
    };

    let parents: Vec<Vec<String>> = files
        .iter()
        .map(|(_, parent)| {
            parent
                .split(['/', '\\'])
                .filter(|part| !matches!(*part, "" | "." | ".."))
                .take(MAX_FOLDER_DEPTH)
                .map(sanitize_file_name)
                .collect()
        })
        .collect();

    // Folders first, so that a loose file can't take a folder's name
    let mut taken = HashSet::new();
    let mut tops: HashMap<String, PathBuf> = HashMap::new();
    let folders: Vec<PathBuf> = parents
        .iter()
        .map(|parts| {
            let Some((top, rest)) = parts.split_first() else {
                return root.to_path_buf();
            };
            let mut folder = tops
                .entry(top.to_lowercase())
                .or_insert_with(|| {
                    let dest = free(root, top, &taken);
                    taken.insert(key(&dest));
                    dest
                })
                .clone();
            for part in rest {
                folder.push(part);
                taken.insert(key(&folder));
            }
            folder
        })
        .collect();

    files
        .iter()
        .zip(folders)
        .map(|((name, _), folder)| {
            let dest = free(&folder, &sanitize_file_name(name), &taken);
            taken.insert(key(&dest));
            dest
        })
        .collect()
}

/// Stop mDNS from using link-local (169.254.x.x) addresses. Windows creates
/// these for its virtual Wi-Fi Direct adapters; a phone can't reach them.
pub fn skip_unusable_interfaces(daemon: &mdns_sd::ServiceDaemon) {
    let _ = daemon.disable_interface(mdns_sd::IfKind::IPv6);
    if let Ok(if_addrs) = get_if_addrs() {
        for ifa in if_addrs {
            if let std::net::IpAddr::V4(v4) = ifa.ip() {
                if v4.is_link_local() || v4.is_loopback() {
                    debug!("mDNS: skipping {} ({})", ifa.name, v4);
                    let _ = daemon.disable_interface(mdns_sd::IfKind::Addr(v4.into()));
                }
            }
        }
    }
}

static CUSTOM_NAME: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// When set, we aren't announced on the network, so phones can only find us
/// over Bluetooth and the transfer moves onto our own Wi-Fi network.
static DIRECT_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The Bluetooth beacon that stands in for the network announcement isn't on air
static BEACON_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// How many times this PC's own network is held up for a phone to join
static HOSTING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LAN_CHANGED: std::sync::LazyLock<tokio::sync::watch::Sender<()>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(()).0);

/// Whether to stay off the network so phones use the direct link. Never when
/// that could leave no way at all to find us: a beacon that isn't broadcasting,
/// a phone on our own network, or a cable to the router (which a direct link
/// can't beat, and desktop Bluetooth is often weak).
pub fn hidden_from_lan() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // QS_NO_LAN=1 forces it, for testing
    if std::env::var_os("QS_NO_LAN").is_some_and(|v| v != "0") {
        return true;
    }
    DIRECT_ONLY.load(Relaxed)
        && !BEACON_DOWN.load(Relaxed)
        && HOSTING.load(Relaxed) == 0
        && !wired()
}

/// Changes when the answer of [`hidden_from_lan`] may have
pub(crate) fn lan_changes() -> tokio::sync::watch::Receiver<()> {
    LAN_CHANGED.subscribe()
}

pub(crate) fn set_direct_only(on: bool) {
    DIRECT_ONLY.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn set_beacon_down(down: bool) {
    if BEACON_DOWN.swap(down, std::sync::atomic::Ordering::Relaxed) != down {
        LAN_CHANGED.send_replace(());
    }
}

/// Held while this PC's own network is up for a phone to join
#[derive(Debug)]
pub(crate) struct Hosting(());

impl Hosting {
    pub(crate) fn new() -> Self {
        HOSTING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        LAN_CHANGED.send_replace(());
        Self(())
    }
}

impl Drop for Hosting {
    fn drop(&mut self) {
        HOSTING.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        LAN_CHANGED.send_replace(());
    }
}

/// Whether a network cable is plugged into a real Ethernet adapter
#[cfg(windows)]
pub fn wired() -> bool {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
    use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NdisPhysicalMedium802_3};

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIfTable2(&mut table) }.is_err() {
        return false;
    }
    // The rows follow the count, as many as it says
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast::<
                windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2,
            >(),
            (*table).NumEntries as usize,
        )
    };
    let wired = rows.iter().any(|row| {
        // Bit 0: the adapter is hardware, not a virtual one
        row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
            && row.PhysicalMediumType == NdisPhysicalMedium802_3
            && row.OperStatus == IfOperStatusUp
    });
    unsafe { FreeMibTable(table.cast()) };
    wired
}

#[cfg(not(windows))]
pub fn wired() -> bool {
    false
}

/// The addresses other devices could reach us on, for noticing changes
pub fn network_addresses() -> Vec<(String, Ipv4Addr)> {
    let mut all: Vec<(String, Ipv4Addr)> = get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => {
                Some((i.name, ip))
            }
            _ => None,
        })
        .collect();
    all.sort();
    all
}

/// Longest name we advertise; the encoded form has to fit one mDNS text record
const MAX_NAME_CHARS: usize = 40;

/// A user's choice of name, tidied up. `None` means use the computer's name.
fn clean_device_name(name: &str) -> Option<String> {
    let printable: String = name.chars().filter(|c| !c.is_control()).collect();
    let short: String = printable.trim().chars().take(MAX_NAME_CHARS).collect();
    Some(short.trim_end().to_owned()).filter(|n| !n.is_empty())
}

pub(crate) fn set_custom_device_name(name: Option<&str>) {
    if let Ok(mut custom) = CUSTOM_NAME.write() {
        *custom = name.and_then(clean_device_name);
    }
}

/// Name shown to other devices: the user's choice, else the computer's name.
pub fn device_name() -> String {
    CUSTOM_NAME
        .read()
        .ok()
        .and_then(|n| n.clone())
        .unwrap_or_else(default_device_name)
}

/// The computer's name. Overridable with the QS_DEVICE_NAME env var.
pub fn default_device_name() -> String {
    if let Ok(n) = std::env::var("QS_DEVICE_NAME") {
        if !n.trim().is_empty() {
            return n.trim().to_owned();
        }
    }
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "Windows PC".to_owned())
}

/// Host name for the mDNS record: DNS-safe and ending in ".local."
pub fn mdns_host_name() -> String {
    let raw = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_default();
    let mut safe: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    if safe.is_empty() {
        safe = "tidedrop-pc".to_owned();
    }
    format!("{safe}.local.")
}

pub fn current_os_type() -> crate::location_nearby_connections::os_info::OsType {
    use crate::location_nearby_connections::os_info::OsType;
    if cfg!(target_os = "windows") {
        OsType::Windows
    } else if cfg!(target_os = "macos") {
        OsType::Apple
    } else {
        OsType::Linux
    }
}

/// Positional write that works on both Unix and Windows.
pub fn write_all_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut written = 0usize;
        while written < buf.len() {
            let n = file.seek_write(&buf[written..], offset + written as u64)?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            written += n;
        }
        Ok(())
    }
}

pub fn is_not_self_ip(ip_address: &Ipv4Addr) -> bool {
    if let Ok(if_addrs) = get_if_addrs() {
        for if_addr in if_addrs {
            if if_addr.ip() == *ip_address {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_file_name() {
        for (input, expected) in [
            ("photo.jpg", "photo.jpg"),
            (r"..\..\evil.exe", "evil.exe"),
            ("../../etc/passwd", "passwd"),
            (r"C:\Windows\x.dll", "x.dll"),
            ("C:x.dll", "C_x.dll"),
            ("..", "file"),
            (".. ", "file"),
            ("", "file"),
            ("a<b>.txt", "a_b_.txt"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            (".gitignore", ".gitignore"),
        ] {
            assert_eq!(sanitize_file_name(input), expected, "input {input:?}");
        }
    }

    #[test]
    fn incoming_folders_stay_inside_and_never_overwrite() {
        let root = Path::new("dl");
        // "Photos" is already in the download folder
        let taken = root.join("Photos");
        let got = plan_destinations(
            root,
            &[
                ("a.jpg", "Photos"),
                ("b.jpg", "Photos/Day 1"),
                ("A.JPG", "Photos"),
                ("evil.exe", r"..\..\Windows"),
                ("x.txt", "C:/temp"),
                ("Windows", ""),
            ],
            |p| p == taken,
        );
        let photos = root.join("1_Photos");
        assert_eq!(
            got,
            [
                photos.join("a.jpg"),
                photos.join("Day 1").join("b.jpg"),
                photos.join("1_A.JPG"),
                root.join("Windows").join("evil.exe"),
                root.join("C_").join("temp").join("x.txt"),
                root.join("1_Windows"),
            ]
        );
    }

    #[test]
    fn a_folder_is_sent_as_its_files() {
        let base = std::env::temp_dir().join(format!("tidedrop-test-{}", std::process::id()));
        let top = base.join("Trip");
        std::fs::create_dir_all(top.join("Day 1")).unwrap();
        std::fs::create_dir_all(top.join("empty")).unwrap();
        std::fs::write(top.join("notes.txt"), "x").unwrap();
        std::fs::write(top.join("Day 1").join("a.jpg"), "").unwrap();

        let mut got = files_to_send(&top).unwrap();
        let single = files_to_send(&top.join("notes.txt")).unwrap();
        std::fs::remove_dir_all(&base).unwrap();

        got.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(
            got,
            [
                (top.join("notes.txt"), Some("Trip".to_owned())),
                (top.join("Day 1").join("a.jpg"), Some("Trip/Day 1".to_owned())),
            ]
        );
        assert_eq!(single, [(top.join("notes.txt"), None)]);
    }

    #[test]
    fn custom_names_are_tidied_and_fit_an_mdns_record() {
        assert_eq!(
            clean_device_name("  Study\tPC \n").as_deref(),
            Some("StudyPC")
        );
        assert_eq!(clean_device_name("   "), None);

        let long = clean_device_name(&"\u{1F4BB}".repeat(200)).unwrap();
        assert_eq!(long.chars().count(), MAX_NAME_CHARS);
        // "n=" plus the value must fit the 255 byte limit
        assert!(gen_mdns_endpoint_info(3, &long).len() + 2 <= 255);
    }

    #[test]
    fn aes_cbc_matches_nist_and_round_trips() {
        // NIST SP 800-38A F.2.5, first block of CBC-AES256
        let key = hex::decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
            .unwrap();
        let iv = hex::decode("000102030405060708090a0b0c0d0e0f").unwrap();
        let plain = hex::decode("6bc1bee22e409f96e93d7e117393172a").unwrap();

        let enc = aes_cbc_encrypt(&key, &iv, &plain).unwrap();
        // One block of data plus one block of PKCS#7 padding
        assert_eq!(enc.len(), 32);
        assert_eq!(hex::encode(&enc[..16]), "f58c4c04d6e5f1ba779eabfb5f7bfbd6");
        assert_eq!(aes_cbc_decrypt(&key, &iv, &enc).unwrap(), plain);

        let big: Vec<u8> = (0..65_541u32).map(|i| i as u8).collect();
        let enc = aes_cbc_encrypt(&key, &iv, &big).unwrap();
        assert_eq!(aes_cbc_decrypt(&key, &iv, &enc).unwrap(), big);
        // A tampered last block fails instead of returning garbage
        let mut bad = enc.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(aes_cbc_decrypt(&key, &iv, &bad).is_err());
    }

    #[test]
    fn test_gen_and_parse_mdns_info() {
        let device_name = "a_device_name";
        let device_type = DeviceType::Laptop;

        dbg!(&device_type);
        dbg!(device_type.clone() as u8);

        let info = gen_mdns_endpoint_info(device_type.clone() as u8, device_name);
        let parse_info = parse_mdns_endpoint_info(&info).unwrap();

        assert_eq!(parse_info.name.as_deref(), Some(device_name));
        assert_eq!(parse_info.device_type, device_type);
        assert_eq!(parse_info.qr_data, None);
    }

    #[test]
    #[ignore = "depends on this PC's network"]
    fn report_network() {
        println!("wired: {}", wired());
        println!("adapters: {:?}", network_addresses());
    }

    #[test]
    fn hidden_devices_and_qr_records_are_read() {
        // Visible phone that scanned: name, then an unknown record, then QR data
        let mut visible = endpoint_info(1, "Phone");
        visible.extend_from_slice(&[2, 1, 9, 1, 3, 7, 8, 9]);
        let got = parse_mdns_endpoint_info(&URL_SAFE_NO_PAD.encode(&visible)).unwrap();
        assert_eq!(got.name.as_deref(), Some("Phone"));
        assert_eq!(got.qr_data.as_deref(), Some(&[7, 8, 9][..]));

        // Hidden: no name, the record follows the 16 random bytes
        let mut hidden = vec![0x10 | (1 << 1)];
        hidden.extend_from_slice(&[0; 16]);
        hidden.extend_from_slice(&[1, 2, 4, 5]);
        let got = parse_mdns_endpoint_info(&URL_SAFE_NO_PAD.encode(&hidden)).unwrap();
        assert_eq!(got.name, None);
        assert_eq!(got.qr_data.as_deref(), Some(&[4, 5][..]));

        // Cut off mid-record: keep what was whole
        hidden.truncate(hidden.len() - 1);
        let got = parse_mdns_endpoint_info(&URL_SAFE_NO_PAD.encode(&hidden)).unwrap();
        assert_eq!(got.qr_data, None);
    }
}
