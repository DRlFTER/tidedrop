//! Turning the Bluetooth radio on, through Windows.Devices.Radios (the same API
//! behind the Bluetooth toggle in Settings).

/// Result of trying to make sure Bluetooth is on.
#[derive(Debug, PartialEq)]
pub enum BluetoothPower {
    AlreadyOn,
    TurnedOn,
}

#[cfg(windows)]
pub fn ensure_bluetooth_on() -> Result<BluetoothPower, anyhow::Error> {
    use anyhow::{anyhow, bail};
    use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};

    let access = Radio::RequestAccessAsync()?.get()?;
    if access != RadioAccessStatus::Allowed {
        bail!(
            "Windows won't let apps switch radios ({access:?}). Turn on \"Let apps control \
             device radios\" in Settings > Privacy & security > Radios"
        );
    }

    let radios = Radio::GetRadiosAsync()?.get()?;
    for i in 0..radios.Size()? {
        let radio = radios.GetAt(i)?;
        if radio.Kind()? != RadioKind::Bluetooth {
            continue;
        }
        if radio.State()? == RadioState::On {
            return Ok(BluetoothPower::AlreadyOn);
        }
        let res = radio.SetStateAsync(RadioState::On)?.get()?;
        if res != RadioAccessStatus::Allowed {
            bail!("Windows refused to turn Bluetooth on ({res:?})");
        }
        // The stack takes a moment before scanning works
        for _ in 0..20 {
            if radio.State()? == RadioState::On {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(std::time::Duration::from_millis(700));
        return Ok(BluetoothPower::TurnedOn);
    }

    Err(anyhow!("no Bluetooth radio found"))
}

#[cfg(not(windows))]
pub fn ensure_bluetooth_on() -> Result<BluetoothPower, anyhow::Error> {
    Ok(BluetoothPower::AlreadyOn)
}

/// What this PC lacks for the direct link, worded for the user; `None` if it
/// can do it. Blocks, so not for a UI thread.
#[cfg(windows)]
pub fn direct_link_blocker() -> Option<&'static str> {
    bluetooth_blocker().or_else(|| {
        (!has_wifi_direct()).then_some("Direct link needs Wi-Fi with Wi-Fi Direct")
    })
}

#[cfg(not(windows))]
pub fn direct_link_blocker() -> Option<&'static str> {
    None
}

/// QS_NO_BLUETOOTH=1 pretends there is none, and sends no beacon, for testing
pub fn bluetooth_faked_off() -> bool {
    std::env::var_os("QS_NO_BLUETOOTH").is_some_and(|v| v != "0")
}

/// Whether this PC can send the beacon that makes a phone announce itself when
/// we look for devices. Blocks, so not for a UI thread.
#[cfg(windows)]
pub fn can_wake_phones() -> bool {
    use windows::Devices::Bluetooth::BluetoothAdapter;

    if bluetooth_faked_off() {
        return false;
    }
    BluetoothAdapter::GetDefaultAsync()
        .and_then(|op| op.get())
        .is_ok_and(|a| {
            a.IsLowEnergySupported().unwrap_or(true) && a.IsPeripheralRoleSupported().unwrap_or(true)
        })
}

#[cfg(not(windows))]
pub fn can_wake_phones() -> bool {
    true
}

static WAKE_FAILED: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(false).0);

/// True while Windows refuses to send the beacon that wakes phones, whatever
/// the adapter claims it can do. Found out when a search starts.
pub fn wake_beacon_failed() -> tokio::sync::watch::Receiver<bool> {
    WAKE_FAILED.subscribe()
}

#[cfg(windows)]
pub(crate) fn set_wake_beacon_failed(failed: bool) {
    WAKE_FAILED.send_if_modified(|was| std::mem::replace(was, failed) != failed);
}

/// What the Bluetooth adapter says it can do, for the log. Blocks briefly.
#[cfg(windows)]
pub(crate) fn bluetooth_abilities() -> String {
    use windows::Devices::Bluetooth::BluetoothAdapter;

    let Ok(a) = BluetoothAdapter::GetDefaultAsync().and_then(|op| op.get()) else {
        return "no Bluetooth adapter".to_owned();
    };
    format!(
        "adapter: LE {:?}, peripheral role {:?}, extended advertising {:?}, offload {:?}",
        a.IsLowEnergySupported(),
        a.IsPeripheralRoleSupported(),
        a.IsExtendedAdvertisingSupported(),
        a.IsAdvertisementOffloadSupported(),
    )
}

/// The phone finds us by an extended Bluetooth LE advert, then connects over
/// Bluetooth Classic.
#[cfg(windows)]
fn bluetooth_blocker() -> Option<&'static str> {
    use windows::Devices::Bluetooth::BluetoothAdapter;

    if bluetooth_faked_off() {
        return Some("Direct link needs Bluetooth on this PC");
    }
    let Ok(adapter) = BluetoothAdapter::GetDefaultAsync().and_then(|op| op.get()) else {
        return Some("Direct link needs Bluetooth on this PC");
    };
    // A property Windows won't answer counts as supported
    let can = adapter.IsClassicSupported().unwrap_or(true)
        && adapter.IsPeripheralRoleSupported().unwrap_or(true)
        && adapter.IsExtendedAdvertisingSupported().unwrap_or(true);
    (!can).then_some("This Bluetooth adapter can't do the direct link")
}

/// Whether this PC can host its own Wi-Fi network. Windows adds a "Wi-Fi Direct
/// Virtual Adapter" for each Wi-Fi adapter whose driver supports it; matched by
/// device ID, as the name is translated.
#[cfg(windows)]
pub fn has_wifi_direct() -> bool {
    use windows::core::w;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_Device_ID_ListW, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
        CR_SUCCESS,
    };

    // QS_NO_WIFI_DIRECT=1 pretends there is none, for testing
    if std::env::var_os("QS_NO_WIFI_DIRECT").is_some_and(|v| v != "0") {
        return false;
    }

    let mut ids = [0u16; 4096];
    let result = unsafe {
        CM_Get_Device_ID_ListW(
            w!("{5d624f94-8850-40c3-a3fa-a4fd2080baf3}\\vwifimp_wfd"),
            &mut ids,
            CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT,
        )
    };
    // A failed lookup (such as too many to list) shouldn't take the feature away
    result != CR_SUCCESS || ids[0] != 0
}

#[cfg(not(windows))]
pub fn has_wifi_direct() -> bool {
    true
}

#[cfg(all(test, windows))]
mod tests {
    /// Prints what this PC reports; the answer depends on the hardware.
    #[test]
    #[ignore = "depends on this PC's radios"]
    fn report_direct_link_support() {
        println!("Wi-Fi Direct: {}", super::has_wifi_direct());
        println!("Bluetooth blocker: {:?}", super::bluetooth_blocker());
        println!("direct link blocker: {:?}", super::direct_link_blocker());
    }
}
