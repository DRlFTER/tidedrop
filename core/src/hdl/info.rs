use std::fs::File;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::TextPayloadType;
use crate::utils::RemoteDeviceInfo;

#[derive(Debug)]
pub struct InternalFileInfo {
    pub payload_id: i64,
    pub file_url: PathBuf,
    /// Outgoing only: the folder it was picked in, as the other device is told
    pub parent_folder: Option<String>,
    pub bytes_transferred: i64,
    pub total_size: i64,
    pub file: Option<File>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct TransferMetadata {
    pub id: String,
    pub source: Option<RemoteDeviceInfo>,
    pub pin_code: Option<String>,

    pub destination: Option<String>,
    pub files: Option<Vec<String>>,
    /// Full destination path of each incoming file, in the same order
    pub paths: Option<Vec<String>>,

    pub text_type: Option<TextPayloadType>,
    pub text_description: Option<String>,
    pub text_payload: Option<String>,

    pub total_bytes: u64,
    pub ack_bytes: u64,

    /// Set when pausing this PC's Wi-Fi would make this transfer much faster
    pub wifi_pause: Option<WifiPause>,
}

/// The offer to pause this PC's Wi-Fi for a faster direct link.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct WifiPause {
    /// The network that would be paused until the transfer ends
    pub network: String,
    /// Estimated seconds on the shared channel, and with Wi-Fi paused
    pub secs_shared: u32,
    pub secs_paused: u32,
}
