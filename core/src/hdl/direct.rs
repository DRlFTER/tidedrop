//! Being found without a shared network (Windows).
//!
//! A phone that can't see this PC on Wi-Fi looks for it over Bluetooth LE.
//! We beacon there, and accept the phone over Bluetooth Classic (RFCOMM), the
//! way Samsung's Quick Share connects. The stream is handed to the same code
//! that handles network connections, by way of a local loopback socket.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use windows::core::GUID;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementPublisher,
    BluetoothLEAdvertisementPublisherStatus,
};
use windows::Devices::Bluetooth::BluetoothAdapter;
use windows::Devices::Bluetooth::Rfcomm::{RfcommServiceId, RfcommServiceProvider};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Sockets::{
    SocketProtectionLevel, StreamSocket, StreamSocketListener,
    StreamSocketListenerConnectionReceivedEventArgs,
};
use windows::Storage::Streams::{Buffer, DataReader, DataWriter, InputStreamOptions};

use super::Visibility;
use crate::utils::{device_name, endpoint_info, DeviceType};

const INNER_NAME: &str = "DirectLink";

/// Service id "NearbySharing" turned into an RFCOMM service UUID
const SERVICE_UUID: GUID = GUID::from_u128(0xa82efa21_ae5c_3dde_9bbc_f16da7b16c5a);
/// SHA-256("NearbySharing")[0..3]
const SERVICE_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];
/// Nearby Connections' 16-bit Bluetooth LE service UUID, in advert byte order
const SERVICE_UUID_16: [u8; 2] = [0xf3, 0xfe];
/// AD type "Service Data - 16-bit UUID"
const SERVICE_DATA: u8 = 0x16;
const CHUNK: u32 = 16 * 1024;

/// How often the Bluetooth link is checked
const CHECK_EVERY: Duration = Duration::from_secs(15);
/// A check this late means the PC was asleep: Windows may have dropped our
/// beacon and listener without telling us
const SLEPT_AFTER: Duration = Duration::from_secs(45);
/// Rebuilt this often while idle, as a safety net for silent failures
const REFRESH_AFTER: Duration = Duration::from_secs(30 * 60);

/// Phones currently connected over Bluetooth
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// The beacon a phone reads to list us: who we are, and where to connect.
pub fn service_data(endpoint_id: [u8; 4], info: &[u8], bluetooth: [u8; 6]) -> Vec<u8> {
    // The connection advertisement
    let mut data = vec![0x23]; // version 1, point to point
    data.extend_from_slice(&SERVICE_HASH);
    data.extend_from_slice(&endpoint_id);
    data.push(info.len() as u8);
    data.extend_from_slice(info);
    data.extend_from_slice(&bluetooth);
    data.extend_from_slice(&[0, 0]);

    let mut out = vec![0x48]; // version 2, socket version 2, not the short form
    out.extend_from_slice(&SERVICE_HASH);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&data);
    // Random token, then "no extra fields"
    out.extend_from_slice(&rand::random::<[u8; 2]>());
    out.push(0);
    out
}

async fn bluetooth_address() -> windows::core::Result<[u8; 6]> {
    let adapter = BluetoothAdapter::GetDefaultAsync()?.await?;
    let address = adapter.BluetoothAddress()?.to_be_bytes();
    Ok([
        address[2], address[3], address[4], address[5], address[6], address[7],
    ])
}

/// Everything that makes us findable and connectable; stops when dropped.
struct Link {
    publisher: Option<BluetoothLEAdvertisementPublisher>,
    provider: RfcommServiceProvider,
    listener: StreamSocketListener,
    bluetooth: [u8; 6],
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(publisher) = &self.publisher {
            let _ = publisher.Stop();
        }
        let _ = self.provider.StopAdvertising();
        let _ = self.listener.Close();
        info!("{INNER_NAME}: no longer reachable over Bluetooth");
    }
}

