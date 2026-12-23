//! Bluetooth LE "I'm sharing" beacon. Android keeps quiet on the network until
//! it hears this, so without it a phone rarely shows up in the device list.

use std::time::Duration;

use tokio_util::sync::CancellationToken;
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementDataSection, BluetoothLEAdvertisementPublisher,
    BluetoothLEAdvertisementPublisherStatus,
    BluetoothLEAdvertisementPublisherStatusChangedEventArgs,
};
use windows::Devices::Bluetooth::BluetoothError;
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataWriter;

const INNER_NAME: &str = "BleAdvertiser";

/// AD type "Service Data - 16-bit UUID"
const SERVICE_DATA_16: u8 = 0x16;

/// The FE2C service UUID (little endian) followed by the same payload the Linux
/// advertiser uses.
const PAYLOAD: [u8; 26] = [
    0x2C, 0xFE, 252, 18, 142, 1, 66, 0, 0, 0, 0, 0, 0, 0, 0, 0, 191, 45, 91, 160, 225, 216, 117, 36,
    202, 0,
];

/// Put the reason in the log when Windows won't send an advert.
pub(super) fn log_refusals(publisher: &BluetoothLEAdvertisementPublisher, who: &'static str) {
    let handler = TypedEventHandler::<
        BluetoothLEAdvertisementPublisher,
        BluetoothLEAdvertisementPublisherStatusChangedEventArgs,
    >::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            let error = args.Error()?;
            if error != BluetoothError::Success {
                warn!("{who}: Windows refused the advert: {error:?}");
            }
        }
        Ok(())
    });
    if let Err(e) = publisher.StatusChanged(&handler) {
        debug!("{who}: can't watch the advert: {e}");
    }
}

fn start() -> windows::core::Result<BluetoothLEAdvertisementPublisher> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(&PAYLOAD)?;
    let section =
        BluetoothLEAdvertisementDataSection::Create(SERVICE_DATA_16, &writer.DetachBuffer()?)?;

    let publisher = BluetoothLEAdvertisementPublisher::new()?;
    log_refusals(&publisher, INNER_NAME);
    publisher.Advertisement()?.DataSections()?.Append(&section)?;
    publisher.Start()?;
    Ok(publisher)
}

/// How long to wait before asking again after a refusal
const RETRY: Duration = Duration::from_secs(10);

/// Advertise until cancelled.
pub async fn run(ctk: CancellationToken) {
    if crate::radio::bluetooth_faked_off() {
        return;
    }
    let mut complained = false;
    loop {
        let publisher = start();
        // Start() only queues the request, so check what became of it
        tokio::select! {
            _ = ctk.cancelled() => {
                if let Ok(p) = publisher {
                    let _ = p.Stop();
                }
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let status = publisher.as_ref().map_err(|e| e.clone()).and_then(|p| p.Status());
        let on = status == Ok(BluetoothLEAdvertisementPublisherStatus::Started);
        crate::radio::set_wake_beacon_failed(!on);
        if on {
            info!("{INNER_NAME}: advertising");
            ctk.cancelled().await;
        } else if !complained {
            complained = true;
            warn!(
                "{INNER_NAME}: not advertising, phones may not appear: {status:?} ({})",
                crate::radio::bluetooth_abilities()
            );
        }
        if let Ok(p) = publisher {
            let _ = p.Stop();
        }
        tokio::select! {
            _ = ctk.cancelled() => return,
            _ = tokio::time::sleep(RETRY) => {}
        }
    }
}