impl Link {
    async fn start(local_port: u16) -> Result<Self, anyhow::Error> {
        let bluetooth = bluetooth_address().await?;

        let provider =
            RfcommServiceProvider::CreateAsync(&RfcommServiceId::FromUuid(SERVICE_UUID)?)?.await?;
        let listener = StreamSocketListener::new()?;
        listener.ConnectionReceived(&TypedEventHandler::<
            StreamSocketListener,
            StreamSocketListenerConnectionReceivedEventArgs,
        >::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let socket = args.Socket()?;
                ACTIVE.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    info!("{INNER_NAME}: phone connected over Bluetooth");
                    if let Err(e) = bridge(socket, local_port) {
                        debug!("{INNER_NAME}: Bluetooth connection ended: {e}");
                    }
                    ACTIVE.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Ok(())
        }))?;
        listener
            .BindServiceNameWithProtectionLevelAsync(
                &provider.ServiceId()?.AsString()?,
                // Phones connect without pairing first, as Quick Share expects
                SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication,
            )?
            .await?;
        provider.StartAdvertisingWithRadioDiscoverability(&listener, true)?;

        Ok(Self {
            publisher: None,
            provider,
            listener,
            bluetooth,
        })
    }

    /// (Re)start the beacon so it carries the current name.
    fn advertise(&mut self, endpoint_id: [u8; 4]) -> Result<(), anyhow::Error> {
        if let Some(old) = self.publisher.take() {
            let _ = old.Stop();
        }
        let info = endpoint_info(DeviceType::Laptop as u8, &device_name());
        let payload = service_data(endpoint_id, &info, self.bluetooth);

        let writer = DataWriter::new()?;
        writer.WriteBytes(&SERVICE_UUID_16)?;
        writer.WriteBytes(&payload)?;
        let section =
            BluetoothLEAdvertisementDataSection::Create(SERVICE_DATA, &writer.DetachBuffer()?)?;

        let publisher = BluetoothLEAdvertisementPublisher::new()?;
        super::blea_windows::log_refusals(&publisher, INNER_NAME);
        // The beacon is too long for the classic 31 byte advert
        publisher.SetUseExtendedAdvertisement(true)?;
        publisher.Advertisement()?.DataSections()?.Append(&section)?;
        publisher.Start()?;
        self.publisher = Some(publisher);
        Ok(())
    }

    /// Whether Windows gave up on the beacon (after standby, a Bluetooth
    /// driver reset, the radio being switched off and on...)
    fn beacon_is_dead(&self) -> bool {
        self.publisher.as_ref().is_some_and(|p| match p.Status() {
            Ok(status) => {
                status == BluetoothLEAdvertisementPublisherStatus::Aborted
                    || status == BluetoothLEAdvertisementPublisherStatus::Stopped
            }
            Err(_) => true,
        })
    }

    /// Whether the radio really is broadcasting; Start() only queues the request.
    fn beacon_is_on(&self) -> bool {
        self.publisher.as_ref().is_some_and(|p| {
            p.Status() == Ok(BluetoothLEAdvertisementPublisherStatus::Started)
        })
    }
}

/// Pass bytes between a Bluetooth connection and our own listening port, which
/// handles it like any other incoming connection.
fn bridge(socket: StreamSocket, port: u16) -> anyhow::Result<()> {
    let tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_nodelay(true)?;
    let mut to_core = tcp.try_clone()?;
    let mut from_core = tcp;

    // Stream objects from a socket may be used on any thread
    struct Agile<T>(T);
    unsafe impl<T> Send for Agile<T> {}

    let input = Agile(socket.InputStream()?);
    let output = socket.OutputStream()?;

    let phone_to_core = std::thread::spawn(move || -> anyhow::Result<()> {
        let input = input;
        let result = (|| {
            let buffer = Buffer::Create(CHUNK)?;
            loop {
                let filled = input
                    .0
                    .ReadAsync(&buffer, CHUNK, InputStreamOptions::Partial)?
                    .get()?;
                let length = filled.Length()? as usize;
                if length == 0 {
                    return Ok(());
                }
                let mut bytes = vec![0u8; length];
                DataReader::FromBuffer(&filled)?.ReadBytes(&mut bytes)?;
                to_core.write_all(&bytes)?;
            }
        })();
        // Wake the other direction, which is waiting on this socket
        let _ = to_core.shutdown(Shutdown::Both);
        result
    });

    let core_to_phone = (|| -> anyhow::Result<()> {
        let writer = DataWriter::CreateDataWriter(&output)?;
        let mut buf = vec![0u8; CHUNK as usize];
        loop {
            let length = from_core.read(&mut buf)?;
            if length == 0 {
                return Ok(());
            }
            writer.WriteBytes(&buf[..length])?;
            writer.StoreAsync()?.get()?;
        }
    })();

    // Closing the Bluetooth socket also ends a read still waiting on it
    let _ = socket.Close();
    let _ = phone_to_core.join();
    core_to_phone
}

/// Be reachable over Bluetooth for as long as we're visible.
pub async fn run(
    ctk: CancellationToken,
    endpoint_id: [u8; 4],
    local_port: u16,
    mut visibility: watch::Receiver<Visibility>,
    mut renamed: watch::Receiver<()>,
) {
    if crate::radio::bluetooth_faked_off() {
        crate::utils::set_beacon_down(true);
        return;
    }
    let mut link: Option<Link> = None;
    // Stop retrying after a failure that won't fix itself, until the PC wakes up
    let mut failed = false;
    let mut dirty = true;
    let mut built = SystemTime::now();
    let mut last_check = SystemTime::now();
    let mut check = tokio::time::interval(CHECK_EVERY);

    loop {
        if dirty {
            dirty = false;
            let visible = *visibility.borrow_and_update() != Visibility::Invisible;
            renamed.borrow_and_update();

            if !visible {
                link = None;
                failed = false;
            } else if !failed {
                if link.is_none() {
                    match Link::start(local_port).await {
                        Ok(started) => {
                            link = Some(started);
                            built = SystemTime::now();
                        }
                        Err(e) => {
                            warn!("{INNER_NAME}: can't accept phones over Bluetooth: {e}");
                            failed = true;
                            crate::utils::set_beacon_down(true);
                        }
                    }
                }
                if let Some(active) = link.as_mut() {
                    match active.advertise(endpoint_id) {
                        Ok(()) => {
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                            let on = active.beacon_is_on();
                            crate::utils::set_beacon_down(!on);
                            if on {
                                info!("{INNER_NAME}: reachable over Bluetooth");
                            } else {
                                warn!(
                                    "{INNER_NAME}: the Bluetooth beacon isn't broadcasting ({})",
                                    crate::radio::bluetooth_abilities()
                                );
                            }
                        }
                        Err(e) => {
                            warn!("{INNER_NAME}: can't send the Bluetooth beacon: {e}");
                            link = None;
                            failed = true;
                            crate::utils::set_beacon_down(true);
                        }
                    }
                }
            }
        }

        tokio::select! {
            _ = ctk.cancelled() => break,
            r = visibility.changed() => {
                if r.is_err() { break }
                dirty = true;
            }
            r = renamed.changed() => {
                if r.is_err() { break }
                dirty = true;
            }
            _ = check.tick() => {
                let now = SystemTime::now();
                let slept = now.duration_since(last_check).is_ok_and(|gap| gap > SLEPT_AFTER);
                last_check = now;

                let visible = *visibility.borrow() != Visibility::Invisible;
                if !visible || ACTIVE.load(Ordering::SeqCst) > 0 {
                    // Nothing to keep alive, or a phone is mid-transfer
                    continue;
                }
                // It may have started late, or died quietly
                if let Some(active) = link.as_ref() {
                    crate::utils::set_beacon_down(!active.beacon_is_on());
                }
                let stale = now.duration_since(built).is_ok_and(|age| age > REFRESH_AFTER);
                let dead = link.as_ref().is_some_and(Link::beacon_is_dead);
                if slept || dead || stale {
                    info!(
                        "{INNER_NAME}: rebuilding the Bluetooth link ({})",
                        if slept { "the PC woke up" } else if dead { "the beacon stopped" } else { "routine refresh" }
                    );
                    link = None;
                    failed = false;
                    dirty = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_layout() {
        let info = [0x06u8, 1, 2, 3];
        let data = service_data(*b"ABCD", &info, [1, 2, 3, 4, 5, 6]);

        assert_eq!(&data[..4], &[0x48, 0xfc, 0x9f, 0x5e]);
        let length = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        let body = &data[8..8 + length];
        assert_eq!(&body[..8], &[0x23, 0xfc, 0x9f, 0x5e, b'A', b'B', b'C', b'D']);
        assert_eq!(body[8] as usize, info.len());
        assert_eq!(&body[9..13], &info);
        assert_eq!(&body[13..19], &[1, 2, 3, 4, 5, 6]);
        // token (2) and "no extra fields"
        assert_eq!(data.len(), 8 + length + 3);
        assert_eq!(*data.last().unwrap(), 0);
    }
}
